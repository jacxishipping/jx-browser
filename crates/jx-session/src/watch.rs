//! Page change watching: background polling of a locator / text /
//! URL condition on one tab, a bounded change-event ring, and
//! optional signed webhook delivery.
//!
//! Each watch owns a dedicated CDP connection (browser-level +
//! flat attach to its tab, like a context-mode page), so polling
//! never holds the session lock and agent calls on the session are
//! not blocked by a watch. The poll thread evaluates a fixed,
//! server-built probe expression (caller input is JSON-encoded
//! data, never code) at a bounded interval and fingerprints the
//! result with SHA-256. Events carry hashes and state summaries —
//! page content is included only when the caller explicitly set
//! `include_text`, and then bounded to 500 chars.
//!
//! Webhooks are an egress surface and are operator-gated:
//! the destination host must match `watch.webhook_allowed_hosts`
//! in config, private/loopback destinations additionally require
//! an exact (non-wildcard) allowlist entry, cloud-metadata
//! destinations are always refused, redirects are never followed,
//! the connection is made to a validated IP (no DNS-rebinding
//! window), and payloads are HMAC-SHA256 signed with a secret read
//! from the environment variable named in config. The secret, the
//! full webhook URL (it may carry a token in its query), the watch
//! needle/pattern, and page content are never logged or returned.

use jx_cdp::CdpConnection;
use jx_core::{ErrorKind, JxError, JxResult, Locator, WatchConfig, WatchId};
use jx_dom::dom::DEEP_JS;
use serde_json::{json, Value};
use std::io::{Read, Write};
use std::net::{IpAddr, SocketAddr, TcpStream};
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

/// Active watches per session. Each is a thread + CDP connection
/// polling a renderer; uncapped watches are a resource vector.
pub const MAX_WATCHES_PER_SESSION: usize = 16;
/// Retained watches (active + terminal) per session.
const MAX_RETAINED_WATCHES: usize = 32;
/// Change events retained per watch (oldest dropped, counted).
const MAX_WATCH_EVENTS: usize = 100;
/// Poll interval bounds.
pub const MIN_INTERVAL_MS: u64 = 250;
pub const MAX_INTERVAL_MS: u64 = 60_000;
/// Watch lifetime bounds (seconds).
pub const MIN_TTL_SECONDS: u64 = 10;
pub const MAX_TTL_SECONDS: u64 = 86_400;
/// Consecutive probe failures before a watch gives up (tab closed,
/// browser gone). Transient navigation errors stay below this.
const MAX_CONSECUTIVE_FAILURES: u32 = 5;
/// Bounded text included in an event when `include_text` is set.
const MAX_EVENT_TEXT_CHARS: usize = 500;
/// Probe text cap in-page before hashing (chars).
const MAX_PROBE_TEXT_CHARS: usize = 65_536;
/// Webhook delivery attempts per event (bounded backoff between).
const WEBHOOK_ATTEMPTS: u32 = 3;

/// What a watch observes.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum WatchKind {
    Locator,
    Text,
    Url,
}

impl WatchKind {
    pub fn parse(s: &str) -> Option<Self> {
        match s {
            "locator" => Some(Self::Locator),
            "text" => Some(Self::Text),
            "url" => Some(Self::Url),
            _ => None,
        }
    }
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::Locator => "locator",
            Self::Text => "text",
            Self::Url => "url",
        }
    }
}

/// Caller-supplied watch specification (validated in
/// [`WatchSpec::validate`]; unknown JSON fields are rejected by
/// the surfaces before this is built).
#[derive(Debug, Clone)]
pub struct WatchSpec {
    pub kind: WatchKind,
    /// kind=locator: element locator (any strategy).
    pub locator: Option<Locator>,
    /// kind=text: optional CSS scope; kind=locator: CSS shorthand
    /// when `locator` is absent.
    pub selector: Option<String>,
    /// kind=text: needle whose presence is watched (the scoped
    /// text hash is watched either way). Never returned/logged.
    pub text: Option<String>,
    /// kind=url: optional substring / `*`-glob pattern; match
    /// flips are part of the fingerprint. Never returned/logged.
    pub url_pattern: Option<String>,
    pub interval_ms: u64,
    pub ttl_seconds: u64,
    pub webhook_url: Option<String>,
    pub include_text: bool,
    /// Tab to watch; `None` = the session's active tab at start.
    pub tab_id: Option<String>,
}

impl Default for WatchSpec {
    fn default() -> Self {
        Self {
            kind: WatchKind::Locator,
            locator: None,
            selector: None,
            text: None,
            url_pattern: None,
            interval_ms: 1000,
            ttl_seconds: 3600,
            webhook_url: None,
            include_text: false,
            tab_id: None,
        }
    }
}

impl WatchSpec {
    /// Build from the JSON shape shared by MCP and REST. Unknown
    /// fields fail closed so a typo cannot silently watch the
    /// wrong thing.
    pub fn from_json(v: &Value) -> JxResult<Self> {
        let obj = v
            .as_object()
            .ok_or_else(|| JxError::invalid_argument("watch spec must be an object"))?;
        const FIELDS: &[&str] = &[
            "kind",
            "locator",
            "selector",
            "text",
            "url_pattern",
            "interval_ms",
            "ttl_seconds",
            "webhook_url",
            "include_text",
            "tab_id",
        ];
        for key in obj.keys() {
            if !FIELDS.contains(&key.as_str()) {
                return Err(JxError::invalid_argument(format!(
                    "unknown watch field {key:?} (allowed: {})",
                    FIELDS.join(", ")
                )));
            }
        }
        let kind_raw = obj
            .get("kind")
            .and_then(Value::as_str)
            .ok_or_else(|| JxError::invalid_argument("watch kind is required"))?;
        let kind = WatchKind::parse(kind_raw).ok_or_else(|| {
            JxError::invalid_argument(format!(
                "unknown watch kind {kind_raw:?} (locator, text, url)"
            ))
        })?;
        let opt_str = |key: &str| -> JxResult<Option<String>> {
            match obj.get(key) {
                None | Some(Value::Null) => Ok(None),
                Some(Value::String(s)) => Ok(Some(s.clone())),
                Some(_) => Err(JxError::invalid_argument(format!(
                    "watch {key} must be a string"
                ))),
            }
        };
        let opt_u64 = |key: &str| -> JxResult<Option<u64>> {
            match obj.get(key) {
                None | Some(Value::Null) => Ok(None),
                Some(v) => v.as_u64().map(Some).ok_or_else(|| {
                    JxError::invalid_argument(format!("watch {key} must be a non-negative integer"))
                }),
            }
        };
        let locator = match obj.get("locator") {
            None | Some(Value::Null) => None,
            Some(v) => {
                // Wire shape matches every other locator surface:
                // `ref` for the snapshot reference.
                let mut v = v.clone();
                if let Some(obj) = v.as_object_mut() {
                    const LOCATOR_FIELDS: &[&str] = &[
                        "css",
                        "xpath",
                        "text",
                        "role",
                        "accessible_name",
                        "label",
                        "placeholder",
                        "test_id",
                        "ref",
                        "coordinates",
                        "exact",
                        "nth",
                    ];
                    for key in obj.keys() {
                        if !LOCATOR_FIELDS.contains(&key.as_str()) {
                            return Err(JxError::invalid_argument(format!(
                                "unknown watch locator field {key:?}"
                            )));
                        }
                    }
                    if let Some(r) = obj.remove("ref") {
                        obj.insert("reference".into(), r);
                    }
                }
                Some(serde_json::from_value::<Locator>(v).map_err(|e| {
                    JxError::invalid_argument(format!("invalid watch locator: {e}"))
                })?)
            }
        };
        let mut spec = WatchSpec {
            kind,
            locator,
            selector: opt_str("selector")?,
            text: opt_str("text")?,
            url_pattern: opt_str("url_pattern")?,
            webhook_url: opt_str("webhook_url")?,
            tab_id: opt_str("tab_id")?,
            ..WatchSpec::default()
        };
        if let Some(ms) = opt_u64("interval_ms")? {
            spec.interval_ms = ms;
        }
        if let Some(ttl) = opt_u64("ttl_seconds")? {
            spec.ttl_seconds = ttl;
        }
        if let Some(b) = obj.get("include_text") {
            spec.include_text = b
                .as_bool()
                .ok_or_else(|| JxError::invalid_argument("watch include_text must be a boolean"))?;
        }
        spec.validate()?;
        Ok(spec)
    }

    pub fn validate(&self) -> JxResult<()> {
        if !(MIN_INTERVAL_MS..=MAX_INTERVAL_MS).contains(&self.interval_ms) {
            return Err(JxError::invalid_argument(format!(
                "watch interval_ms must be between {MIN_INTERVAL_MS} and {MAX_INTERVAL_MS}"
            )));
        }
        if !(MIN_TTL_SECONDS..=MAX_TTL_SECONDS).contains(&self.ttl_seconds) {
            return Err(JxError::invalid_argument(format!(
                "watch ttl_seconds must be between {MIN_TTL_SECONDS} and {MAX_TTL_SECONDS}"
            )));
        }
        let bounded = |v: &Option<String>, what: &str, max: usize| -> JxResult<()> {
            if let Some(s) = v {
                if s.is_empty() || s.chars().count() > max {
                    return Err(JxError::invalid_argument(format!(
                        "watch {what} must be 1..={max} chars"
                    )));
                }
            }
            Ok(())
        };
        bounded(&self.selector, "selector", 2048)?;
        bounded(&self.text, "text", 4096)?;
        bounded(&self.url_pattern, "url_pattern", 2048)?;
        bounded(&self.webhook_url, "webhook_url", 2048)?;
        bounded(&self.tab_id, "tab_id", 128)?;
        match self.kind {
            WatchKind::Locator => {
                let has_locator = self
                    .locator
                    .as_ref()
                    .is_some_and(|l| l.field_count() > 0 && l.coordinates.is_none());
                if !has_locator && self.selector.is_none() {
                    return Err(JxError::invalid_argument(
                        "locator watch needs a locator (without coordinates) or a selector",
                    ));
                }
                if self.text.is_some() || self.url_pattern.is_some() {
                    return Err(JxError::invalid_argument(
                        "locator watch does not take text/url_pattern",
                    ));
                }
            }
            WatchKind::Text => {
                if self.locator.is_some() || self.url_pattern.is_some() {
                    return Err(JxError::invalid_argument(
                        "text watch does not take locator/url_pattern",
                    ));
                }
            }
            WatchKind::Url => {
                if self.locator.is_some() || self.selector.is_some() || self.text.is_some() {
                    return Err(JxError::invalid_argument(
                        "url watch does not take locator/selector/text",
                    ));
                }
                if self.include_text {
                    return Err(JxError::invalid_argument(
                        "url watch does not support include_text (the redacted url is already in events)",
                    ));
                }
            }
        }
        Ok(())
    }

    /// The locator to resolve for kind=locator (selector shorthand
    /// becomes a css locator).
    fn effective_locator(&self) -> Option<Locator> {
        if let Some(loc) = &self.locator {
            if loc.field_count() > 0 {
                return Some(loc.clone());
            }
        }
        self.selector.as_ref().map(Locator::css)
    }
}

/// One probe observation: fingerprint hash + content-free state
/// summary + optional bounded text (only surfaced when the watch
/// opted into `include_text`).
#[derive(Debug, Clone)]
struct Observation {
    hash: String,
    state: Value,
    text: Option<String>,
}

#[derive(Debug)]
struct WatchInner {
    state: &'static str, // active | stopped | expired | error
    baseline_hash: String,
    last_hash: String,
    last_state: Value,
    events: Vec<Value>,
    events_dropped: u64,
    next_seq: u64,
    polls: u64,
    consecutive_failures: u32,
    last_error: Option<String>,
    webhook: Option<WebhookStatus>,
    stop_requested: bool,
}

#[derive(Debug, Clone)]
struct WebhookStatus {
    host: String,
    deliveries: u64,
    failures: u64,
    last_status: Option<u16>,
    last_error: Option<String>,
}

/// A running (or finished) watch. Shared between the session, the
/// poll thread, and waiters.
#[derive(Debug)]
pub struct Watch {
    pub id: WatchId,
    session_id: String,
    tab_id: String,
    kind: WatchKind,
    interval_ms: u64,
    ttl_seconds: u64,
    include_text: bool,
    created_unix_ms: u64,
    inner: Mutex<WatchInner>,
    changed: Condvar,
}

fn now_unix_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

fn truncate_chars(s: &str, max: usize) -> String {
    if s.chars().count() <= max {
        s.to_string()
    } else {
        let cut: String = s.chars().take(max).collect();
        format!("{cut}…")
    }
}

impl Watch {
    pub fn is_active(&self) -> bool {
        self.inner.lock().unwrap_or_else(|e| e.into_inner()).state == "active"
    }

    /// Public view: identity, state, baseline/last hashes, webhook
    /// delivery counters (host only), and retained events. Never
    /// the needle/pattern/webhook URL/secret.
    pub fn info(&self, include_events: bool) -> Value {
        let inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        let mut out = json!({
            "watch_id": self.id.to_string(),
            "session_id": self.session_id,
            "tab_id": self.tab_id,
            "kind": self.kind.as_str(),
            "state": inner.state,
            "interval_ms": self.interval_ms,
            "ttl_seconds": self.ttl_seconds,
            "include_text": self.include_text,
            "created_at_unix_ms": self.created_unix_ms,
            "baseline_hash": inner.baseline_hash,
            "last_hash": inner.last_hash,
            "last_state": inner.last_state,
            "polls": inner.polls,
            "events_dropped": inner.events_dropped,
            "next_seq": inner.next_seq,
            "last_error": inner.last_error,
            "webhook": inner.webhook.as_ref().map(|w| json!({
                "host": w.host,
                "deliveries": w.deliveries,
                "failures": w.failures,
                "last_status": w.last_status,
                "last_error": w.last_error,
            })),
        });
        if include_events {
            out["events"] = json!(inner.events);
        }
        out
    }

    /// Block until an event with seq > `since_seq` exists, the
    /// watch reaches a terminal state, or `timeout` expires.
    /// Returns the events plus whether the wait timed out. Does
    /// not hold the session lock (callers clone the `Arc` first).
    pub fn wait_for_change(&self, since_seq: u64, timeout: Duration) -> Value {
        let deadline = Instant::now() + timeout;
        let mut inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        loop {
            let events: Vec<Value> = inner
                .events
                .iter()
                .filter(|e| e.get("seq").and_then(Value::as_u64).unwrap_or(0) > since_seq)
                .cloned()
                .collect();
            if !events.is_empty() || inner.state != "active" {
                return json!({
                    "watch_id": self.id.to_string(),
                    "state": inner.state,
                    "timed_out": false,
                    "events": events,
                    "next_seq": inner.next_seq,
                    "events_dropped": inner.events_dropped,
                });
            }
            let remaining = deadline.saturating_duration_since(Instant::now());
            if remaining.is_zero() {
                return json!({
                    "watch_id": self.id.to_string(),
                    "state": inner.state,
                    "timed_out": true,
                    "events": [],
                    "next_seq": inner.next_seq,
                    "events_dropped": inner.events_dropped,
                });
            }
            let (guard, _) = self
                .changed
                .wait_timeout(inner, remaining)
                .unwrap_or_else(|e| e.into_inner());
            inner = guard;
        }
    }

    /// Ask the poll thread to stop. The watch stays listed (state
    /// `stopped`) so its events remain readable.
    pub fn stop(&self) {
        let mut inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        inner.stop_requested = true;
        if inner.state == "active" {
            inner.state = "stopped";
        }
        self.changed.notify_all();
    }

    fn push_event(&self, inner: &mut WatchInner, event: Value) {
        if inner.events.len() >= MAX_WATCH_EVENTS {
            inner.events.remove(0);
            inner.events_dropped += 1;
        }
        inner.events.push(event);
        self.changed.notify_all();
    }
}

/// Probe the page once. Fixed expressions only; caller strings are
/// JSON-encoded data.
fn probe(conn: &mut CdpConnection, spec: &WatchSpec) -> JxResult<Observation> {
    match spec.kind {
        WatchKind::Locator => {
            let locator = spec.effective_locator().expect("validated");
            // CSS goes through the deep-query probe so the watched
            // value is the element's composed text (shadow-piercing),
            // not just snapshot metadata.
            if locator.css.is_some()
                && locator.xpath.is_none()
                && locator.text.is_none()
                && locator.role.is_none()
                && locator.accessible_name.is_none()
                && locator.label.is_none()
                && locator.placeholder.is_none()
                && locator.test_id.is_none()
                && locator.reference.is_none()
            {
                let sel = locator.css.as_deref().unwrap_or_default();
                let expr = format!(
                    "(() => {{ {DEEP_JS} let els; try {{ els = deepQueryAll({sel}); }} catch (e) {{ return {{ error: 'invalid_selector' }}; }} \
                     if (!els.length) return {{ present: false, count: 0 }}; \
                     const nth = {nth}; \
                     if (els.length > 1 && nth === null) return {{ present: true, count: els.length, ambiguous: true }}; \
                     const el = els[Math.min(nth || 0, els.length - 1)]; \
                     const r = el.getBoundingClientRect(); const cs = getComputedStyle(el); \
                     const visible = r.width > 0 && r.height > 0 && cs.display !== 'none' && cs.visibility !== 'hidden' && cs.opacity !== '0'; \
                     const isPassword = el.tagName === 'INPUT' && (el.type || '').toLowerCase() === 'password'; \
                     const value = ('value' in el && !isPassword) ? String(el.value).slice(0, {cap}) : null; \
                     return {{ present: true, count: els.length, tag: el.tagName.toLowerCase(), visible, \
                       enabled: !el.disabled, checked: ('checked' in el) ? !!el.checked : null, \
                       text: deepText(el, {cap}), value }}; }})()",
                    sel = serde_json::to_string(sel)?,
                    nth = serde_json::to_string(&locator.nth)?,
                    cap = MAX_PROBE_TEXT_CHARS,
                );
                let v = jx_dom::dom::evaluate(conn, &expr)?;
                if v.get("error").and_then(Value::as_str) == Some("invalid_selector") {
                    return Err(JxError::invalid_argument(format!(
                        "invalid CSS selector: {sel}"
                    )));
                }
                return Ok(observation_from_probe(&v));
            }
            match jx_dom::snapshot::resolve_locator_any(conn, &locator) {
                Ok(outcome) => {
                    let el = &outcome.element;
                    let state = json!({
                        "present": true,
                        "tag": el.tag,
                        "visible": el.visible,
                        "enabled": el.enabled,
                        "strategy": outcome.strategy,
                    });
                    let text = el.text.clone();
                    let fingerprint = json!({
                        "state": state,
                        "text": text,
                        "accessible_name": el.accessible_name,
                        "href": el.href,
                    });
                    Ok(Observation {
                        hash: jx_core::hash::sha256_hex(fingerprint.to_string().as_bytes()),
                        state,
                        text,
                    })
                }
                Err(e) if e.kind == ErrorKind::ElementNotFound => {
                    let state = json!({ "present": false, "count": 0 });
                    Ok(Observation {
                        hash: jx_core::hash::sha256_hex(state.to_string().as_bytes()),
                        state,
                        text: None,
                    })
                }
                Err(e) if e.kind == ErrorKind::AmbiguousLocator => {
                    let state = json!({ "present": true, "ambiguous": true });
                    Ok(Observation {
                        hash: jx_core::hash::sha256_hex(state.to_string().as_bytes()),
                        state,
                        text: None,
                    })
                }
                Err(e) => Err(e),
            }
        }
        WatchKind::Text => {
            let expr = format!(
                "(() => {{ {DEEP_JS} let el = document.body; \
                 if ({sel} !== null) {{ try {{ el = deepQuery({sel}); }} catch (e) {{ return {{ error: 'invalid_selector' }}; }} \
                   if (!el) return {{ present: false, scope_absent: true, text: '' }}; }} \
                 const hay = el ? deepText(el, {cap}) : ''; \
                 return {{ present: {needle} === null ? null : hay.toLowerCase().includes({needle}.toLowerCase()), \
                   scope_absent: false, text: hay }}; }})()",
                sel = serde_json::to_string(&spec.selector)?,
                needle = serde_json::to_string(&spec.text)?,
                cap = MAX_PROBE_TEXT_CHARS,
            );
            let v = jx_dom::dom::evaluate(conn, &expr)?;
            if v.get("error").and_then(Value::as_str) == Some("invalid_selector") {
                return Err(JxError::invalid_argument(format!(
                    "invalid CSS selector: {}",
                    spec.selector.as_deref().unwrap_or_default()
                )));
            }
            let text = v
                .get("text")
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_string();
            let state = json!({
                "present": v.get("present").cloned().unwrap_or(Value::Null),
                "scope_absent": v.get("scope_absent").and_then(Value::as_bool).unwrap_or(false),
                "text_length": text.chars().count(),
            });
            let fingerprint = json!({ "state": state, "text": text });
            Ok(Observation {
                hash: jx_core::hash::sha256_hex(fingerprint.to_string().as_bytes()),
                state,
                text: Some(text),
            })
        }
        WatchKind::Url => {
            let v = jx_dom::dom::evaluate(conn, "location.href")?;
            let url = v.as_str().unwrap_or_default().to_string();
            let matched = spec.url_pattern.as_ref().map(|pattern| {
                if pattern.contains('*') {
                    crate::page::glob_match(pattern, &url)
                } else {
                    url.contains(pattern.as_str())
                }
            });
            let state = json!({
                "url": truncate_chars(&jx_network::redact::redact_url(&url), 300),
                "matched": matched,
            });
            // Fingerprint over the full URL (hash only leaves this
            // process) plus the match flag.
            let fingerprint = json!({ "url": url, "matched": matched });
            Ok(Observation {
                hash: jx_core::hash::sha256_hex(fingerprint.to_string().as_bytes()),
                state,
                text: None,
            })
        }
    }
}

fn observation_from_probe(v: &Value) -> Observation {
    let text = v.get("text").and_then(Value::as_str).map(str::to_string);
    let state = json!({
        "present": v.get("present").and_then(Value::as_bool).unwrap_or(false),
        "count": v.get("count").cloned().unwrap_or(json!(0)),
        "ambiguous": v.get("ambiguous").and_then(Value::as_bool).unwrap_or(false),
        "tag": v.get("tag").cloned().unwrap_or(Value::Null),
        "visible": v.get("visible").cloned().unwrap_or(Value::Null),
        "enabled": v.get("enabled").cloned().unwrap_or(Value::Null),
        "checked": v.get("checked").cloned().unwrap_or(Value::Null),
    });
    let fingerprint = json!({
        "state": state,
        "text": text,
        "value": v.get("value").cloned().unwrap_or(Value::Null),
    });
    Observation {
        hash: jx_core::hash::sha256_hex(fingerprint.to_string().as_bytes()),
        state,
        text,
    }
}

// ----- Webhook destination validation + delivery -----

/// A validated webhook destination. `url` is operator/agent input
/// that may carry a token in its query: never log or return it
/// whole; `host` is the only part surfaces may show.
#[derive(Debug, Clone)]
pub struct WebhookTarget {
    url: String,
    scheme: String,
    host: String,
    port: u16,
    path_and_query: String,
    /// Resolved + validated addresses; delivery connects to one of
    /// these directly (no second DNS lookup to rebind).
    addrs: Vec<IpAddr>,
}

fn is_metadata_ip(ip: &IpAddr) -> bool {
    match ip {
        IpAddr::V4(v4) => *v4 == std::net::Ipv4Addr::new(169, 254, 169, 254),
        IpAddr::V6(v6) => *v6 == "fd00:ec2::254".parse::<std::net::Ipv6Addr>().unwrap(),
    }
}

fn is_metadata_host(host: &str) -> bool {
    matches!(
        host,
        "metadata.google.internal" | "metadata" | "169.254.169.254"
    )
}

/// Match one allowlist entry against host/port. Returns
/// `Some(exact)` on match: exact entries (not wildcard) are the
/// operator's explicit opt-in for private destinations.
fn allowlist_match(entry: &str, host: &str, port: u16) -> Option<bool> {
    let entry = entry.trim().to_ascii_lowercase();
    let (entry_host, entry_port) = if let Some(rest) = entry.strip_prefix('[') {
        let (ip, tail) = rest.split_once(']')?;
        match tail.strip_prefix(':') {
            Some(p) => (ip.to_string(), p.parse::<u16>().ok()),
            None if tail.is_empty() => (ip.to_string(), None),
            None => return None,
        }
    } else {
        match entry.rsplit_once(':') {
            Some((h, p)) if !h.contains(':') => (h.to_string(), p.parse::<u16>().ok()),
            _ => (entry.clone(), None),
        }
    };
    if let Some(p) = entry_port {
        if p != port {
            return None;
        }
    }
    if let Some(suffix) = entry_host.strip_prefix("*.") {
        // Wildcard matches subdomains only, never the apex.
        if host.len() > suffix.len() + 1
            && host.ends_with(suffix)
            && host.as_bytes()[host.len() - suffix.len() - 1] == b'.'
        {
            return Some(false);
        }
        return None;
    }
    if entry_host == host {
        return Some(true);
    }
    None
}

/// Validate a webhook URL against operator config. Fail-closed:
/// no allowlist, no match, metadata destination, userinfo,
/// fragment, non-http(s) scheme, or a private resolved address
/// without an exact allowlist entry all refuse the watch.
pub fn validate_webhook(url: &str, cfg: &WatchConfig) -> JxResult<WebhookTarget> {
    if cfg.webhook_allowed_hosts.is_empty() {
        return Err(JxError::permission_denied(
            "webhook watches are disabled: operator config watch.webhook_allowed_hosts is empty",
        ));
    }
    let (scheme, rest) = url
        .split_once("://")
        .ok_or_else(|| JxError::invalid_argument("webhook_url must be an http(s) URL"))?;
    let scheme = scheme.to_ascii_lowercase();
    if scheme != "http" && scheme != "https" {
        return Err(JxError::invalid_argument(
            "webhook_url scheme must be http or https",
        ));
    }
    if rest.contains('#') {
        return Err(JxError::invalid_argument(
            "webhook_url must not contain a fragment",
        ));
    }
    let (authority, path_and_query) = match rest.find('/') {
        Some(i) => (&rest[..i], rest[i..].to_string()),
        None => (rest, "/".to_string()),
    };
    if authority.contains('@') {
        return Err(JxError::invalid_argument(
            "webhook_url must not contain userinfo",
        ));
    }
    if authority.is_empty() || authority.contains(char::is_whitespace) {
        return Err(JxError::invalid_argument("webhook_url has no host"));
    }
    let default_port = if scheme == "https" { 443 } else { 80 };
    let (host, port) = if let Some(stripped) = authority.strip_prefix('[') {
        let (ip, tail) = stripped
            .split_once(']')
            .ok_or_else(|| JxError::invalid_argument("webhook_url IPv6 host is malformed"))?;
        let port = match tail.strip_prefix(':') {
            Some(p) => p
                .parse::<u16>()
                .map_err(|_| JxError::invalid_argument("webhook_url port is invalid"))?,
            None if tail.is_empty() => default_port,
            None => {
                return Err(JxError::invalid_argument(
                    "webhook_url authority is malformed",
                ))
            }
        };
        (ip.to_ascii_lowercase(), port)
    } else {
        match authority.rsplit_once(':') {
            Some((h, p)) if !h.contains(':') => (
                h.to_ascii_lowercase(),
                p.parse::<u16>()
                    .map_err(|_| JxError::invalid_argument("webhook_url port is invalid"))?,
            ),
            _ => (authority.to_ascii_lowercase(), default_port),
        }
    };
    if host.is_empty() || port == 0 {
        return Err(JxError::invalid_argument(
            "webhook_url host/port is invalid",
        ));
    }
    if is_metadata_host(&host) {
        return Err(JxError::permission_denied(
            "webhook_url points at a cloud metadata host, which is always refused",
        ));
    }
    let mut exact = false;
    let mut matched = false;
    for entry in &cfg.webhook_allowed_hosts {
        if let Some(is_exact) = allowlist_match(entry, &host, port) {
            matched = true;
            exact |= is_exact;
        }
    }
    if !matched {
        return Err(JxError::permission_denied(format!(
            "webhook host {host}:{port} is not in operator config watch.webhook_allowed_hosts"
        )));
    }
    // Resolve now and validate every answer; delivery connects to
    // a validated address directly, so a later rebind cannot move
    // the destination.
    let addrs: Vec<IpAddr> = if let Ok(ip) = host.parse::<IpAddr>() {
        vec![ip]
    } else {
        jx_network::policy::resolve_host_timeout(&host, port, Duration::from_secs(5))
    };
    if addrs.is_empty() {
        return Err(JxError::new(
            ErrorKind::NavigationFailed,
            format!("webhook host {host} did not resolve"),
        ));
    }
    for ip in &addrs {
        if is_metadata_ip(ip) {
            return Err(JxError::permission_denied(
                "webhook host resolves to a cloud metadata address, which is always refused",
            ));
        }
        if jx_network::policy::is_blocked_ip(ip) && !exact {
            return Err(JxError::permission_denied(format!(
                "webhook host {host} resolves to a private/loopback address; an exact watch.webhook_allowed_hosts entry (host:port) is required to allow it"
            )));
        }
    }
    // The signing secret must exist before the watch starts, so a
    // misconfigured operator setup fails at start, not silently at
    // first change. The value is never stored on the watch.
    webhook_secret(cfg)?;
    if scheme == "https" {
        // No TLS stack in the workspace (same stance as the REST
        // server): https delivery shells out to curl, pinned to a
        // validated address. Fail at start if curl is absent.
        let ok = std::process::Command::new("curl")
            .arg("--version")
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .status()
            .map(|s| s.success())
            .unwrap_or(false);
        if !ok {
            return Err(JxError::new(
                ErrorKind::Unsupported,
                "https webhook delivery needs curl on PATH (no TLS stack in this runtime); use an http receiver on a trusted network or install curl",
            ));
        }
    }
    Ok(WebhookTarget {
        url: url.to_string(),
        scheme,
        host,
        port,
        path_and_query,
        addrs,
    })
}

fn webhook_secret(cfg: &WatchConfig) -> JxResult<String> {
    let secret = std::env::var(&cfg.webhook_secret_env).map_err(|_| {
        JxError::new(
            ErrorKind::Configuration,
            format!(
                "webhook signing secret env var {} is not set",
                cfg.webhook_secret_env
            ),
        )
    })?;
    if secret.len() < 16 {
        return Err(JxError::new(
            ErrorKind::Configuration,
            format!(
                "webhook signing secret in {} must be at least 16 chars",
                cfg.webhook_secret_env
            ),
        ));
    }
    Ok(secret)
}

/// Deliver one signed payload. Returns the HTTP status on any
/// completed response (2xx = success); transport errors are
/// `Err` with a content-free message. Redirects never followed.
fn deliver_once(
    target: &WebhookTarget,
    cfg: &WatchConfig,
    payload: &[u8],
    event_name: &str,
    delivery_id: &str,
) -> Result<u16, String> {
    let secret = webhook_secret(cfg).map_err(|e| e.message)?;
    let signature = format!(
        "sha256={}",
        jx_core::hash::hmac_sha256_hex(secret.as_bytes(), payload)
    );
    let timeout = Duration::from_millis(cfg.webhook_timeout_ms);
    if target.scheme == "https" {
        return deliver_https_curl(
            target,
            payload,
            event_name,
            delivery_id,
            &signature,
            timeout,
        );
    }
    let mut last_err = "no address".to_string();
    for ip in &target.addrs {
        match deliver_http(
            target,
            *ip,
            payload,
            event_name,
            delivery_id,
            &signature,
            timeout,
        ) {
            Ok(status) => return Ok(status),
            Err(e) => last_err = e,
        }
    }
    Err(last_err)
}

fn deliver_http(
    target: &WebhookTarget,
    ip: IpAddr,
    payload: &[u8],
    event_name: &str,
    delivery_id: &str,
    signature: &str,
    timeout: Duration,
) -> Result<u16, String> {
    let addr = SocketAddr::new(ip, target.port);
    let mut stream = TcpStream::connect_timeout(&addr, timeout)
        .map_err(|e| format!("connect failed: {}", e.kind()))?;
    let _ = stream.set_read_timeout(Some(timeout));
    let _ = stream.set_write_timeout(Some(timeout));
    let host_header = if ip.is_ipv6() {
        format!("[{}]:{}", target.host, target.port)
    } else {
        format!("{}:{}", target.host, target.port)
    };
    let head = format!(
        "POST {} HTTP/1.1\r\nHost: {}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nX-JX-Event: {}\r\nX-JX-Delivery: {}\r\nX-JX-Signature: {}\r\nConnection: close\r\n\r\n",
        target.path_and_query,
        host_header,
        payload.len(),
        event_name,
        delivery_id,
        signature,
    );
    stream
        .write_all(head.as_bytes())
        .and_then(|_| stream.write_all(payload))
        .map_err(|e| format!("write failed: {}", e.kind()))?;
    // Status line only; the response body is the receiver's and is
    // never stored or surfaced.
    let mut buf = [0u8; 512];
    let n = stream
        .read(&mut buf)
        .map_err(|e| format!("read failed: {}", e.kind()))?;
    let head = String::from_utf8_lossy(&buf[..n]);
    let status: u16 = head
        .split_whitespace()
        .nth(1)
        .and_then(|s| s.parse().ok())
        .ok_or_else(|| "malformed webhook response".to_string())?;
    Ok(status)
}

fn deliver_https_curl(
    target: &WebhookTarget,
    payload: &[u8],
    event_name: &str,
    delivery_id: &str,
    signature: &str,
    timeout: Duration,
) -> Result<u16, String> {
    use std::process::{Command, Stdio};
    // Pin DNS to a validated address (--resolve) so curl cannot be
    // rebound between our check and its connect; certificate
    // verification still uses the hostname. Payload goes over
    // stdin; the signature header is not a secret. The URL itself
    // is an argument (visible in the process list) — operators
    // should not put credentials in webhook URL queries.
    let ip = target.addrs[0];
    let resolve = format!("{}:{}:{}", target.host, target.port, ip);
    let max_time = format!("{:.3}", timeout.as_secs_f64());
    let mut child = Command::new("curl")
        .args([
            "--silent",
            "--show-error",
            "--proto",
            "=https",
            "--tlsv1.2",
            "--max-time",
            &max_time,
            "--resolve",
            &resolve,
            "-H",
            "Content-Type: application/json",
            "-H",
            &format!("X-JX-Event: {event_name}"),
            "-H",
            &format!("X-JX-Delivery: {delivery_id}"),
            "-H",
            &format!("X-JX-Signature: {signature}"),
            "--data-binary",
            "@-",
            "-o",
            if cfg!(windows) { "NUL" } else { "/dev/null" },
            "-w",
            "%{http_code}",
            &target.url,
        ])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|e| format!("curl spawn failed: {}", e.kind()))?;
    if let Some(mut stdin) = child.stdin.take() {
        let _ = stdin.write_all(payload);
    }
    let out = child
        .wait_with_output()
        .map_err(|e| format!("curl wait failed: {}", e.kind()))?;
    let code = String::from_utf8_lossy(&out.stdout);
    let status: u16 = code
        .trim()
        .parse()
        .map_err(|_| "curl delivery failed".to_string())?;
    if status == 0 {
        return Err("curl delivery failed".to_string());
    }
    Ok(status)
}

/// Deliver with bounded retries; record the outcome on the watch.
/// Runs on the poll thread, so a slow receiver delays the next
/// poll by at most attempts × timeout (documented).
fn deliver_webhook(watch: &Watch, target: &WebhookTarget, cfg: &WatchConfig, event: &Value) {
    let payload = event.to_string().into_bytes();
    let event_name = event
        .get("type")
        .and_then(Value::as_str)
        .unwrap_or("page.changed")
        .to_string();
    let seq = event.get("seq").and_then(Value::as_u64).unwrap_or(0);
    let delivery_id = format!("{}-{seq}", watch.id);
    let mut outcome: Result<u16, String> = Err("not attempted".into());
    for attempt in 0..WEBHOOK_ATTEMPTS {
        if attempt > 0 {
            std::thread::sleep(Duration::from_millis(250 * attempt as u64));
        }
        outcome = deliver_once(target, cfg, &payload, &event_name, &delivery_id);
        if matches!(outcome, Ok(200..=299)) {
            break;
        }
    }
    let mut inner = watch.inner.lock().unwrap_or_else(|e| e.into_inner());
    if let Some(status) = &mut inner.webhook {
        match outcome {
            Ok(code) if (200..=299).contains(&code) => {
                status.deliveries += 1;
                status.last_status = Some(code);
                status.last_error = None;
            }
            Ok(code) => {
                status.failures += 1;
                status.last_status = Some(code);
                status.last_error = Some(format!("receiver answered HTTP {code}"));
            }
            Err(e) => {
                status.failures += 1;
                status.last_error = Some(truncate_chars(&e, 200));
            }
        }
    }
}

// ----- Watch lifecycle -----

/// Start a watch: capture the baseline synchronously (so invalid
/// selectors and dead tabs fail at start), then spawn the poll
/// thread. `conn` must already be attached to the tab.
pub fn start_watch(
    session_id: &str,
    tab_id: &str,
    spec: WatchSpec,
    cfg: WatchConfig,
    mut conn: CdpConnection,
) -> JxResult<Arc<Watch>> {
    spec.validate()?;
    let webhook = match &spec.webhook_url {
        Some(url) => Some(validate_webhook(url, &cfg)?),
        None => None,
    };
    let baseline = probe(&mut conn, &spec)?;
    let watch = Arc::new(Watch {
        id: WatchId::new(),
        session_id: session_id.to_string(),
        tab_id: tab_id.to_string(),
        kind: spec.kind.clone(),
        interval_ms: spec.interval_ms,
        ttl_seconds: spec.ttl_seconds,
        include_text: spec.include_text,
        created_unix_ms: now_unix_ms(),
        inner: Mutex::new(WatchInner {
            state: "active",
            baseline_hash: baseline.hash.clone(),
            last_hash: baseline.hash,
            last_state: baseline.state,
            events: Vec::new(),
            events_dropped: 0,
            next_seq: 1,
            polls: 1,
            consecutive_failures: 0,
            last_error: None,
            webhook: webhook.as_ref().map(|t| WebhookStatus {
                host: t.host.clone(),
                deliveries: 0,
                failures: 0,
                last_status: None,
                last_error: None,
            }),
            stop_requested: false,
        }),
        changed: Condvar::new(),
    });
    let thread_watch = Arc::clone(&watch);
    std::thread::spawn(move || poll_loop(thread_watch, spec, cfg, webhook, conn));
    Ok(watch)
}

fn poll_loop(
    watch: Arc<Watch>,
    spec: WatchSpec,
    cfg: WatchConfig,
    webhook: Option<WebhookTarget>,
    mut conn: CdpConnection,
) {
    let deadline = Instant::now() + Duration::from_secs(spec.ttl_seconds);
    let interval = Duration::from_millis(spec.interval_ms);
    loop {
        // Sleep in slices so stop/TTL are honored promptly even at
        // the maximum interval.
        let wake = Instant::now() + interval;
        loop {
            {
                let inner = watch.inner.lock().unwrap_or_else(|e| e.into_inner());
                if inner.stop_requested || inner.state != "active" {
                    return;
                }
            }
            if Instant::now() >= deadline {
                finish(&watch, &spec, &cfg, webhook.as_ref(), "expired");
                return;
            }
            let remaining = wake.saturating_duration_since(Instant::now());
            if remaining.is_zero() {
                break;
            }
            std::thread::sleep(remaining.min(Duration::from_millis(100)));
        }
        match probe(&mut conn, &spec) {
            Ok(obs) => {
                let event = {
                    let mut inner = watch.inner.lock().unwrap_or_else(|e| e.into_inner());
                    if inner.stop_requested || inner.state != "active" {
                        return;
                    }
                    inner.polls += 1;
                    inner.consecutive_failures = 0;
                    inner.last_error = None;
                    if obs.hash == inner.last_hash {
                        inner.last_state = obs.state;
                        None
                    } else {
                        let seq = inner.next_seq;
                        inner.next_seq += 1;
                        let mut event = json!({
                            "type": "page.changed",
                            "seq": seq,
                            "watch_id": watch.id.to_string(),
                            "session_id": watch.session_id,
                            "tab_id": watch.tab_id,
                            "kind": watch.kind.as_str(),
                            "at_unix_ms": now_unix_ms(),
                            "previous_hash": inner.last_hash,
                            "hash": obs.hash,
                            "previous_state": inner.last_state,
                            "state": obs.state,
                        });
                        if spec.include_text {
                            event["text"] = json!(obs
                                .text
                                .as_deref()
                                .map(|t| truncate_chars(t, MAX_EVENT_TEXT_CHARS)));
                        }
                        inner.last_hash = obs.hash;
                        inner.last_state = obs.state;
                        watch.push_event(&mut inner, event.clone());
                        Some(event)
                    }
                };
                if let (Some(event), Some(target)) = (event, &webhook) {
                    deliver_webhook(&watch, target, &cfg, &event);
                }
            }
            Err(e) => {
                let give_up = {
                    let mut inner = watch.inner.lock().unwrap_or_else(|e| e.into_inner());
                    if inner.stop_requested || inner.state != "active" {
                        return;
                    }
                    inner.polls += 1;
                    inner.consecutive_failures += 1;
                    inner.last_error = Some(truncate_chars(&e.message, 200));
                    inner.consecutive_failures >= MAX_CONSECUTIVE_FAILURES
                };
                if give_up {
                    finish(&watch, &spec, &cfg, webhook.as_ref(), "error");
                    return;
                }
            }
        }
    }
}

/// Terminal transition (expired/error): record an event and notify
/// the webhook so receivers learn the watch ended.
fn finish(
    watch: &Watch,
    spec: &WatchSpec,
    cfg: &WatchConfig,
    webhook: Option<&WebhookTarget>,
    state: &'static str,
) {
    let event = {
        let mut inner = watch.inner.lock().unwrap_or_else(|e| e.into_inner());
        if inner.state != "active" {
            return;
        }
        inner.state = state;
        let seq = inner.next_seq;
        inner.next_seq += 1;
        let event = json!({
            "type": if state == "expired" { "watch.expired" } else { "watch.error" },
            "seq": seq,
            "watch_id": watch.id.to_string(),
            "session_id": watch.session_id,
            "tab_id": watch.tab_id,
            "kind": watch.kind.as_str(),
            "at_unix_ms": now_unix_ms(),
            "hash": inner.last_hash,
            "state": inner.last_state,
            "error": inner.last_error,
            "include_text": spec.include_text,
        });
        watch.push_event(&mut inner, event.clone());
        event
    };
    if let Some(target) = webhook {
        deliver_webhook(watch, target, cfg, &event);
    }
}

/// Retained-watch pruning for the session list.
pub fn prune_watches(watches: &mut Vec<Arc<Watch>>) {
    while watches.len() > MAX_RETAINED_WATCHES {
        // Drop the oldest terminal watch; never drop an active one.
        let Some(pos) = watches.iter().position(|w| !w.is_active()) else {
            break;
        };
        watches.remove(pos);
    }
}

impl crate::session::Session {
    /// Start a page-change watch on a tab (active tab by
    /// default). Baseline is captured synchronously; polling then
    /// runs on its own thread/connection. `cfg` is the operator
    /// watch config (webhook allowlist/signing) snapshot at start.
    pub fn start_watch(&mut self, spec: WatchSpec, cfg: WatchConfig) -> JxResult<Value> {
        spec.validate()?;
        let active = self.watches.iter().filter(|w| w.is_active()).count();
        if active >= MAX_WATCHES_PER_SESSION {
            return Err(JxError::new(
                ErrorKind::ResourceExhausted,
                format!("watch limit reached ({MAX_WATCHES_PER_SESSION} active per session)"),
            ));
        }
        let (tab_id, target_id) = match &spec.tab_id {
            Some(id) => {
                let page = self
                    .pages
                    .iter()
                    .find(|p| p.id.as_str() == id || &p.target_id == id)
                    .ok_or_else(|| {
                        JxError::not_found(format!("no tab {id} in session {}", self.id))
                    })?;
                (page.id.to_string(), page.target_id.clone())
            }
            None => {
                let page = self.active()?;
                (page.id.to_string(), page.target_id.clone())
            }
        };
        // Dedicated connection for the poll thread: browser-level
        // + flat attach, the same shape as a context-mode page.
        // Fetch interception stays on the page's own connection;
        // this connection only evaluates the fixed probe.
        let mut conn = self.browser_conn()?;
        conn.attach_flat(&target_id)?;
        let watch = start_watch(&self.id.to_string(), &tab_id, spec, cfg, conn)?;
        let info = watch.info(false);
        self.watches.push(watch);
        prune_watches(&mut self.watches);
        self.touch();
        Ok(json!({ "watch": info }))
    }

    /// All retained watches with their events.
    pub fn list_watches(&mut self) -> Value {
        self.touch();
        json!({
            "watches": self.watches.iter().map(|w| w.info(true)).collect::<Vec<_>>(),
            "max_active": MAX_WATCHES_PER_SESSION,
        })
    }

    /// Shared handle for waiting without the session lock.
    pub fn watch_handle(&self, watch_id: &str) -> JxResult<Arc<Watch>> {
        self.watches
            .iter()
            .find(|w| w.id.as_str() == watch_id)
            .cloned()
            .ok_or_else(|| {
                JxError::not_found(format!("no watch {watch_id} in session {}", self.id))
            })
    }

    /// Stop one watch (events stay readable).
    pub fn stop_watch(&mut self, watch_id: &str) -> JxResult<Value> {
        let watch = self.watch_handle(watch_id)?;
        watch.stop();
        self.touch();
        Ok(json!({ "watch": watch.info(false) }))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn cfg(hosts: &[&str]) -> WatchConfig {
        WatchConfig {
            webhook_allowed_hosts: hosts.iter().map(|s| s.to_string()).collect(),
            webhook_secret_env: "JX_WATCH_TEST_SECRET".into(),
            webhook_timeout_ms: 1000,
        }
    }

    #[test]
    fn spec_validation_bounds() {
        assert!(WatchSpec::from_json(&json!({"kind":"locator","selector":"#a"})).is_ok());
        assert!(WatchSpec::from_json(&json!({"kind":"locator"})).is_err());
        assert!(WatchSpec::from_json(&json!({"kind":"text","text":"hi","selector":"#a"})).is_ok());
        assert!(WatchSpec::from_json(&json!({"kind":"url","url_pattern":"/done"})).is_ok());
        assert!(WatchSpec::from_json(&json!({"kind":"url","include_text":true})).is_err());
        assert!(
            WatchSpec::from_json(&json!({"kind":"locator","selector":"#a","interval_ms":10}))
                .is_err()
        );
        assert!(
            WatchSpec::from_json(&json!({"kind":"locator","selector":"#a","ttl_seconds":5}))
                .is_err()
        );
        assert!(
            WatchSpec::from_json(&json!({"kind":"locator","selector":"#a","bogus":1})).is_err()
        );
        assert!(WatchSpec::from_json(&json!({"kind":"nope"})).is_err());
        // Coordinates cannot be watched.
        assert!(
            WatchSpec::from_json(&json!({"kind":"locator","locator":{"coordinates":[1,2]}}))
                .is_err()
        );
    }

    #[test]
    fn webhook_allowlist_and_private_rules() {
        std::env::set_var("JX_WATCH_TEST_SECRET", "test-secret-at-least-16");
        // No allowlist = disabled.
        assert!(validate_webhook("http://127.0.0.1:9/hook", &cfg(&[])).is_err());
        // Private destination without an exact entry is refused,
        // even when a wildcard matches the name.
        assert!(validate_webhook("http://127.0.0.1:8123/hook", &cfg(&["*.example.com"])).is_err());
        assert!(validate_webhook("http://localhost:8123/hook", &cfg(&["*.localhost"])).is_err());
        // Exact host:port entry is the operator opt-in.
        let ok = validate_webhook(
            "http://127.0.0.1:8123/hook?token=abc",
            &cfg(&["127.0.0.1:8123"]),
        )
        .unwrap();
        assert_eq!(ok.host, "127.0.0.1");
        assert_eq!(ok.port, 8123);
        // Wrong port does not match the exact entry.
        assert!(validate_webhook("http://127.0.0.1:9999/hook", &cfg(&["127.0.0.1:8123"])).is_err());
        // Metadata always refused, even allowlisted exactly.
        assert!(validate_webhook(
            "http://169.254.169.254/latest/meta-data",
            &cfg(&["169.254.169.254"])
        )
        .is_err());
        assert!(validate_webhook(
            "http://metadata.google.internal/computeMetadata/v1",
            &cfg(&["metadata.google.internal"])
        )
        .is_err());
        // Userinfo/fragment/scheme refused.
        assert!(validate_webhook(
            "http://user:pass@127.0.0.1:8123/h",
            &cfg(&["127.0.0.1:8123"])
        )
        .is_err());
        assert!(
            validate_webhook("http://127.0.0.1:8123/h#frag", &cfg(&["127.0.0.1:8123"])).is_err()
        );
        assert!(validate_webhook("ftp://127.0.0.1:8123/h", &cfg(&["127.0.0.1:8123"])).is_err());
        // Wildcard matches subdomains, not the apex (IP-literal
        // public destination avoids DNS in the test).
        assert!(allowlist_match("*.example.com", "hooks.example.com", 443) == Some(false));
        assert!(allowlist_match("*.example.com", "example.com", 443).is_none());
        assert!(allowlist_match("*.example.com:8443", "hooks.example.com", 443).is_none());
        assert!(allowlist_match("hooks.example.com", "hooks.example.com", 443) == Some(true));
        std::env::remove_var("JX_WATCH_TEST_SECRET");
        // Missing secret fails closed at validation.
        assert!(validate_webhook("http://127.0.0.1:8123/hook", &cfg(&["127.0.0.1:8123"])).is_err());
    }
}
