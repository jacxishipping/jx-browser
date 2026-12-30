//! Server hardening primitives: token-bucket rate limiting, the audit
//! log, and trusted-proxy client-IP resolution.
//!
//! Everything here is bounded and content-free: rate-limit keys are
//! principal names or IP addresses, audit entries carry who/what/when/
//! outcome only (never request bodies, headers, tokens, typed text or
//! unredacted URLs), and both structures cap their memory regardless
//! of what a client sends.

use serde::Serialize;
use std::collections::{BTreeMap, VecDeque};
use std::io::Write;
use std::net::IpAddr;
use std::path::PathBuf;
use std::sync::Mutex;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

// ---------------------------------------------------------------------
// Rate limiting
// ---------------------------------------------------------------------

/// One token bucket. Refills continuously at `per_minute`/60 tokens
/// per second up to `burst`.
#[derive(Debug, Clone)]
struct Bucket {
    tokens: f64,
    per_minute: u64,
    burst: u64,
    last: Instant,
    last_seen: Instant,
}

impl Bucket {
    fn new(per_minute: u64, burst: u64, now: Instant) -> Self {
        Self {
            tokens: burst as f64,
            per_minute,
            burst,
            last: now,
            last_seen: now,
        }
    }

    /// Refill and try to take one token. `Err(ms)` is how long until
    /// one token is available again.
    fn take(&mut self, per_minute: u64, burst: u64, now: Instant) -> Result<(), u64> {
        // Live config reload may change the parameters under an
        // existing bucket: adopt them, capping the balance at the new
        // burst so a tightened limit bites immediately.
        self.per_minute = per_minute;
        self.burst = burst;
        let elapsed = now.saturating_duration_since(self.last).as_secs_f64();
        self.last = now;
        self.last_seen = now;
        let refill = elapsed * (per_minute as f64 / 60.0);
        self.tokens = (self.tokens + refill).min(burst as f64);
        if self.tokens >= 1.0 {
            self.tokens -= 1.0;
            Ok(())
        } else {
            let deficit = 1.0 - self.tokens;
            let wait_s = deficit / (per_minute as f64 / 60.0);
            Err((wait_s * 1000.0).ceil().max(1.0) as u64)
        }
    }
}

/// Hard cap on tracked buckets per limiter. Keys are principal names
/// (config-bounded) or client IPs (attacker-controlled), so the map
/// must not grow without bound under IP rotation.
pub const MAX_RATE_BUCKETS: usize = 8192;

/// Token buckets keyed by an opaque string (principal or IP).
#[derive(Debug, Default)]
pub struct RateLimiter {
    buckets: Mutex<BTreeMap<String, Bucket>>,
}

impl RateLimiter {
    pub fn new() -> Self {
        Self::default()
    }

    /// Take one token for `key` under (`per_minute`, `burst`).
    /// `Err(retry_after_ms)` when the bucket is empty.
    pub fn check(&self, key: &str, per_minute: u64, burst: u64) -> Result<(), u64> {
        self.check_at(key, per_minute, burst, Instant::now())
    }

    fn check_at(&self, key: &str, per_minute: u64, burst: u64, now: Instant) -> Result<(), u64> {
        let mut buckets = self.buckets.lock().unwrap_or_else(|e| e.into_inner());
        if !buckets.contains_key(key) && buckets.len() >= MAX_RATE_BUCKETS {
            // Evict the least-recently-seen bucket. An attacker
            // rotating source IPs can evict idle buckets, but a
            // bucket in active use keeps refreshing `last_seen`, and
            // the per-IP limit is a flood brake, not an identity
            // boundary (the per-principal bucket is).
            if let Some(oldest) = buckets
                .iter()
                .min_by_key(|(_, b)| b.last_seen)
                .map(|(k, _)| k.clone())
            {
                buckets.remove(&oldest);
            }
        }
        buckets
            .entry(key.to_string())
            .or_insert_with(|| Bucket::new(per_minute, burst, now))
            .take(per_minute, burst, now)
    }

    /// Number of tracked buckets (metrics/tests).
    pub fn len(&self) -> usize {
        self.buckets.lock().unwrap_or_else(|e| e.into_inner()).len()
    }

    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }
}

// ---------------------------------------------------------------------
// Trusted proxies / client IP
// ---------------------------------------------------------------------

/// An IP network in CIDR form (`10.0.0.0/8`, `::1/128`, or a bare IP
/// meaning a host route).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct IpNet {
    addr: IpAddr,
    prefix: u32,
}

impl IpNet {
    pub fn parse(s: &str) -> Option<Self> {
        let (addr, prefix) = match s.split_once('/') {
            Some((a, p)) => (a.parse::<IpAddr>().ok()?, p.parse::<u32>().ok()?),
            None => {
                let addr = s.parse::<IpAddr>().ok()?;
                let bits = if addr.is_ipv4() { 32 } else { 128 };
                (addr, bits)
            }
        };
        let bits = if addr.is_ipv4() { 32 } else { 128 };
        if prefix > bits {
            return None;
        }
        Some(Self { addr, prefix })
    }

    pub fn contains(&self, ip: IpAddr) -> bool {
        // Normalize IPv4-mapped IPv6 so `::ffff:10.0.0.1` matches an
        // IPv4 trusted range and vice versa.
        let ip = normalize_ip(ip);
        let net = normalize_ip(self.addr);
        match (net, ip) {
            (IpAddr::V4(n), IpAddr::V4(i)) => {
                if self.prefix == 0 {
                    return true;
                }
                let mask = u32::MAX << (32 - self.prefix.min(32));
                (u32::from(n) & mask) == (u32::from(i) & mask)
            }
            (IpAddr::V6(n), IpAddr::V6(i)) => {
                if self.prefix == 0 {
                    return true;
                }
                let mask = u128::MAX << (128 - self.prefix.min(128));
                (u128::from(n) & mask) == (u128::from(i) & mask)
            }
            _ => false,
        }
    }
}

fn normalize_ip(ip: IpAddr) -> IpAddr {
    match ip {
        IpAddr::V6(v6) => match v6.to_ipv4_mapped() {
            Some(v4) => IpAddr::V4(v4),
            None => ip,
        },
        v4 => v4,
    }
}

/// Resolve the client IP for rate limiting and audit.
///
/// Forwarded headers are honored **only** when the direct peer is in
/// `trusted` — otherwise any client could spoof `X-Forwarded-For` to
/// evade per-IP limits or poison the audit log. When trusted, the
/// chain is walked right-to-left skipping trusted hops; the first
/// untrusted address is the client. A malformed chain falls back to
/// the peer address (fail closed to the identity we can verify).
pub fn client_ip(peer: IpAddr, forwarded_for: Option<&str>, trusted: &[IpNet]) -> IpAddr {
    if trusted.is_empty() || !trusted.iter().any(|n| n.contains(peer)) {
        return peer;
    }
    let Some(chain) = forwarded_for else {
        return peer;
    };
    let mut hops: Vec<IpAddr> = Vec::new();
    for part in chain.split(',') {
        let part = part.trim();
        if part.is_empty() {
            continue;
        }
        match part.parse::<IpAddr>() {
            Ok(ip) => hops.push(ip),
            // One malformed hop invalidates the chain: do not guess.
            Err(_) => return peer,
        }
        if hops.len() > 32 {
            return peer;
        }
    }
    for hop in hops.iter().rev() {
        if !trusted.iter().any(|n| n.contains(*hop)) {
            return *hop;
        }
    }
    hops.first().copied().unwrap_or(peer)
}

/// Whether `X-Forwarded-Proto` may be believed: same trust rule as
/// the client IP. Returns the proto only from a trusted peer.
pub fn forwarded_proto<'a>(
    peer: IpAddr,
    header: Option<&'a str>,
    trusted: &[IpNet],
) -> Option<&'a str> {
    if trusted.is_empty() || !trusted.iter().any(|n| n.contains(peer)) {
        return None;
    }
    header.map(str::trim).filter(|p| !p.is_empty())
}

// ---------------------------------------------------------------------
// Audit log
// ---------------------------------------------------------------------

/// One audit record: who did what, when, and how it ended. No
/// content: no bodies, headers, tokens, URLs (route is a template),
/// typed text, or page data ever lands here.
#[derive(Debug, Clone, Serialize, PartialEq)]
pub struct AuditEntry {
    /// Monotonic sequence within this process (starts at 1).
    pub seq: u64,
    /// Wall-clock time, milliseconds since the Unix epoch.
    pub at_unix_ms: u64,
    /// `rest`, `mcp`, `cdp`, `events`, or `screencast`.
    pub surface: String,
    /// Principal: `operator`, a scoped-token name, or `anonymous`
    /// (auth failed / no credential presented).
    pub principal: String,
    /// HTTP method or MCP tool name.
    pub action: String,
    /// Route template with ids replaced (`/v1/sessions/{id}/click`),
    /// never the raw path or query string.
    pub route: String,
    /// HTTP status, or 200/500-style outcome code for MCP.
    pub status: u16,
    /// `ok`, `denied`, `rate_limited`, or `error`.
    pub outcome: String,
    /// Session id when the route names one (an identifier, not a
    /// credential).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub session_id: Option<String>,
    /// Client IP after trusted-proxy resolution, REST surfaces only.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub remote_ip: Option<String>,
    pub duration_ms: u64,
}

/// Bounded in-memory audit ring with an optional append-only JSONL
/// file sink (rotated once at a size cap).
pub struct AuditLog {
    inner: Mutex<AuditInner>,
}

struct AuditInner {
    enabled: bool,
    capacity: usize,
    ring: VecDeque<AuditEntry>,
    next_seq: u64,
    dropped: u64,
    file: Option<PathBuf>,
    file_max_bytes: u64,
    file_bytes: u64,
    file_errors: u64,
}

impl Default for AuditLog {
    fn default() -> Self {
        Self::new(crate::config::AuditConfig::default())
    }
}

impl AuditLog {
    pub fn new(cfg: crate::config::AuditConfig) -> Self {
        let file_bytes = cfg
            .file
            .as_ref()
            .and_then(|p| std::fs::metadata(p).ok())
            .map(|m| m.len())
            .unwrap_or(0);
        Self {
            inner: Mutex::new(AuditInner {
                enabled: cfg.enabled,
                capacity: cfg.capacity.max(1),
                ring: VecDeque::new(),
                next_seq: 1,
                dropped: 0,
                file: cfg.file,
                file_max_bytes: cfg.file_max_bytes,
                file_bytes,
                file_errors: 0,
            }),
        }
    }

    /// Apply reloaded audit settings live. Shrinking the capacity
    /// trims the ring (counted as dropped); switching the file sink
    /// starts appending to the new path.
    pub fn reconfigure(&self, cfg: crate::config::AuditConfig) {
        let mut inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        inner.enabled = cfg.enabled;
        inner.capacity = cfg.capacity.max(1);
        while inner.ring.len() > inner.capacity {
            inner.ring.pop_front();
            inner.dropped += 1;
        }
        if inner.file != cfg.file {
            inner.file_bytes = cfg
                .file
                .as_ref()
                .and_then(|p| std::fs::metadata(p).ok())
                .map(|m| m.len())
                .unwrap_or(0);
            inner.file = cfg.file;
        }
        inner.file_max_bytes = cfg.file_max_bytes;
    }

    /// Append one entry. Fields are truncated to bounded lengths so a
    /// crafted action/route string cannot bloat the ring or file.
    #[allow(clippy::too_many_arguments)]
    pub fn record(
        &self,
        surface: &str,
        principal: &str,
        action: &str,
        route: &str,
        status: u16,
        outcome: &str,
        session_id: Option<&str>,
        remote_ip: Option<IpAddr>,
        duration: Duration,
    ) {
        fn trunc(s: &str, max: usize) -> String {
            s.chars().take(max).collect()
        }
        let mut inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        if !inner.enabled {
            return;
        }
        let entry = AuditEntry {
            seq: inner.next_seq,
            at_unix_ms: SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .map(|d| d.as_millis() as u64)
                .unwrap_or(0),
            surface: trunc(surface, 32),
            principal: trunc(principal, 64),
            action: trunc(action, 64),
            route: trunc(route, 256),
            status,
            outcome: trunc(outcome, 32),
            session_id: session_id.map(|s| trunc(s, 64)),
            remote_ip: remote_ip.map(|ip| ip.to_string()),
            duration_ms: duration.as_millis() as u64,
        };
        inner.next_seq += 1;
        if inner.ring.len() >= inner.capacity {
            inner.ring.pop_front();
            inner.dropped += 1;
        }
        if let Some(path) = inner.file.clone() {
            match append_audit_file(&path, &entry, inner.file_max_bytes, inner.file_bytes) {
                Ok(written) => inner.file_bytes = written,
                Err(_) => {
                    inner.file_errors += 1;
                    // The ring still holds the entry; a broken file
                    // sink must not fail the request being audited.
                    if inner.file_errors == 1 {
                        crate::log::warn(
                            "jx-audit",
                            "audit file append failed; entries continue in the in-memory ring",
                        );
                    }
                }
            }
        }
        inner.ring.push_back(entry);
    }

    /// Most recent `limit` entries with `seq > since_seq`, oldest
    /// first. `limit` is clamped by the caller-facing surfaces.
    pub fn entries(&self, since_seq: u64, limit: usize) -> Vec<AuditEntry> {
        let inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        let matching: Vec<&AuditEntry> = inner.ring.iter().filter(|e| e.seq > since_seq).collect();
        let start = matching.len().saturating_sub(limit);
        matching[start..].iter().map(|e| (*e).clone()).collect()
    }

    /// (entries held, dropped by ring rotation, file append errors,
    /// next sequence).
    pub fn stats(&self) -> (usize, u64, u64, u64) {
        let inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        (
            inner.ring.len(),
            inner.dropped,
            inner.file_errors,
            inner.next_seq,
        )
    }
}

/// Append one JSON line, rotating `path` to `path.1` (overwriting)
/// when it would exceed `max_bytes`. Returns the new file size.
/// The file is created `0600` on Unix: audit trails name principals
/// and session ids, so treat them like other operator data.
fn append_audit_file(
    path: &PathBuf,
    entry: &AuditEntry,
    max_bytes: u64,
    current_bytes: u64,
) -> std::io::Result<u64> {
    let mut line = serde_json::to_string(entry).unwrap_or_default();
    line.push('\n');
    let mut size = current_bytes;
    if max_bytes > 0 && size > 0 && size + line.len() as u64 > max_bytes {
        let rotated = PathBuf::from(format!("{}.1", path.display()));
        let _ = std::fs::remove_file(&rotated);
        std::fs::rename(path, &rotated)?;
        size = 0;
    }
    if let Some(parent) = path.parent() {
        if !parent.as_os_str().is_empty() {
            std::fs::create_dir_all(parent)?;
        }
    }
    let mut opts = std::fs::OpenOptions::new();
    opts.create(true).append(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.mode(0o600);
    }
    let mut f = opts.open(path)?;
    f.write_all(line.as_bytes())?;
    Ok(size + line.len() as u64)
}

/// Normalize a request path into an audit route template: session,
/// checkpoint and route-rule ids become placeholders so the log
/// carries the shape of the call, not identifiers beyond the
/// session id recorded separately. Query strings never reach here
/// (the HTTP layer strips them into `query_string`).
pub fn route_template(path: &str) -> String {
    let segs: Vec<&str> = path.split('/').filter(|s| !s.is_empty()).collect();
    let mut out: Vec<String> = Vec::with_capacity(segs.len());
    let mut prev = "";
    for seg in segs {
        let placeholder = match prev {
            "sessions" => Some("{id}"),
            "checkpoints" | "baselines" => Some("{id}"),
            "routes" if seg.chars().all(|c| c.is_ascii_digit()) => Some("{rule_id}"),
            _ => None,
        };
        out.push(placeholder.unwrap_or(seg).to_string());
        prev = seg;
    }
    format!("/{}", out.join("/"))
}

// ---------------------------------------------------------------------
// Live auth state + config reload (token rotation / revocation)
// ---------------------------------------------------------------------

use crate::config::{ApiTokenConfig, BrowserConfig, RateLimitConfig};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::RwLock;

/// Outcome of a live config reload. Names only, never digests.
#[derive(Debug, Clone, Serialize, PartialEq)]
pub struct ReloadReport {
    /// Config sections applied without restart.
    pub applied: Vec<String>,
    pub tokens_before: usize,
    pub tokens_after: usize,
    /// Principal names present before, absent after (revoked).
    pub revoked: Vec<String>,
    /// Principal names whose token digest changed (rotated): the old
    /// credential stops working immediately, sessions continue.
    pub rotated: Vec<String>,
    /// Principal names newly added.
    pub added: Vec<String>,
    /// Live sessions closed because their principal was revoked.
    pub sessions_closed: usize,
    /// Sections that changed in the file but need a restart.
    pub requires_restart: Vec<String>,
}

struct LiveInner {
    api_tokens: Vec<ApiTokenConfig>,
    rate_limit: RateLimitConfig,
    trusted_proxies: Vec<IpNet>,
    require_forwarded_https: bool,
    mcp_http_enabled: bool,
    /// Full config as last applied, for restart-diff reporting.
    applied_config: BrowserConfig,
}

/// Server auth/hardening state that can change without a restart:
/// scoped tokens, rate limits, trusted proxies. Reloading re-reads
/// the config file the server was started with, validates it fully,
/// and only then swaps state atomically — a broken edit changes
/// nothing (fail closed on the old, working configuration).
pub struct LiveAuth {
    /// False only for the placeholder a fresh Browser carries
    /// before startup installs config-derived state.
    installed: bool,
    inner: RwLock<LiveInner>,
    config_path: Option<PathBuf>,
    pub principal_limiter: RateLimiter,
    pub ip_limiter: RateLimiter,
    pub auth_failure_limiter: RateLimiter,
    pub rate_limited_principal: AtomicU64,
    pub rate_limited_ip: AtomicU64,
    pub rate_limited_auth: AtomicU64,
    pub auth_failures: AtomicU64,
    pub reloads_ok: AtomicU64,
    pub reloads_failed: AtomicU64,
}

impl LiveAuth {
    pub fn new(cfg: &BrowserConfig, config_path: Option<PathBuf>) -> Self {
        Self {
            installed: true,
            inner: RwLock::new(LiveInner {
                api_tokens: cfg.api_tokens.clone(),
                rate_limit: cfg.rate_limit.clone(),
                trusted_proxies: parse_trusted(&cfg.trusted_proxies),
                require_forwarded_https: cfg.require_forwarded_https,
                mcp_http_enabled: cfg.mcp_http_enabled,
                applied_config: cfg.clone(),
            }),
            config_path,
            principal_limiter: RateLimiter::new(),
            ip_limiter: RateLimiter::new(),
            auth_failure_limiter: RateLimiter::new(),
            rate_limited_principal: AtomicU64::new(0),
            rate_limited_ip: AtomicU64::new(0),
            rate_limited_auth: AtomicU64::new(0),
            auth_failures: AtomicU64::new(0),
            reloads_ok: AtomicU64::new(0),
            reloads_failed: AtomicU64::new(0),
        }
    }

    /// Placeholder state for a Browser nobody configured yet.
    pub fn uninstalled() -> Self {
        let mut live = Self::new(&BrowserConfig::default(), None);
        live.installed = false;
        live
    }

    pub fn is_installed(&self) -> bool {
        self.installed
    }

    pub fn config_path(&self) -> Option<&PathBuf> {
        self.config_path.as_ref()
    }

    /// Current scoped tokens (snapshot; matching is the caller's job).
    pub fn api_tokens(&self) -> Vec<ApiTokenConfig> {
        self.inner
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .api_tokens
            .clone()
    }

    pub fn has_scoped_tokens(&self) -> bool {
        !self
            .inner
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .api_tokens
            .is_empty()
    }

    pub fn rate_limit(&self) -> RateLimitConfig {
        self.inner
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .rate_limit
            .clone()
    }

    pub fn trusted_proxies(&self) -> Vec<IpNet> {
        self.inner
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .trusted_proxies
            .clone()
    }

    pub fn require_forwarded_https(&self) -> bool {
        self.inner
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .require_forwarded_https
    }

    /// Whether remote MCP (`POST /mcp`) is served. Live-reloadable:
    /// turning it off takes effect on the next request.
    pub fn mcp_http_enabled(&self) -> bool {
        self.inner
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .mcp_http_enabled
    }

    /// Re-read and validate the startup config file, then swap the
    /// live sections. On any error nothing changes. The caller
    /// closes revoked principals' sessions and applies audit/quota
    /// settings from the returned config.
    pub fn reload(&self) -> Result<(ReloadReport, BrowserConfig), String> {
        let Some(path) = &self.config_path else {
            self.reloads_failed.fetch_add(1, Ordering::Relaxed);
            return Err(
                "config reload unavailable: server was started without JX_BROWSER_CONFIG"
                    .to_string(),
            );
        };
        let text = std::fs::read_to_string(path).map_err(|e| {
            self.reloads_failed.fetch_add(1, Ordering::Relaxed);
            format!("cannot read {}: {e}", path.display())
        })?;
        let cfg = BrowserConfig::from_json(&text).map_err(|e| {
            self.reloads_failed.fetch_add(1, Ordering::Relaxed);
            format!("{}: {e} (previous configuration kept)", path.display())
        })?;
        let mut inner = self.inner.write().unwrap_or_else(|e| e.into_inner());
        let before = &inner.api_tokens;
        let revoked: Vec<String> = before
            .iter()
            .filter(|t| !cfg.api_tokens.iter().any(|n| n.name == t.name))
            .map(|t| t.name.clone())
            .collect();
        let rotated: Vec<String> = cfg
            .api_tokens
            .iter()
            .filter(|n| {
                before.iter().any(|t| {
                    t.name == n.name && !t.token_sha256.eq_ignore_ascii_case(&n.token_sha256)
                })
            })
            .map(|t| t.name.clone())
            .collect();
        let added: Vec<String> = cfg
            .api_tokens
            .iter()
            .filter(|n| !before.iter().any(|t| t.name == n.name))
            .map(|t| t.name.clone())
            .collect();
        let report = ReloadReport {
            applied: vec![
                "api_tokens".into(),
                "rate_limit".into(),
                "trusted_proxies".into(),
                "require_forwarded_https".into(),
                "mcp_http_enabled".into(),
                "audit".into(),
                "max_actions_per_session".into(),
                "max_snapshot_bytes_per_session".into(),
                "watch".into(),
            ],
            tokens_before: before.len(),
            tokens_after: cfg.api_tokens.len(),
            revoked,
            rotated,
            added,
            sessions_closed: 0,
            requires_restart: restart_diff(&inner.applied_config, &cfg),
        };
        inner.api_tokens = cfg.api_tokens.clone();
        inner.rate_limit = cfg.rate_limit.clone();
        inner.trusted_proxies = parse_trusted(&cfg.trusted_proxies);
        inner.require_forwarded_https = cfg.require_forwarded_https;
        inner.mcp_http_enabled = cfg.mcp_http_enabled;
        inner.applied_config = cfg.clone();
        drop(inner);
        self.reloads_ok.fetch_add(1, Ordering::Relaxed);
        Ok((report, cfg))
    }
}

fn parse_trusted(list: &[String]) -> Vec<IpNet> {
    // Config validation already rejected malformed entries; filter
    // defensively rather than panicking on a hand-built config.
    list.iter().filter_map(|s| IpNet::parse(s)).collect()
}

/// Sections that cannot change live, when they differ.
fn restart_diff(old: &BrowserConfig, new: &BrowserConfig) -> Vec<String> {
    let mut out = Vec::new();
    if old.optimization != new.optimization {
        out.push("optimization".into());
    }
    if old.network != new.network {
        out.push("network".into());
    }
    if old.executable != new.executable {
        out.push("executable".into());
    }
    if old.no_sandbox != new.no_sandbox {
        out.push("no_sandbox".into());
    }
    if old.navigation_timeout_ms != new.navigation_timeout_ms
        || old.action_timeout_ms != new.action_timeout_ms
    {
        out.push("timeouts".into());
    }
    if old.data_dir != new.data_dir {
        out.push("data_dir".into());
    }
    if old.extra_args != new.extra_args {
        out.push("extra_args".into());
    }
    if old.cdp_endpoint_enabled != new.cdp_endpoint_enabled {
        out.push("cdp_endpoint_enabled".into());
    }
    if old.cdp_transport != new.cdp_transport {
        out.push("cdp_transport".into());
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bucket_bursts_then_refills() {
        let limiter = RateLimiter::new();
        let t0 = Instant::now();
        // 60/min = 1/s, burst 2.
        assert!(limiter.check_at("a", 60, 2, t0).is_ok());
        assert!(limiter.check_at("a", 60, 2, t0).is_ok());
        let retry = limiter.check_at("a", 60, 2, t0).unwrap_err();
        assert!((900..=1000).contains(&retry), "retry {retry}");
        // A different key has its own bucket.
        assert!(limiter.check_at("b", 60, 2, t0).is_ok());
        // After 1s one token is back; after 10s the bucket caps at burst.
        assert!(limiter
            .check_at("a", 60, 2, t0 + Duration::from_secs(1))
            .is_ok());
        assert!(limiter
            .check_at("a", 60, 2, t0 + Duration::from_secs(1))
            .is_err());
        assert!(limiter
            .check_at("a", 60, 2, t0 + Duration::from_secs(11))
            .is_ok());
        assert!(limiter
            .check_at("a", 60, 2, t0 + Duration::from_secs(11))
            .is_ok());
        assert!(limiter
            .check_at("a", 60, 2, t0 + Duration::from_secs(11))
            .is_err());
    }

    #[test]
    fn bucket_adopts_tightened_limits_live() {
        let limiter = RateLimiter::new();
        let t0 = Instant::now();
        assert!(limiter.check_at("a", 6000, 100, t0).is_ok());
        // Reload tightens burst to 1: balance caps immediately, so
        // exactly one more request fits, not the old 99.
        assert!(limiter.check_at("a", 60, 1, t0).is_ok());
        assert!(limiter.check_at("a", 60, 1, t0).is_err());
    }

    #[test]
    fn ip_net_and_client_ip_trust_rules() {
        let trusted = vec![IpNet::parse("127.0.0.0/8").unwrap()];
        let peer: IpAddr = "127.0.0.1".parse().unwrap();
        let client: IpAddr = "203.0.113.7".parse().unwrap();
        // Trusted peer: first untrusted hop wins.
        assert_eq!(
            client_ip(peer, Some("203.0.113.7, 127.0.0.2"), &trusted),
            client
        );
        // Untrusted peer: header ignored entirely.
        let direct: IpAddr = "198.51.100.9".parse().unwrap();
        assert_eq!(client_ip(direct, Some("203.0.113.7"), &trusted), direct);
        // No trusted proxies configured: header ignored.
        assert_eq!(client_ip(peer, Some("203.0.113.7"), &[]), peer);
        // Malformed chain from a trusted peer: fall back to peer.
        assert_eq!(client_ip(peer, Some("not-an-ip"), &trusted), peer);
        // IPv4-mapped peer matches the IPv4 range.
        let mapped: IpAddr = "::ffff:127.0.0.1".parse().unwrap();
        assert_eq!(client_ip(mapped, Some("203.0.113.7"), &trusted), client);
        assert!(IpNet::parse("10.0.0.0/33").is_none());
        assert!(IpNet::parse("bogus").is_none());
        assert!(IpNet::parse("::1")
            .unwrap()
            .contains("::1".parse().unwrap()));
    }

    #[test]
    fn audit_ring_bounds_and_redacts_shape() {
        let log = AuditLog::new(crate::config::AuditConfig {
            enabled: true,
            capacity: 3,
            file: None,
            file_max_bytes: 0,
        });
        for i in 0..5 {
            log.record(
                "rest",
                "agent-a",
                "POST",
                "/v1/sessions/{id}/click",
                200,
                "ok",
                Some("ses_1"),
                Some("127.0.0.1".parse().unwrap()),
                Duration::from_millis(i),
            );
        }
        let entries = log.entries(0, 100);
        assert_eq!(entries.len(), 3);
        assert_eq!(entries[0].seq, 3);
        assert_eq!(log.stats().1, 2, "two rotated out");
        assert_eq!(log.entries(4, 100).len(), 1);
        assert_eq!(
            route_template("/v1/sessions/ses_abc/routes/42"),
            "/v1/sessions/{id}/routes/{rule_id}"
        );
        assert_eq!(
            route_template("/v1/checkpoints/chk_x/restore"),
            "/v1/checkpoints/{id}/restore"
        );
    }

    #[test]
    fn audit_file_appends_and_rotates() {
        let dir = std::env::temp_dir().join(format!("jx-audit-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let file = dir.join("audit.jsonl");
        let log = AuditLog::new(crate::config::AuditConfig {
            enabled: true,
            capacity: 100,
            file: Some(file.clone()),
            file_max_bytes: 400,
        });
        for _ in 0..10 {
            log.record(
                "rest",
                "operator",
                "GET",
                "/v1/status",
                200,
                "ok",
                None,
                None,
                Duration::from_millis(1),
            );
        }
        let current = std::fs::read_to_string(&file).unwrap();
        assert!(current.len() <= 400 + 200, "rotated: {}", current.len());
        assert!(dir.join("audit.jsonl.1").is_file(), "rotation file exists");
        for line in current.lines() {
            let v: serde_json::Value = serde_json::from_str(line).unwrap();
            assert_eq!(v["principal"], "operator");
        }
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = std::fs::metadata(&file).unwrap().permissions().mode();
            assert_eq!(mode & 0o777, 0o600);
        }
        let _ = std::fs::remove_dir_all(&dir);
    }
}
