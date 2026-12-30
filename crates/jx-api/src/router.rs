//! REST routing over the [`Browser`] session API.
//!
//! Every route maps to one browser operation. The service is synchronous
//! with no async runtime, matching the rest of the engine; concurrency comes
//! from a thread per connection and the browser manager's per-session locks,
//! so requests against different sessions run in parallel.

use crate::auth::{constant_time_eq, match_scoped, Principal};
use crate::events::EventBus;
use crate::http::{Request, Response};
use jx_core::{
    BoundingBox, BrowserMode, ElementType, InteractiveQuery, JxError, JxResult, Locator,
    PdfOptions, Permission, ScreenshotFormat, ScreenshotOptions, SessionId,
};
use jx_permission::guard::Operation;
use jx_session::browser::Browser;
use jx_session::SessionHandle;
use serde_json::{json, Value};
use std::collections::HashSet;
use std::net::SocketAddr;
use std::sync::Mutex;
use std::time::Instant;

/// The built-in live viewer, served at `/`.
pub const VIEWER_HTML: &str = include_str!("viewer.html");

/// API contract version reported by `/v1/status` as `api_version`.
pub const API_VERSION: &str = "1.0";
/// Binary/crate version reported as `version`.
pub const VERSION: &str = env!("CARGO_PKG_VERSION");

/// The API application: one browser plus auth and events.
pub struct Api {
    pub(crate) browser: Browser,
    /// Live remote-MCP sessions (`/mcp`), keyed by Mcp-Session-Id.
    pub(crate) mcp_sessions: crate::mcp_http::McpSessions,
    /// Raw CDP proxy endpoints enabled (operator opt-in; see config).
    cdp_enabled: bool,
    /// Sessions created by `/json/version` that close when their CDP
    /// WebSocket disconnects (Browserless semantics).
    ephemeral_cdp: Mutex<HashSet<String>>,
    /// Required bearer token; `None` disables auth (loopback dev only).
    token: Option<String>,
    events: EventBus,
    started: Instant,
    /// Request counters by status class for /metrics.
    metrics: Metrics,
}

#[derive(Default)]
struct Metrics {
    requests: std::sync::atomic::AtomicU64,
    errors: std::sync::atomic::AtomicU64,
    sessions_created: std::sync::atomic::AtomicU64,
}

impl Api {
    pub fn new(browser: Browser, token: Option<String>, cdp_enabled: bool) -> Self {
        Self {
            browser,
            mcp_sessions: std::sync::Mutex::new(std::collections::HashMap::new()),
            cdp_enabled,
            ephemeral_cdp: Mutex::new(HashSet::new()),
            token,
            events: EventBus::new(),
            started: Instant::now(),
            metrics: Metrics::default(),
        }
    }

    /// The event bus, for WebSocket subscribers.
    pub fn events(&self) -> &EventBus {
        &self.events
    }

    /// Stop the browser and every session. Idempotent; called when the accept
    /// loop ends so Chromium is reaped even if connection threads still hold a
    /// reference to this `Api`.
    pub fn shutdown(&self) {
        self.browser.shutdown();
    }

    /// Handle one request. Never panics; errors become JSON responses.
    ///
    /// Hardening gate first (trusted-proxy client IP, per-IP and
    /// per-principal token buckets, failed-auth brake), then routing,
    /// then a content-free audit entry. `/health`, `/ready` and the
    /// static viewer are exempt from the gate (load balancers and
    /// the page shell); everything else is gated and audited.
    pub fn handle(&self, req: &Request) -> Response {
        let started = Instant::now();
        let mut gate = self.gate(req, GateAuth::Route);
        let resp = match gate.early.take() {
            Some(resp) => resp,
            None => {
                // A panic in one request must not kill the connection
                // thread or poison shared state for everyone else.
                match std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| self.route(req))) {
                    Ok(Ok(r)) => r,
                    Ok(Err(e)) => Response::from_jx(&e),
                    Err(_) => {
                        jx_core::log::error(
                            "jx-api",
                            &format!("panic handling {} {}", req.method, req.path),
                        );
                        Response::error(500, "internal", "internal error")
                    }
                }
            }
        };
        if req.path.starts_with("/v1/") || req.path == "/mcp" {
            use std::sync::atomic::Ordering::Relaxed;
            self.metrics.requests.fetch_add(1, Relaxed);
            if resp.status >= 400 {
                self.metrics.errors.fetch_add(1, Relaxed);
            }
            jx_core::log::info(
                "jx-api",
                &format!(
                    "{} {} {} {}ms",
                    req.method,
                    req.path,
                    resp.status,
                    started.elapsed().as_millis()
                ),
            );
        }
        // Usage accounting: returned-payload bytes by class + errors
        // for session routes. Action counting/quota gating happens
        // in Browser::get. Sizes only, never content.
        self.account_result(req, &resp);
        if gate.audit {
            self.audit(req, &gate, resp.status, started.elapsed());
        }
        if req.path.starts_with("/v1/") {
            self.events.publish(json!({
                "event": "request",
                "method": req.method,
                "path": req.path,
                "status": resp.status,
                "at_ms": self.started.elapsed().as_millis() as u64,
            }));
        }
        resp
    }

    /// Record one content-free audit entry for a gated request.
    fn audit(&self, req: &Request, gate: &Gate, status: u16, duration: std::time::Duration) {
        let outcome = if status == 429 {
            "rate_limited"
        } else if status == 401 || status == 403 {
            "denied"
        } else if status >= 400 {
            "error"
        } else {
            "ok"
        };
        let session_id = session_id_in_path(&req.path);
        self.browser.audit().record(
            gate.surface,
            &gate.principal,
            &req.method,
            &jx_core::hardening::route_template(&req.path),
            status,
            outcome,
            session_id.as_deref(),
            gate.client_ip,
            duration,
        );
    }

    /// Hardening gate for WebSocket upgrades (events/screencast/CDP),
    /// which bypass `handle`. Returns the gate outcome; the caller
    /// audits the upgrade result with `audit_ws`.
    pub(crate) fn gate_ws(&self, req: &Request, surface: &'static str) -> Gate {
        self.gate(req, GateAuth::Ws(surface))
    }

    pub(crate) fn audit_ws(&self, req: &Request, gate: &Gate, status: u16) {
        if gate.audit {
            self.audit(req, gate, status, std::time::Duration::ZERO);
        }
    }

    fn gate(&self, req: &Request, auth: GateAuth) -> Gate {
        let live = self.browser.live_auth();
        let path = req.path.trim_end_matches('/');
        let surface = match auth {
            GateAuth::Route if path == "/mcp" => "mcp-http",
            GateAuth::Route => "rest",
            GateAuth::Ws(s) => s,
        };
        // Exempt: liveness/readiness and the static viewer shell.
        if matches!(path, "/health" | "/ready" | "" | "/viewer") && matches!(auth, GateAuth::Route)
        {
            return Gate {
                principal: "anonymous".into(),
                principal_obj: None,
                client_ip: None,
                surface,
                audit: false,
                early: None,
            };
        }
        let peer = req.remote.map(|a| a.ip());
        let trusted = live.trusted_proxies();
        let client_ip =
            peer.map(|p| jx_core::hardening::client_ip(p, req.header("x-forwarded-for"), &trusted));
        let mut gate = Gate {
            principal: "anonymous".into(),
            principal_obj: None,
            client_ip,
            surface,
            audit: true,
            early: None,
        };
        let limits = live.rate_limit();
        use std::sync::atomic::Ordering::Relaxed;

        // TLS termination guard: only a trusted proxy's word counts.
        if live.require_forwarded_https() {
            if let Some(p) = peer {
                if let Some(proto) = jx_core::hardening::forwarded_proto(
                    p,
                    req.header("x-forwarded-proto"),
                    &trusted,
                ) {
                    if !proto.eq_ignore_ascii_case("https") {
                        gate.early = Some(Response::error(
                            403,
                            "permission_denied",
                            "HTTPS required: request arrived via a trusted proxy without X-Forwarded-Proto: https",
                        ));
                        return gate;
                    }
                }
            }
        }

        // Per-IP flood brake (before auth, so credential stuffing
        // also consumes it).
        if limits.per_ip_requests_per_minute > 0 {
            if let Some(ip) = client_ip {
                if let Err(retry) = live.ip_limiter.check(
                    &ip.to_string(),
                    limits.per_ip_requests_per_minute,
                    limits.per_ip_burst,
                ) {
                    live.rate_limited_ip.fetch_add(1, Relaxed);
                    gate.early = Some(rate_limited(retry, "per-IP"));
                    return gate;
                }
            }
        }

        // Authenticate once here to name the principal for its
        // bucket and the audit log. Routing re-checks (cheap) and
        // remains the authority on route-specific rules.
        if let Err(e) = self.check_host_origin(req) {
            gate.early = Some(Response::from_jx(&e));
            return gate;
        }
        let auth_result = match auth {
            GateAuth::Route => {
                if path == "/metrics" || path == "/mcp" || path.starts_with("/v1") {
                    self.authorize(req)
                } else if path.starts_with("/json") || path == "/cdp" {
                    self.authorize_cdp(req)
                } else {
                    // Unknown route: no auth to check; routing 404s.
                    return gate;
                }
            }
            GateAuth::Ws("cdp") => self.authorize_cdp(req),
            GateAuth::Ws(_) => self.authorize(req),
        };
        let principal = match auth_result {
            Ok(p) => p,
            Err(e) => {
                // Failed-auth brake: after the burst, failures answer
                // 429 instead of 403 so guessing slows to the refill.
                live.auth_failures.fetch_add(1, Relaxed);
                if limits.auth_failures_per_minute > 0 {
                    if let Some(ip) = client_ip {
                        if let Err(retry) = live.auth_failure_limiter.check(
                            &ip.to_string(),
                            limits.auth_failures_per_minute,
                            limits.auth_failure_burst,
                        ) {
                            live.rate_limited_auth.fetch_add(1, Relaxed);
                            gate.early = Some(rate_limited(retry, "failed-auth"));
                            return gate;
                        }
                    }
                }
                // MCP clients key their auth flow off 401 +
                // WWW-Authenticate; REST keeps its historical 403.
                gate.early = Some(if path == "/mcp" {
                    crate::mcp_http::unauthorized(&e)
                } else {
                    Response::from_jx(&e)
                });
                return gate;
            }
        };
        gate.principal_obj = Some(principal.clone());
        gate.principal = match &principal {
            Principal::Operator => "operator".to_string(),
            Principal::Scoped(t) => t.name.clone(),
        };

        // Per-principal bucket; a scoped token's own limits
        // intersect with the global ones (stricter wins).
        if limits.requests_per_minute > 0 {
            let (mut per_minute, mut burst) = (limits.requests_per_minute, limits.burst);
            if let Principal::Scoped(t) = &principal {
                if let Some(v) = t.rate_limit_per_minute {
                    per_minute = per_minute.min(v);
                }
                if let Some(v) = t.rate_limit_burst {
                    burst = burst.min(v);
                }
            }
            if let Err(retry) = live
                .principal_limiter
                .check(&gate.principal, per_minute, burst)
            {
                live.rate_limited_principal.fetch_add(1, Relaxed);
                gate.early = Some(rate_limited(retry, "per-principal"));
                return gate;
            }
        }
        gate
    }

    /// Per-owner usage aggregates for /metrics. Cardinality is
    /// bounded: one owner label per live session owner, and live
    /// sessions are capped by max_concurrent_sessions (<= 256).
    /// Values sum live sessions only, so they decrease when a
    /// session closes — hence gauges, not counters. Owners are
    /// validated to a safe charset at session creation; label
    /// values are still escaped.
    /// Rate-limit / auth / audit / reload counters for /metrics.
    /// Label values are fixed strings (bounded cardinality).
    fn hardening_metrics(&self) -> String {
        use std::sync::atomic::Ordering::Relaxed;
        let live = self.browser.live_auth();
        let (audit_entries, audit_dropped, audit_file_errors, _) = self.browser.audit().stats();
        format!(
            "# HELP jx_rate_limited_total Requests refused by a rate-limit bucket\n\
             # TYPE jx_rate_limited_total counter\n\
             jx_rate_limited_total{{scope=\"principal\"}} {}\n\
             jx_rate_limited_total{{scope=\"ip\"}} {}\n\
             jx_rate_limited_total{{scope=\"auth\"}} {}\n\
             # HELP jx_auth_failures_total Failed authentication attempts\n\
             # TYPE jx_auth_failures_total counter\n\
             jx_auth_failures_total {}\n\
             # HELP jx_config_reloads_total Live config reload attempts\n\
             # TYPE jx_config_reloads_total counter\n\
             jx_config_reloads_total{{result=\"ok\"}} {}\n\
             jx_config_reloads_total{{result=\"failed\"}} {}\n\
             # HELP jx_audit_entries Audit entries held in the ring\n\
             # TYPE jx_audit_entries gauge\n\
             jx_audit_entries {}\n\
             # HELP jx_audit_dropped_total Audit entries rotated out of the ring\n\
             # TYPE jx_audit_dropped_total counter\n\
             jx_audit_dropped_total {}\n\
             # HELP jx_audit_file_errors_total Audit file append failures\n\
             # TYPE jx_audit_file_errors_total counter\n\
             jx_audit_file_errors_total {}\n",
            live.rate_limited_principal.load(Relaxed),
            live.rate_limited_ip.load(Relaxed),
            live.rate_limited_auth.load(Relaxed),
            live.auth_failures.load(Relaxed),
            live.reloads_ok.load(Relaxed),
            live.reloads_failed.load(Relaxed),
            audit_entries,
            audit_dropped,
            audit_file_errors,
        )
    }

    fn owner_metrics(&self) -> String {
        fn esc(v: &str) -> String {
            v.replace('\\', "\\\\")
                .replace('"', "\\\"")
                .replace('\n', "\\n")
        }
        let mut out = String::new();
        type Series = (
            &'static str,
            &'static str,
            fn(&jx_core::SessionUsage) -> u64,
        );
        let series: &[Series] = &[
            (
                "jx_owner_actions",
                "Countable actions, live sessions",
                |u| u.actions_total,
            ),
            ("jx_owner_errors", "Failed operations, live sessions", |u| {
                u.errors_total
            }),
            (
                "jx_owner_snapshot_bytes",
                "Snapshot bytes returned, live sessions",
                |u| u.snapshot_bytes,
            ),
            (
                "jx_owner_compact_bytes",
                "Compact bytes returned, live sessions",
                |u| u.compact_bytes,
            ),
            (
                "jx_owner_screenshot_bytes",
                "Screenshot bytes returned, live sessions",
                |u| u.screenshot_bytes,
            ),
            (
                "jx_owner_pdf_bytes",
                "PDF bytes returned, live sessions",
                |u| u.pdf_bytes,
            ),
            (
                "jx_owner_network_requests",
                "Network requests observed, live sessions",
                |u| u.network_requests,
            ),
            (
                "jx_owner_network_bytes_in",
                "Network wire bytes in, live sessions",
                |u| u.network_bytes_in,
            ),
            (
                "jx_owner_network_bytes_out",
                "Network request-body bytes out, live sessions",
                |u| u.network_bytes_out,
            ),
            (
                "jx_owner_duration_ms",
                "Summed session age ms, live sessions",
                |u| u.duration_ms,
            ),
            (
                "jx_owner_tabs_peak",
                "Summed per-session peak tabs, live sessions",
                |u| u.tabs_peak,
            ),
        ];
        let owners = self.browser.usage_by_owner();
        out.push_str(
            "# HELP jx_owner_sessions Live sessions per owner\n# TYPE jx_owner_sessions gauge\n",
        );
        for (owner, sessions, _) in &owners {
            out.push_str(&format!(
                "jx_owner_sessions{{owner=\"{}\"}} {sessions}\n",
                esc(owner)
            ));
        }
        for (name, help, get) in series {
            out.push_str(&format!("# HELP {name} {help}\n# TYPE {name} gauge\n"));
            for (owner, _, usage) in &owners {
                out.push_str(&format!(
                    "{name}{{owner=\"{}\"}} {}\n",
                    esc(owner),
                    get(usage)
                ));
            }
        }
        out
    }

    fn account_result(&self, req: &Request, resp: &Response) {
        let segs: Vec<&str> = req
            .path
            .trim_matches('/')
            .split('/')
            .filter(|s| !s.is_empty())
            .collect();
        let ["v1", "sessions", id, action] = segs.as_slice() else {
            return;
        };
        let Some(sid) = SessionId::parse(*id) else {
            return;
        };
        if resp.status >= 400 {
            // Quota refusals already counted at the gate; usage and
            // status reads are exempt from error counting.
            let body = String::from_utf8_lossy(&resp.body);
            if *action != "usage" && !body.contains("quota reached") {
                self.browser.record_result(&sid, None, 0, true);
            }
            return;
        }
        // Payloads that carry an explicit rendered/binary byte count
        // use it; other snapshot-class routes measure the body.
        let explicit_bytes = serde_json::from_slice::<Value>(&resp.body)
            .ok()
            .and_then(|v| v.get("bytes").and_then(Value::as_u64));
        let (kind, bytes) = match *action {
            "compact" => (
                Some("compact"),
                explicit_bytes.unwrap_or(resp.body.len() as u64),
            ),
            "screenshot" => (Some("screenshot"), explicit_bytes.unwrap_or(0)),
            "capture-frames" => {
                // Bundle carries total_base64_bytes; convert to
                // decoded size (padding error < 1 byte/frame).
                let b64 = serde_json::from_slice::<Value>(&resp.body)
                    .ok()
                    .and_then(|v| v.get("total_base64_bytes").and_then(Value::as_u64))
                    .unwrap_or(0);
                (Some("screenshot"), b64 / 4 * 3)
            }
            "pdf" => (Some("pdf"), explicit_bytes.unwrap_or(0)),
            "visual-diff" => {
                let b64 = serde_json::from_slice::<Value>(&resp.body)
                    .ok()
                    .and_then(|v| {
                        v.get("diff_image_base64")
                            .and_then(Value::as_str)
                            .map(|s| s.len() as u64)
                    })
                    .unwrap_or(0);
                (Some("screenshot"), b64 / 4 * 3)
            }
            "dom" => (
                Some("snapshot"),
                explicit_bytes.unwrap_or(resp.body.len() as u64),
            ),
            "text" | "a11y" | "a11y-audit" | "aria-snapshot" | "elements" | "links" | "forms"
            | "frames" | "extract" | "form-schema" => (Some("snapshot"), resp.body.len() as u64),
            _ => (None, 0),
        };
        if kind.is_some() {
            self.browser.record_result(&sid, kind, bytes, false);
        }
    }

    fn route(&self, req: &Request) -> JxResult<Response> {
        let segs: Vec<&str> = req
            .path
            .trim_matches('/')
            .split('/')
            .filter(|s| !s.is_empty())
            .collect();

        // Health/readiness are open; everything under /v1 requires the token.
        if segs.as_slice() == ["health"] {
            return match req.method.as_str() {
                // Liveness only: the process is up and routing.
                "GET" => Ok(Response::json(
                    200,
                    &json!({"status": "ok", "version": VERSION, "api_version": API_VERSION}),
                )),
                _ => Ok(method_not_allowed("GET")),
            };
        }
        if segs.as_slice() == ["ready"] {
            return match req.method.as_str() {
                // Readiness: the configured Chromium binary exists and is
                // executable, so session spawns can succeed.
                "GET" => {
                    let exe = &self.browser.handle.binary.path;
                    let ready = exe.is_file();
                    Ok(Response::json(
                        if ready { 200 } else { 503 },
                        &json!({
                            "status": if ready { "ready" } else { "not_ready" },
                            "version": VERSION,
                            "chromium": exe.display().to_string(),
                            "sessions": self.browser.session_count(),
                            "warm_sessions": self.browser.warm_count(),
                        }),
                    ))
                }
                _ => Ok(method_not_allowed("GET")),
            };
        }

        // The viewer is a static page; it asks for the token itself.
        if let Some(resp) = static_response(req) {
            return Ok(resp);
        }

        // Browserless-compatible discovery. `/json/version` launches an
        // ephemeral session and returns the CDP WebSocket URL for it
        // (Playwright `connectOverCDP`, Puppeteer `browserURL`).
        if segs.as_slice() == ["json", "version"] {
            if req.method != "GET" {
                return Ok(method_not_allowed("GET"));
            }
            self.authorize_cdp(req)?;
            return self.cdp_version(req);
        }
        if segs.as_slice() == ["json", "list"] {
            self.authorize_cdp(req)?;
            return Ok(Response::error(
                501,
                "unsupported",
                "target listing is per-session; connect to /cdp or /json/version and use Target.getTargets",
            ));
        }

        if segs.as_slice() == ["metrics"] {
            if req.method != "GET" {
                return Ok(method_not_allowed("GET"));
            }
            self.check_host_origin(req)?;
            self.authorize(req)?;
            use std::sync::atomic::Ordering::Relaxed;
            let body = format!(
                "# HELP jx_requests_total API requests served\n\
                 # TYPE jx_requests_total counter\n\
                 jx_requests_total {}\n\
                 # HELP jx_request_errors_total API requests with status >= 400\n\
                 # TYPE jx_request_errors_total counter\n\
                 jx_request_errors_total {}\n\
                 # HELP jx_sessions_created_total Sessions created via the API\n\
                 # TYPE jx_sessions_created_total counter\n\
                 jx_sessions_created_total {}\n\
                 # HELP jx_sessions Live sessions\n\
                 # TYPE jx_sessions gauge\n\
                 jx_sessions {}\n\
                 # HELP jx_warm_sessions Pre-spawned warm sessions\n\
                 # TYPE jx_warm_sessions gauge\n\
                 jx_warm_sessions {}\n\
                 # HELP jx_uptime_seconds Seconds since the API started\n\
                 # TYPE jx_uptime_seconds gauge\n\
                 jx_uptime_seconds {}\n\
                 {}",
                self.metrics.requests.load(Relaxed),
                self.metrics.errors.load(Relaxed),
                self.metrics.sessions_created.load(Relaxed),
                self.browser.session_count(),
                self.browser.warm_count(),
                self.started.elapsed().as_secs(),
                self.hardening_metrics() + &self.owner_metrics(),
            );
            return Ok(Response::new(
                200,
                "text/plain; version=0.0.4; charset=utf-8",
                body.into_bytes(),
            ));
        }

        // Remote MCP (Streamable HTTP), same auth/gate as REST.
        if segs.as_slice() == ["mcp"] {
            return self.mcp_http(req);
        }

        if segs.first() != Some(&"v1") {
            return Ok(Response::error(404, "not_found", "no such route"));
        }
        self.check_host_origin(req)?;
        let principal = self.authorize(req)?;

        // A scoped token's identity is its name; x-agent cannot
        // impersonate another principal. The operator token keeps the
        // coordination-identity behavior.
        let agent = match &principal {
            Principal::Scoped(t) => t.name.clone(),
            Principal::Operator => req.header("x-agent").unwrap_or("api-client").to_string(),
        };
        let body = req.json()?;

        match segs.as_slice() {
            ["v1", "status"] => match req.method.as_str() {
                "GET" => Ok(Response::json(
                    200,
                    &json!({
                        "version": VERSION,
                        "api_version": API_VERSION,
                        "uptime_ms": self.started.elapsed().as_millis() as u64,
                        "sessions": self.browser.list(),
                        "warm_sessions": self.browser.warm_count(),
                        "event_subscribers": self.events.subscriber_count(),
                    }),
                )),
                _ => Ok(method_not_allowed("GET")),
            },

            ["v1", "admin", "audit"] => match req.method.as_str() {
                "GET" => {
                    require_admin(&principal)?;
                    let limit = req
                        .query("limit")
                        .and_then(|v| v.parse::<usize>().ok())
                        .unwrap_or(100)
                        .clamp(1, 1000);
                    let since = req
                        .query("since_seq")
                        .and_then(|v| v.parse::<u64>().ok())
                        .unwrap_or(0);
                    let entries = self.browser.audit().entries(since, limit);
                    let (held, dropped, file_errors, next_seq) = self.browser.audit().stats();
                    Ok(Response::json(
                        200,
                        &json!({
                            "entries": entries,
                            "held": held,
                            "dropped": dropped,
                            "file_errors": file_errors,
                            "next_seq": next_seq,
                        }),
                    ))
                }
                _ => Ok(method_not_allowed("GET")),
            },

            ["v1", "admin", "reload-config"] => match req.method.as_str() {
                "POST" => {
                    require_admin(&principal)?;
                    let report = self.browser.reload_config()?;
                    Ok(Response::json(200, &json!(report)))
                }
                _ => Ok(method_not_allowed("POST")),
            },

            ["v1", "sessions"] => match req.method.as_str() {
                "GET" => Ok(Response::json(200, &json!(self.browser.list()))),
                "POST" => {
                    let owner = body
                        .get("owner")
                        .and_then(Value::as_str)
                        .unwrap_or(&agent)
                        .to_string();
                    validate_owner(&owner)?;
                    let mode = match body.get("mode").and_then(Value::as_str) {
                        Some(m) => BrowserMode::parse(m).ok_or_else(|| {
                            JxError::invalid_argument(format!("unknown mode {m}"))
                        })?,
                        None => self.browser.handle.default_mode,
                    };
                    let permission = match body.get("permission").and_then(Value::as_str) {
                        Some(p) => Permission::parse(p).ok_or_else(|| {
                            JxError::invalid_argument(format!("unknown permission {p}"))
                        })?,
                        None => Permission::Interact,
                    };
                    // Validate emulation before spawning so a bad
                    // override does not leak a session.
                    let emulation = match body.get("emulation") {
                        Some(v) => Some(jx_session::emulation::EmulationOptions::from_json(v)?),
                        None => None,
                    };
                    let profile = body.get("profile").and_then(Value::as_str);
                    // Playwright storageState: validated before
                    // spawning, mutually exclusive with a profile.
                    let storage_state = body.get("storage_state");
                    if profile.is_some() && storage_state.is_some() {
                        return Err(JxError::invalid_argument(
                            "profile and storage_state are mutually exclusive",
                        ));
                    }
                    if let Some(state) = storage_state {
                        jx_session::compat::validate_storage_state(state)?;
                    }
                    let context_mode = match body.get("isolation").and_then(Value::as_str) {
                        None | Some("process") => false,
                        Some("context") => true,
                        Some(other) => {
                            return Err(JxError::invalid_argument(format!(
                                "unknown isolation {other}: use process or context"
                            )))
                        }
                    };
                    let handle =
                        match &principal {
                            Principal::Operator if context_mode => self
                                .browser
                                .new_session_context(&owner, mode, permission, profile, &[], 0)?,
                            Principal::Operator => self
                                .browser
                                .new_session_profile(&owner, mode, permission, profile)?,
                            Principal::Scoped(t) => {
                                if owner != t.name {
                                    return Err(JxError::permission_denied(
                                        "scoped token may only create sessions for itself",
                                    ));
                                }
                                if permission > principal.ceiling() {
                                    return Err(JxError::permission_denied(format!(
                                        "permission {permission:?} exceeds token ceiling {:?}",
                                        principal.ceiling()
                                    )));
                                }
                                if let Some(max) = t.max_sessions {
                                    if self.browser.session_count_for(&t.name) >= max {
                                        return Err(JxError::new(
                                            jx_core::ErrorKind::ResourceExhausted,
                                            format!(
                                                "token {} session quota ({max}) reached",
                                                t.name
                                            ),
                                        ));
                                    }
                                }
                                if context_mode {
                                    self.browser.new_session_context_quota(
                                        &owner,
                                        mode,
                                        permission,
                                        profile,
                                        &t.allowed_domains,
                                        t.session_ttl_seconds.unwrap_or(0),
                                        t.usage_quota(),
                                    )?
                                } else {
                                    self.browser.new_session_scoped_quota(
                                        &owner,
                                        mode,
                                        permission,
                                        profile,
                                        &t.allowed_domains,
                                        t.session_ttl_seconds.unwrap_or(0),
                                        t.usage_quota(),
                                    )?
                                }
                            }
                        };
                    if let Some(state) = storage_state {
                        if let Err(e) = self.browser.import_storage_state_into(&handle, state) {
                            let id = handle.lock().unwrap_or_else(|e| e.into_inner()).id.clone();
                            let _ = self
                                .browser
                                .close_session(&id, std::time::Duration::from_secs(5));
                            return Err(e);
                        }
                    }
                    if let Some(emulation) = &emulation {
                        let applied = {
                            let mut session = handle.lock().unwrap_or_else(|e| e.into_inner());
                            session.set_emulation(emulation)
                        };
                        if let Err(e) = applied {
                            let id = handle.lock().unwrap_or_else(|e| e.into_inner()).id.clone();
                            let _ = self
                                .browser
                                .close_session(&id, std::time::Duration::from_secs(5));
                            return Err(e);
                        }
                    }
                    self.metrics
                        .sessions_created
                        .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                    let info = handle.lock().unwrap_or_else(|e| e.into_inner()).info();
                    self.events
                        .publish(json!({"event": "session.created", "session_id": info.id}));
                    Ok(Response::json(201, &json!(info)))
                }
                _ => Ok(method_not_allowed("GET, POST")),
            },

            ["v1", "sessions", id] => {
                let id = *id;
                match req.method.as_str() {
                    "GET" => {
                        let handle = self.session(id, Operation::GetStatus, &agent)?;
                        let mut s = handle.lock().unwrap_or_else(|e| e.into_inner());
                        Ok(Response::json(200, &json!(s.info())))
                    }
                    "DELETE" => {
                        let sid = parse_session_id(id)?;
                        // When the caller identifies as an agent, it may
                        // only close its own sessions. (The bearer credential is
                        // the tenant boundary; x-agent is coordination
                        // identity within it — see docs/security.)
                        if let Some(caller) = req.header("x-agent") {
                            if let Some(owner) = self.browser.owner_of(&sid) {
                                if caller != owner {
                                    return Err(JxError::permission_denied(format!(
                                        "session {id} belongs to {owner}, not {caller}"
                                    )));
                                }
                            }
                        }
                        self.browser
                            .close_session(&sid, std::time::Duration::from_secs(5))?;
                        self.events
                            .publish(json!({"event": "session.closed", "session_id": id}));
                        Ok(Response::json(200, &json!({"closed": id})))
                    }
                    _ => Ok(method_not_allowed("GET, DELETE")),
                }
            }

            ["v1", "sessions", id, "usage"] => {
                if req.method != "GET" {
                    return Ok(method_not_allowed("GET"));
                }
                let handle = self.session(id, Operation::GetStatus, &agent)?;
                let mut s = handle.lock().unwrap_or_else(|e| e.into_inner());
                Ok(Response::json(200, &json!(s.usage_counters())))
            }

            ["v1", "sessions", id, "navigate"] => {
                let url = required_str(&body, "url")?;
                let handle = self.session(id, Operation::Navigate, &agent)?;
                let mut s = handle.lock().unwrap_or_else(|e| e.into_inner());
                s.active()?.goto(&url)?;
                Ok(Response::json(200, &json!({"url": url})))
            }

            ["v1", "sessions", id, "back"] => {
                let handle = self.session(id, Operation::Navigate, &agent)?;
                let mut s = handle.lock().unwrap_or_else(|e| e.into_inner());
                s.active()?.back()?;
                Ok(Response::json(200, &json!({"ok": true})))
            }

            ["v1", "sessions", id, "forward"] => {
                let handle = self.session(id, Operation::Navigate, &agent)?;
                let mut s = handle.lock().unwrap_or_else(|e| e.into_inner());
                s.active()?.forward()?;
                Ok(Response::json(200, &json!({"ok": true})))
            }

            ["v1", "sessions", id, "reload"] => {
                let handle = self.session(id, Operation::Navigate, &agent)?;
                let mut s = handle.lock().unwrap_or_else(|e| e.into_inner());
                s.active()?.reload()?;
                Ok(Response::json(200, &json!({"ok": true})))
            }

            ["v1", "sessions", id, "url"] => {
                let handle = self.session(id, Operation::GetStatus, &agent)?;
                let mut s = handle.lock().unwrap_or_else(|e| e.into_inner());
                let url = s.active()?.url()?;
                Ok(Response::json(200, &json!({"url": url})))
            }

            ["v1", "sessions", id, "title"] => {
                let handle = self.session(id, Operation::GetStatus, &agent)?;
                let mut s = handle.lock().unwrap_or_else(|e| e.into_inner());
                let title = s.active()?.title()?;
                Ok(Response::json(200, &json!({"title": title})))
            }

            ["v1", "sessions", id, "frames"] => {
                if req.method != "GET" {
                    return Ok(method_not_allowed("GET"));
                }
                let handle = self.session(id, Operation::GetDom, &agent)?;
                let mut s = handle.lock().unwrap_or_else(|e| e.into_inner());
                Ok(Response::json(200, &s.active()?.frames()?))
            }

            ["v1", "sessions", id, "text"] => {
                let frame_id = req.query("frame_id");
                let selector = req.query("selector");
                let handle = self.session(id, Operation::GetText, &agent)?;
                let mut s = handle.lock().unwrap_or_else(|e| e.into_inner());
                let text = match &frame_id {
                    Some(fid) => s.active()?.text_frame(fid, selector.as_deref())?,
                    None => s.active()?.text()?,
                };
                Ok(Response::json(200, &json!({"text": text})))
            }

            ["v1", "sessions", id, "dom"] => {
                let selector = req.query("selector");
                let handle = self.session(id, Operation::GetDom, &agent)?;
                let mut s = handle.lock().unwrap_or_else(|e| e.into_inner());
                let html = s.active()?.get_dom(selector.as_deref())?;
                Ok(Response::json(
                    200,
                    &json!({"html": html, "bytes": html.len()}),
                ))
            }

            ["v1", "sessions", id, "compact"] => {
                let opts = jx_compress::CompressOptions {
                    max_elements: req
                        .query("max_elements")
                        .and_then(|v| v.parse().ok())
                        .unwrap_or(200),
                    include_hidden: req.query("include_hidden").as_deref() == Some("true"),
                    include_hrefs: req.query("include_hrefs").as_deref() != Some("false"),
                };
                let markdown = req.query("format").as_deref() == Some("markdown");
                let since: Option<u64> = req.query("since").and_then(|v| v.parse().ok());
                let handle = self.session(id, Operation::GetCompactPage, &agent)?;
                let mut s = handle.lock().unwrap_or_else(|e| e.into_inner());
                if since.is_some() && req.query("frame_id").is_some() {
                    return Err(JxError::invalid_argument(
                        "since diffs are main-frame only; omit frame_id or since",
                    ));
                }
                if let Some(since) = since {
                    // Delta view: only added/changed/removed since that
                    // snapshot_id (see CompactPage.snapshot_id).
                    let diff = s.active()?.get_compact_diff(&opts, since)?;
                    let rendered = if markdown {
                        jx_compress::diff_to_markdown(&diff)
                    } else {
                        serde_json::to_string(&diff).unwrap_or_default()
                    };
                    return Ok(Response::json(
                        200,
                        &json!({
                            "format": if markdown { "markdown" } else { "json" },
                            "diff": true,
                            "since": diff.since,
                            "snapshot_id": diff.snapshot_id,
                            "added": diff.added.len(),
                            "changed": diff.changed.len(),
                            "removed": diff.removed.len(),
                            "unchanged": diff.unchanged,
                            "bytes": rendered.len(),
                            "page": rendered,
                        }),
                    ));
                }
                let page = match req.query("frame_id") {
                    Some(fid) => {
                        if since.is_some() {
                            return Err(JxError::invalid_argument(
                                "since diffs are main-frame only; omit frame_id or since",
                            ));
                        }
                        s.active()?.get_compact_page_frame(&fid, &opts)?
                    }
                    None => s.active()?.get_compact_page(&opts)?,
                };
                let rendered = if markdown {
                    jx_compress::to_markdown(&page)
                } else {
                    jx_compress::to_json(&page)
                };
                Ok(Response::json(
                    200,
                    &json!({
                        "format": if markdown { "markdown" } else { "json" },
                        "snapshot_id": page.snapshot_id,
                        "elements": page.elements.len(),
                        "omitted": page.omitted,
                        "bytes": rendered.len(),
                        "page": rendered,
                    }),
                ))
            }

            ["v1", "sessions", id, "a11y"] => {
                let handle = self.session(id, Operation::GetAccessibilityTree, &agent)?;
                let mut s = handle.lock().unwrap_or_else(|e| e.into_inner());
                let tree = s.active()?.get_accessibility_tree()?;
                Ok(Response::json(200, &tree))
            }

            ["v1", "sessions", id, "aria-snapshot"] => {
                let max_nodes = req.query("max_nodes").and_then(|v| v.parse().ok());
                let handle = self.session(id, Operation::GetAccessibilityTree, &agent)?;
                let mut s = handle.lock().unwrap_or_else(|e| e.into_inner());
                let snap = s.active()?.aria_snapshot(max_nodes)?;
                Ok(Response::json(200, &snap))
            }

            ["v1", "sessions", id, "elements"] => {
                let query = InteractiveQuery {
                    element_type: req.query("element_type").map(|t| ElementType::parse(&t)),
                    text: req.query("text"),
                    visible_only: req.query("visible_only").as_deref() == Some("true"),
                    limit: req.query("limit").and_then(|v| v.parse().ok()),
                };
                let handle = self.session(id, Operation::GetInteractiveElements, &agent)?;
                let mut s = handle.lock().unwrap_or_else(|e| e.into_inner());
                let elements = match req.query("frame_id") {
                    Some(fid) => s.active()?.get_interactive_elements_frame(&fid, &query)?,
                    None => s.active()?.get_interactive_elements(&query)?,
                };
                Ok(Response::json(200, &json!(elements)))
            }

            ["v1", "sessions", id, "links"] => {
                let handle = self.session(id, Operation::GetDom, &agent)?;
                let mut s = handle.lock().unwrap_or_else(|e| e.into_inner());
                let links = s.active()?.get_links()?;
                Ok(Response::json(200, &json!(links)))
            }

            ["v1", "sessions", id, "forms"] => {
                let handle = self.session(id, Operation::GetDom, &agent)?;
                let mut s = handle.lock().unwrap_or_else(|e| e.into_inner());
                let forms = s.active()?.get_forms()?;
                Ok(Response::json(200, &json!(forms)))
            }

            ["v1", "sessions", id, "extract"] => {
                if req.method != "POST" {
                    return Ok(method_not_allowed("POST"));
                }
                let fields = body
                    .get("fields")
                    .cloned()
                    .ok_or_else(|| JxError::invalid_argument("missing fields array"))?;
                let handle = self.session(id, Operation::Extract, &agent)?;
                let mut s = handle.lock().unwrap_or_else(|e| e.into_inner());
                let result = match body.get("frame_id").and_then(Value::as_str) {
                    Some(fid) => s.active()?.extract_frame(fid, &fields)?,
                    None => s.active()?.extract(&fields)?,
                };
                Ok(Response::json(200, &result))
            }

            ["v1", "sessions", id, "form-schema"] => {
                if req.method != "GET" {
                    return Ok(method_not_allowed("GET"));
                }
                let handle = self.session(id, Operation::GetFormSchema, &agent)?;
                let mut s = handle.lock().unwrap_or_else(|e| e.into_inner());
                let result = match req.query("frame_id") {
                    Some(fid) => s.active()?.form_schema_frame(&fid)?,
                    None => s.active()?.form_schema()?,
                };
                Ok(Response::json(200, &result))
            }

            // Multi-field form fill: prevalidated, per-field errors,
            // values never echoed. File fields need DOWNLOAD on top
            // (refused in prevalidation without it).
            ["v1", "sessions", id, "fill-form"] => {
                if req.method != "POST" {
                    return Ok(method_not_allowed("POST"));
                }
                let values = body
                    .get("values")
                    .cloned()
                    .ok_or_else(|| JxError::invalid_argument("missing values object"))?;
                jx_session::form::validate_values(&values)?;
                let allow_upload = self.session(id, Operation::UploadFile, &agent).is_ok();
                let opts = jx_session::form::FillFormOptions {
                    dry_run: body
                        .get("dry_run")
                        .and_then(Value::as_bool)
                        .unwrap_or(false),
                    submit: body.get("submit").and_then(Value::as_bool).unwrap_or(false),
                    form_index: body
                        .get("form_index")
                        .and_then(Value::as_u64)
                        .map(|i| i as usize),
                    allow_upload,
                };
                let handle = self.session(id, Operation::FillForm, &agent)?;
                let mut s = handle.lock().unwrap_or_else(|e| e.into_inner());
                let result = match body.get("frame_id").and_then(Value::as_str) {
                    Some(fid) => s.active()?.fill_form_frame(fid, &values, &opts)?,
                    None => s.active()?.fill_form(&values, &opts)?,
                };
                Ok(Response::json(200, &result))
            }

            ["v1", "sessions", id, "tabs"] => match req.method.as_str() {
                "GET" => {
                    let handle = self.session(id, Operation::GetStatus, &agent)?;
                    let mut s = handle.lock().unwrap_or_else(|e| e.into_inner());
                    Ok(Response::json(200, &json!(s.info().tabs)))
                }
                _ => Ok(method_not_allowed("GET")),
            },

            ["v1", "sessions", id, "tabs", "focus"] => {
                if req.method != "POST" {
                    return Ok(method_not_allowed("POST"));
                }
                let tab_id = required_str(&body, "tab_id")?;
                let handle = self.session(id, Operation::Navigate, &agent)?;
                let mut s = handle.lock().unwrap_or_else(|e| e.into_inner());
                s.sync_tabs();
                s.focus_page(&tab_id)?;
                Ok(Response::json(200, &json!({ "active_tab_id": tab_id })))
            }

            // Popups are Fetch-SSRF-intercepted before their first
            // navigation by the session watcher; listing adopts them.
            ["v1", "sessions", id, "popups"] => match req.method.as_str() {
                "GET" => {
                    let handle = self.session(id, Operation::GetPopups, &agent)?;
                    let mut s = handle.lock().unwrap_or_else(|e| e.into_inner());
                    Ok(Response::json(200, &s.popups()))
                }
                _ => Ok(method_not_allowed("GET")),
            },

            ["v1", "sessions", id, "popups", "wait"] => {
                if req.method != "POST" {
                    return Ok(method_not_allowed("POST"));
                }
                let since_seq = body.get("since_seq").and_then(Value::as_u64);
                let pattern = body
                    .get("url_pattern")
                    .and_then(Value::as_str)
                    .map(str::to_string);
                let timeout_ms = body.get("timeout_ms").and_then(Value::as_u64);
                let handle = self.session(id, Operation::Wait, &agent)?;
                let mut s = handle.lock().unwrap_or_else(|e| e.into_inner());
                let timeout = jx_session::page::wait_timeout(timeout_ms, s.navigation_timeout)?;
                let popup = s.wait_for_popup(timeout, since_seq, pattern.as_deref())?;
                Ok(Response::json(200, &popup))
            }

            ["v1", "sessions", id, "popup-policy"] => {
                if req.method != "POST" {
                    return Ok(method_not_allowed("POST"));
                }
                let policy_str = required_str(&body, "policy")?;
                let policy = jx_session::PopupPolicy::parse(&policy_str).ok_or_else(|| {
                    JxError::invalid_argument(format!("unknown popup policy {policy_str}"))
                })?;
                let handle = self.session(id, Operation::SetPopupPolicy, &agent)?;
                let mut s = handle.lock().unwrap_or_else(|e| e.into_inner());
                Ok(Response::json(200, &s.set_popup_policy(policy)))
            }

            // Granting camera/mic/clipboard/geolocation hands the
            // page capabilities no prompt approved: ADMIN.
            ["v1", "sessions", id, "permissions"] => match req.method.as_str() {
                "GET" => {
                    let handle = self.session(id, Operation::GetPermissions, &agent)?;
                    let s = handle.lock().unwrap_or_else(|e| e.into_inner());
                    Ok(Response::json(200, &s.list_permissions()))
                }
                "POST" => {
                    let permission = required_str(&body, "permission")?;
                    let setting = required_str(&body, "setting")?;
                    let origin = body.get("origin").and_then(Value::as_str);
                    let handle = self.session(id, Operation::ManageBrowserPermissions, &agent)?;
                    let mut s = handle.lock().unwrap_or_else(|e| e.into_inner());
                    let out = s.set_permission(&permission, &setting, origin)?;
                    Ok(Response::json(200, &out))
                }
                "DELETE" => {
                    let handle = self.session(id, Operation::ManageBrowserPermissions, &agent)?;
                    let mut s = handle.lock().unwrap_or_else(|e| e.into_inner());
                    Ok(Response::json(200, &s.reset_permissions()?))
                }
                _ => Ok(method_not_allowed("GET, POST, DELETE")),
            },

            ["v1", "sessions", id, "tab-events"] => match req.method.as_str() {
                "GET" => {
                    let handle = self.session(id, Operation::GetTabEvents, &agent)?;
                    let mut s = handle.lock().unwrap_or_else(|e| e.into_inner());
                    Ok(Response::json(200, &s.tab_events()))
                }
                _ => Ok(method_not_allowed("GET")),
            },

            // Human-in-the-loop takeover. Agent side: request + wait +
            // state (owner rules). Human side: input + complete
            // (operator/ADMIN-scoped only, see human_session).
            ["v1", "sessions", id, "takeover"] => match req.method.as_str() {
                "GET" => {
                    let handle = if Self::is_human_principal(&principal) {
                        self.human_session(id, &principal, &agent)?.0
                    } else {
                        self.session(id, Operation::GetTakeover, &agent)?
                    };
                    let mut s = handle.lock().unwrap_or_else(|e| e.into_inner());
                    Ok(Response::json(200, &s.takeover_state()))
                }
                "POST" => {
                    let reason = required_str(&body, "reason")?;
                    let message = body
                        .get("message")
                        .and_then(Value::as_str)
                        .unwrap_or("")
                        .to_string();
                    let timeout = jx_session::takeover::validate_timeout(
                        body.get("timeout_ms").and_then(Value::as_u64),
                    )?;
                    let handle = self.session(id, Operation::RequestHuman, &agent)?;
                    let mut s = handle.lock().unwrap_or_else(|e| e.into_inner());
                    let out = s.request_human(&reason, &message, timeout, &agent)?;
                    self.events.publish(json!({
                        "event": "takeover.requested", "session_id": id, "reason": reason,
                    }));
                    Ok(Response::json(201, &out))
                }
                _ => Ok(method_not_allowed("GET, POST")),
            },

            ["v1", "sessions", id, "takeover", "wait"] => {
                if req.method != "POST" {
                    return Ok(method_not_allowed("POST"));
                }
                let wait = match body.get("timeout_ms").and_then(Value::as_u64) {
                    Some(ms) => Some(jx_session::takeover::validate_timeout(Some(ms))?),
                    None => None,
                };
                let handle = self.session(id, Operation::GetTakeover, &agent)?;
                // Wait on the shared state, NOT holding the session
                // lock: human input/completion need it meanwhile.
                let takeover = {
                    let s = handle.lock().unwrap_or_else(|e| e.into_inner());
                    s.takeover_handle()
                };
                let (info, expired) = takeover.wait(wait)?;
                {
                    let mut s = handle.lock().unwrap_or_else(|e| e.into_inner());
                    s.note_takeover_wait(&info, expired);
                }
                Ok(Response::json(200, &json!({ "takeover": info })))
            }

            ["v1", "sessions", id, "takeover", "complete"] => {
                if req.method != "POST" {
                    return Ok(method_not_allowed("POST"));
                }
                let outcome = body
                    .get("outcome")
                    .and_then(Value::as_str)
                    .unwrap_or("done")
                    .to_string();
                let seq = body.get("seq").and_then(Value::as_u64);
                let (handle, who) = self.human_session(id, &principal, &agent)?;
                let mut s = handle.lock().unwrap_or_else(|e| e.into_inner());
                let out = s.complete_human(&outcome, &who, seq)?;
                self.events.publish(json!({
                    "event": "takeover.completed", "session_id": id, "outcome": outcome,
                }));
                Ok(Response::json(200, &out))
            }

            ["v1", "sessions", id, "takeover", "input"] => {
                if req.method != "POST" {
                    return Ok(method_not_allowed("POST"));
                }
                let event = body
                    .get("event")
                    .cloned()
                    .ok_or_else(|| JxError::invalid_argument("missing object field `event`"))?;
                let (handle, _who) = self.human_session(id, &principal, &agent)?;
                let mut s = handle.lock().unwrap_or_else(|e| e.into_inner());
                Ok(Response::json(200, &s.human_input(&event)?))
            }

            // Page-change watches. Start/stop are NETWORK (a watch
            // polls in the background and may POST signed events to
            // an operator-allowlisted webhook host); list/wait READ.
            ["v1", "sessions", id, "watches"] => match req.method.as_str() {
                "GET" => {
                    let handle = self.session(id, Operation::GetWatches, &agent)?;
                    let mut s = handle.lock().unwrap_or_else(|e| e.into_inner());
                    Ok(Response::json(200, &s.list_watches()))
                }
                "POST" => {
                    let spec = jx_session::watch::WatchSpec::from_json(&body)?;
                    let handle = self.session(id, Operation::ManageWatches, &agent)?;
                    let mut s = handle.lock().unwrap_or_else(|e| e.into_inner());
                    let out = s.start_watch(spec, self.browser.watch_config())?;
                    Ok(Response::json(201, &out))
                }
                _ => Ok(method_not_allowed("GET, POST")),
            },

            ["v1", "sessions", id, "watches", watch_id, "wait"] => {
                if req.method != "POST" {
                    return Ok(method_not_allowed("POST"));
                }
                let since_seq = body.get("since_seq").and_then(Value::as_u64).unwrap_or(0);
                let timeout = jx_session::page::wait_timeout(
                    body.get("timeout_ms").and_then(Value::as_u64),
                    std::time::Duration::from_secs(30),
                )?;
                let handle = self.session(id, Operation::GetWatches, &agent)?;
                let watch = {
                    let s = handle.lock().unwrap_or_else(|e| e.into_inner());
                    s.watch_handle(watch_id)?
                };
                // No session lock held while waiting.
                Ok(Response::json(
                    200,
                    &watch.wait_for_change(since_seq, timeout),
                ))
            }

            ["v1", "sessions", id, "watches", watch_id] => match req.method.as_str() {
                "DELETE" => {
                    let handle = self.session(id, Operation::ManageWatches, &agent)?;
                    let mut s = handle.lock().unwrap_or_else(|e| e.into_inner());
                    Ok(Response::json(200, &s.stop_watch(watch_id)?))
                }
                _ => Ok(method_not_allowed("DELETE")),
            },

            ["v1", "sessions", id, "click"] => {
                let loc = parse_locator(&body)?;
                let frame_id = body
                    .get("frame_id")
                    .and_then(Value::as_str)
                    .map(str::to_string);
                let handle = self.session(id, Operation::Click, &agent)?;
                let mut s = handle.lock().unwrap_or_else(|e| e.into_inner());
                let outcome = match &frame_id {
                    Some(fid) => s.active()?.click_frame(fid, &loc)?,
                    None => s.active()?.click(&loc)?,
                };
                Ok(Response::json(
                    200,
                    &json!({ "element": outcome.element, "strategy": outcome.strategy }),
                ))
            }

            ["v1", "sessions", id, "fill"] => {
                let loc = parse_locator(&body)?;
                let text = required_str(&body, "text")?;
                let frame_id = body
                    .get("frame_id")
                    .and_then(Value::as_str)
                    .map(str::to_string);
                let handle = self.session(id, Operation::Fill, &agent)?;
                let mut s = handle.lock().unwrap_or_else(|e| e.into_inner());
                let outcome = match &frame_id {
                    Some(fid) => s.active()?.fill_frame(fid, &loc, &text)?,
                    None => s.active()?.fill(&loc, &text)?,
                };
                Ok(Response::json(
                    200,
                    &json!({ "element": outcome.element, "strategy": outcome.strategy }),
                ))
            }

            ["v1", "sessions", id, "type"] => {
                let loc = parse_locator(&body)?;
                let text = required_str(&body, "text")?;
                let handle = self.session(id, Operation::Type, &agent)?;
                let mut s = handle.lock().unwrap_or_else(|e| e.into_inner());
                let outcome = s.active()?.type_text(&loc, &text)?;
                Ok(Response::json(
                    200,
                    &json!({ "element": outcome.element, "strategy": outcome.strategy }),
                ))
            }

            ["v1", "sessions", id, "press"] => {
                let key = required_str(&body, "key")?;
                let handle = self.session(id, Operation::Press, &agent)?;
                let mut s = handle.lock().unwrap_or_else(|e| e.into_inner());
                s.active()?.press(&key)?;
                Ok(Response::json(200, &json!({"ok": true})))
            }

            ["v1", "sessions", id, "scroll"] => {
                let selector = body.get("selector").and_then(Value::as_str);
                let dx = body.get("dx").and_then(Value::as_f64).unwrap_or(0.0);
                let dy = body.get("dy").and_then(Value::as_f64).unwrap_or(0.0);
                let handle = self.session(id, Operation::Scroll, &agent)?;
                let mut s = handle.lock().unwrap_or_else(|e| e.into_inner());
                s.active()?.scroll(selector, dx, dy)?;
                Ok(Response::json(200, &json!({"ok": true})))
            }

            ["v1", "sessions", id, "select"] => {
                let loc = parse_locator(&body)?;
                let value = required_str(&body, "value")?;
                let handle = self.session(id, Operation::SelectOption, &agent)?;
                let mut s = handle.lock().unwrap_or_else(|e| e.into_inner());
                let outcome = s.active()?.select_option(&loc, &value)?;
                Ok(Response::json(
                    200,
                    &json!({ "element": outcome.element, "strategy": outcome.strategy }),
                ))
            }

            ["v1", "sessions", id, "double-click"] => {
                let loc = parse_locator(&body)?;
                let handle = self.session(id, Operation::Click, &agent)?;
                let mut s = handle.lock().unwrap_or_else(|e| e.into_inner());
                let outcome = s.active()?.double_click(&loc)?;
                Ok(Response::json(
                    200,
                    &json!({ "element": outcome.element, "strategy": outcome.strategy }),
                ))
            }

            ["v1", "sessions", id, "check"] => {
                let loc = parse_locator(&body)?;
                let handle = self.session(id, Operation::Check, &agent)?;
                let mut s = handle.lock().unwrap_or_else(|e| e.into_inner());
                let outcome = s.active()?.check(&loc)?;
                Ok(Response::json(
                    200,
                    &json!({ "element": outcome.element, "strategy": outcome.strategy }),
                ))
            }

            ["v1", "sessions", id, "uncheck"] => {
                let loc = parse_locator(&body)?;
                let handle = self.session(id, Operation::Check, &agent)?;
                let mut s = handle.lock().unwrap_or_else(|e| e.into_inner());
                let outcome = s.active()?.uncheck(&loc)?;
                Ok(Response::json(
                    200,
                    &json!({ "element": outcome.element, "strategy": outcome.strategy }),
                ))
            }

            // Upload exposes local files to the page: DOWNLOAD permission,
            // paths validated in jx-session (exist, regular, bounded).
            ["v1", "sessions", id, "upload"] => {
                let loc = parse_locator(&body)?;
                let files = parse_files(&body)?;
                let handle = self.session(id, Operation::UploadFile, &agent)?;
                let mut s = handle.lock().unwrap_or_else(|e| e.into_inner());
                let outcome = s.active()?.upload_files(&loc, &files)?;
                Ok(Response::json(
                    200,
                    &json!({ "element": outcome.element, "strategy": outcome.strategy, "files": files.len() }),
                ))
            }

            ["v1", "sessions", id, "drag"] => {
                let source = parse_locator_key(&body, "source")?;
                let target = parse_locator_key(&body, "target")?;
                let handle = self.session(id, Operation::DragAndDrop, &agent)?;
                let mut s = handle.lock().unwrap_or_else(|e| e.into_inner());
                let (from, to) = s.active()?.drag_and_drop(&source, &target)?;
                Ok(Response::json(
                    200,
                    &json!({ "source": from.element, "target": to.element }),
                ))
            }

            ["v1", "sessions", id, "screenshot"] => {
                let opts = ScreenshotOptions {
                    format: match body.get("format").and_then(Value::as_str) {
                        Some("jpeg") => ScreenshotFormat::Jpeg,
                        _ => ScreenshotFormat::Png,
                    },
                    quality: body.get("quality").and_then(Value::as_u64).unwrap_or(80) as u8,
                    full_page: body
                        .get("full_page")
                        .and_then(Value::as_bool)
                        .unwrap_or(false),
                    element: body
                        .get("element")
                        .and_then(Value::as_str)
                        .map(str::to_string),
                    clip: parse_clip(&body)?,
                    locator: if body.get("locator").is_some() {
                        Some(parse_locator(&body)?)
                    } else {
                        None
                    },
                };
                let handle = self.session(id, Operation::Screenshot, &agent)?;
                let mut s = handle.lock().unwrap_or_else(|e| e.into_inner());
                let (data, mime) = s.active()?.screenshot_base64(&opts)?;
                let padding = data.bytes().rev().take_while(|b| *b == b'=').count();
                Ok(Response::json(
                    200,
                    &json!({
                        "mime_type": mime,
                        "bytes": data.len() / 4 * 3 - padding,
                        "data": data,
                    }),
                ))
            }

            ["v1", "sessions", id, "pdf"] => {
                let opts: PdfOptions = serde_json::from_value(body.clone())
                    .map_err(|e| JxError::invalid_argument(format!("invalid pdf options: {e}")))?;
                let handle = self.session(id, Operation::Pdf, &agent)?;
                let mut s = handle.lock().unwrap_or_else(|e| e.into_inner());
                let data = s.active()?.pdf_base64(&opts)?;
                let padding = data.bytes().rev().take_while(|b| *b == b'=').count();
                Ok(Response::json(
                    200,
                    &json!({
                        "mime_type": "application/pdf",
                        "bytes": data.len() / 4 * 3 - padding,
                        "data": data,
                    }),
                ))
            }

            // Arbitrary JS is full page control: ADMIN only, bounded
            // expression/result, expression never logged/traced.
            ["v1", "sessions", id, "evaluate"] => {
                let expression = required_str(&body, "expression")?.to_string();
                let handle = self.session(id, Operation::Evaluate, &agent)?;
                let mut s = handle.lock().unwrap_or_else(|e| e.into_inner());
                let value = s.active()?.evaluate_agent(&expression)?;
                Ok(Response::json(200, &json!({ "value": value })))
            }

            ["v1", "sessions", id, "network"] => {
                let handle = self.session(id, Operation::GetNetworkLogs, &agent)?;
                let mut s = handle.lock().unwrap_or_else(|e| e.into_inner());
                let events = s.active()?.network_events();
                Ok(Response::json(200, &json!(events)))
            }

            // Test emulation: viewport/locale/timezone/geolocation/UA
            // overrides for testing your own sites (not stealth).
            ["v1", "sessions", id, "emulation"] => match req.method.as_str() {
                "GET" => {
                    let handle = self.session(id, Operation::GetStatus, &agent)?;
                    let s = handle.lock().unwrap_or_else(|e| e.into_inner());
                    Ok(Response::json(
                        200,
                        &json!({ "emulation": s.emulation_state() }),
                    ))
                }
                "POST" => {
                    let update = jx_session::emulation::EmulationOptions::from_json(&body)?;
                    let handle = self.session(id, Operation::Emulate, &agent)?;
                    let mut s = handle.lock().unwrap_or_else(|e| e.into_inner());
                    let state = s.set_emulation(&update)?;
                    Ok(Response::json(200, &json!({ "emulation": state })))
                }
                _ => Ok(method_not_allowed("GET, POST")),
            },

            // Cookies: values are credentials; NETWORK permission,
            // never logged (route logging is path+status only).
            ["v1", "sessions", id, "cookies"] => match req.method.as_str() {
                "GET" => {
                    let urls = req.query("url").map(|u| vec![u]);
                    let handle = self.session(id, Operation::ManageCookies, &agent)?;
                    let mut s = handle.lock().unwrap_or_else(|e| e.into_inner());
                    let out = s.active()?.get_cookies(urls.as_deref())?;
                    Ok(Response::json(200, &out))
                }
                "POST" => {
                    let spec = jx_session::emulation::CookieSpec::from_json(&body)?;
                    let handle = self.session(id, Operation::ManageCookies, &agent)?;
                    let mut s = handle.lock().unwrap_or_else(|e| e.into_inner());
                    s.active()?.set_cookie(&spec)?;
                    Ok(Response::json(200, &json!({ "set": spec.name })))
                }
                "DELETE" => {
                    let name = required_str(&body, "name")?;
                    let url = body.get("url").and_then(Value::as_str);
                    let domain = body.get("domain").and_then(Value::as_str);
                    let path = body.get("path").and_then(Value::as_str);
                    let handle = self.session(id, Operation::ManageCookies, &agent)?;
                    let mut s = handle.lock().unwrap_or_else(|e| e.into_inner());
                    s.active()?.delete_cookies(&name, url, domain, path)?;
                    Ok(Response::json(200, &json!({ "deleted": name })))
                }
                _ => Ok(method_not_allowed("GET, POST, DELETE")),
            },

            ["v1", "sessions", id, "clear-storage"] => {
                if req.method != "POST" {
                    return Ok(method_not_allowed("POST"));
                }
                let handle = self.session(id, Operation::ManageCookies, &agent)?;
                let mut s = handle.lock().unwrap_or_else(|e| e.into_inner());
                let out = s.active()?.clear_storage()?;
                Ok(Response::json(200, &out))
            }

            ["v1", "profiles"] => match req.method.as_str() {
                "GET" => {
                    let owner = req.query("owner").unwrap_or_else(|| agent.clone());
                    Ok(Response::json(
                        200,
                        &json!({ "owner": owner, "profiles": self.browser.list_auth_profiles(&owner) }),
                    ))
                }
                _ => Ok(method_not_allowed("GET")),
            },

            ["v1", "sessions", id, "profile"] => {
                if req.method != "POST" {
                    return Ok(method_not_allowed("POST"));
                }
                let name = required_str(&body, "name")?;
                let sid = parse_session_id(id)?;
                self.session(id, Operation::ManageSession, &agent)?;
                self.browser.save_auth_profile(&sid, &agent, &name)?;
                Ok(Response::json(
                    200,
                    &json!({ "saved": name, "owner": agent }),
                ))
            }

            // Playwright storageState: export is ADMIN (the document
            // restores a logged-in session, like a saved profile);
            // import is NETWORK and strictly validated before any of
            // it applies. Values are never logged (route logging is
            // path+status only).
            ["v1", "sessions", id, "storage-state"] => match req.method.as_str() {
                "GET" => {
                    let handle = self.session(id, Operation::ManageSession, &agent)?;
                    let mut s = handle.lock().unwrap_or_else(|e| e.into_inner());
                    Ok(Response::json(200, &s.export_storage_state()?))
                }
                "POST" => {
                    let state = body.get("storage_state").ok_or_else(|| {
                        JxError::invalid_argument("storage_state (object) is required")
                    })?;
                    let handle = self.session(id, Operation::ManageCookies, &agent)?;
                    let mut s = handle.lock().unwrap_or_else(|e| e.into_inner());
                    Ok(Response::json(200, &s.import_storage_state(state)?))
                }
                _ => Ok(method_not_allowed("GET, POST")),
            },

            // Visual baselines: owner-scoped named viewport PNGs in
            // the data dir (0600). Owner is the authenticated agent,
            // never a body field (same rule as checkpoints).
            ["v1", "sessions", id, "baselines"] => {
                if req.method != "POST" {
                    return Ok(method_not_allowed("POST"));
                }
                let sid = parse_session_id(id)?;
                self.session(id, Operation::ManageBaselines, &agent)?;
                let name = body
                    .get("name")
                    .and_then(Value::as_str)
                    .ok_or_else(|| JxError::invalid_argument("name (string) is required"))?;
                let meta = self.browser.capture_baseline(&sid, &agent, name)?;
                Ok(Response::json(201, &meta))
            }

            ["v1", "sessions", id, "visual-diff"] => {
                if req.method != "POST" {
                    return Ok(method_not_allowed("POST"));
                }
                let sid = parse_session_id(id)?;
                let name = body
                    .get("name")
                    .and_then(Value::as_str)
                    .ok_or_else(|| JxError::invalid_argument("name (string) is required"))?;
                if body.get("threshold").is_some_and(|v| v.as_u64().is_none()) {
                    return Err(JxError::invalid_argument(
                        "threshold must be an integer 0..=255",
                    ));
                }
                let opts = jx_session::visual::VisualDiffOptions {
                    threshold: body
                        .get("threshold")
                        .and_then(Value::as_u64)
                        .unwrap_or(jx_session::visual::DEFAULT_THRESHOLD),
                    max_diff_ratio: body.get("max_diff_ratio").and_then(Value::as_f64),
                    mask_selectors: body
                        .get("mask_selectors")
                        .and_then(Value::as_array)
                        .map(|a| {
                            a.iter()
                                .filter_map(Value::as_str)
                                .map(str::to_string)
                                .collect()
                        })
                        .unwrap_or_default(),
                    include_diff_image: body
                        .get("include_diff_image")
                        .and_then(Value::as_bool)
                        .unwrap_or(false),
                };
                self.session(id, Operation::VisualDiff, &agent)?;
                Ok(Response::json(
                    200,
                    &self.browser.visual_diff(&sid, &agent, name, &opts)?,
                ))
            }

            ["v1", "baselines"] => match req.method.as_str() {
                "GET" => Ok(Response::json(200, &self.browser.list_baselines(&agent)?)),
                _ => Ok(method_not_allowed("GET")),
            },

            ["v1", "baselines", name] => match req.method.as_str() {
                "DELETE" => Ok(Response::json(
                    200,
                    &self.browser.delete_baseline(&agent, name)?,
                )),
                _ => Ok(method_not_allowed("DELETE")),
            },

            // Session checkpoints: opt-in persistence/resume across
            // server restarts. Files are per-owner credentials; the
            // owner is the authenticated agent (scoped tokens are
            // forced to their own name), never a body field.
            ["v1", "sessions", id, "checkpoint"] => {
                if req.method != "POST" {
                    return Ok(method_not_allowed("POST"));
                }
                let sid = parse_session_id(id)?;
                self.session(id, Operation::ManageSession, &agent)?;
                let name = body.get("name").and_then(Value::as_str);
                let ttl = body.get("ttl_seconds").and_then(Value::as_u64);
                let meta = self.browser.create_checkpoint(&sid, &agent, name, ttl)?;
                Ok(Response::json(201, &meta))
            }

            ["v1", "checkpoints"] => match req.method.as_str() {
                "GET" => Ok(Response::json(200, &self.browser.list_checkpoints(&agent)?)),
                _ => Ok(method_not_allowed("GET")),
            },

            ["v1", "checkpoints", checkpoint_id] => match req.method.as_str() {
                "DELETE" => Ok(Response::json(
                    200,
                    &self.browser.delete_checkpoint(&agent, checkpoint_id)?,
                )),
                _ => Ok(method_not_allowed("DELETE")),
            },

            ["v1", "checkpoints", checkpoint_id, "restore"] => {
                if req.method != "POST" {
                    return Ok(method_not_allowed("POST"));
                }
                let mode =
                    match body.get("mode").and_then(Value::as_str) {
                        Some(m) => Some(BrowserMode::parse(m).ok_or_else(|| {
                            JxError::invalid_argument(format!("unknown mode {m}"))
                        })?),
                        None => None,
                    };
                let permission = match body.get("permission").and_then(Value::as_str) {
                    Some(p) => Permission::parse(p).ok_or_else(|| {
                        JxError::invalid_argument(format!("unknown permission {p}"))
                    })?,
                    None => Permission::Interact,
                };
                let isolation = body.get("isolation").and_then(Value::as_str);
                // Restore creates a session: scoped tokens get the
                // same ceiling/quota/domain/TTL treatment as launch,
                // and the checkpoint permission is never inherited.
                let (allowed_domains, ttl_seconds, quota) = match &principal {
                    Principal::Operator => (Vec::new(), 0, jx_core::UsageQuota::default()),
                    Principal::Scoped(t) => {
                        if permission > principal.ceiling() {
                            return Err(JxError::permission_denied(format!(
                                "permission {permission:?} exceeds token ceiling {:?}",
                                principal.ceiling()
                            )));
                        }
                        if let Some(max) = t.max_sessions {
                            if self.browser.session_count_for(&t.name) >= max {
                                return Err(JxError::new(
                                    jx_core::ErrorKind::ResourceExhausted,
                                    format!("token {} session quota ({max}) reached", t.name),
                                ));
                            }
                        }
                        (
                            t.allowed_domains.clone(),
                            t.session_ttl_seconds.unwrap_or(0),
                            t.usage_quota(),
                        )
                    }
                };
                let (_handle, report) = self.browser.restore_checkpoint(
                    &agent,
                    checkpoint_id,
                    mode,
                    permission,
                    isolation,
                    &allowed_domains,
                    ttl_seconds,
                    quota,
                )?;
                self.metrics
                    .sessions_created
                    .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                self.events.publish(json!({
                    "event": "session.created",
                    "session_id": report.get("session_id"),
                    "checkpoint_id": checkpoint_id,
                }));
                Ok(Response::json(201, &report))
            }

            // Opt-in response-body capture: bodies can contain
            // secrets, so NETWORK permission; off by default.
            ["v1", "sessions", id, "body-capture"] => match req.method.as_str() {
                "GET" => {
                    let handle = self.session(id, Operation::GetNetworkLogs, &agent)?;
                    let s = handle.lock().unwrap_or_else(|e| e.into_inner());
                    Ok(Response::json(200, &s.body_capture_state()))
                }
                "POST" => {
                    let enabled =
                        body.get("enabled")
                            .and_then(Value::as_bool)
                            .ok_or_else(|| {
                                JxError::invalid_argument("enabled (boolean) is required")
                            })?;
                    let max_body_bytes = match body.get("max_body_bytes") {
                        None => None,
                        Some(v) => Some(
                            v.as_u64()
                                .filter(|n| (1..=262_144).contains(n))
                                .ok_or_else(|| {
                                    JxError::invalid_argument("max_body_bytes must be 1..=262144")
                                })? as usize,
                        ),
                    };
                    let handle = self.session(id, Operation::GetNetworkLogs, &agent)?;
                    let mut s = handle.lock().unwrap_or_else(|e| e.into_inner());
                    let state = s.set_body_capture(enabled, max_body_bytes)?;
                    Ok(Response::json(200, &state))
                }
                _ => Ok(method_not_allowed("GET, POST")),
            },

            ["v1", "sessions", id, "har"] => {
                let handle = self.session(id, Operation::GetNetworkLogs, &agent)?;
                let mut s = handle.lock().unwrap_or_else(|e| e.into_inner());
                let har = s.active()?.har();
                Ok(Response::json(200, &har))
            }

            // HAR import: recorded GET responses become exact-URL
            // fulfill rules (NETWORK). Sensitive headers are dropped,
            // bodies are never echoed; report is counts only.
            ["v1", "sessions", id, "har", "import"] => {
                if req.method != "POST" {
                    return Ok(method_not_allowed("POST"));
                }
                let har = body
                    .get("har")
                    .ok_or_else(|| JxError::invalid_argument("har (object) is required"))?;
                let mut options = json!({});
                if let Some(pattern) = body.get("url_pattern") {
                    options["url_pattern"] = pattern.clone();
                }
                if let Some(not_found) = body.get("not_found") {
                    options["not_found"] = not_found.clone();
                }
                let handle = self.session(id, Operation::InterceptNetwork, &agent)?;
                let mut s = handle.lock().unwrap_or_else(|e| e.into_inner());
                Ok(Response::json(200, &s.import_har(har, &options)?))
            }

            ["v1", "sessions", id, "trace"] => {
                let handle = self.session(id, Operation::GetNetworkLogs, &agent)?;
                let mut s = handle.lock().unwrap_or_else(|e| e.into_inner());
                let bundle = s.active()?.trace_bundle()?;
                Ok(Response::json(200, &bundle))
            }

            // Recording export: placeholders, never sensitive values.
            ["v1", "sessions", id, "recording"] => {
                let handle = self.session(id, Operation::ExportRecording, &agent)?;
                let mut s = handle.lock().unwrap_or_else(|e| e.into_inner());
                Ok(Response::json(200, &s.active()?.recording_export()))
            }

            // Replay: validated step vocabulary only; evaluate steps
            // are rejected, upload steps need DOWNLOAD on top.
            ["v1", "sessions", id, "replay"] => {
                if req.method != "POST" {
                    return Ok(method_not_allowed("POST"));
                }
                let steps = body
                    .get("steps")
                    .cloned()
                    .ok_or_else(|| JxError::invalid_argument("steps (array) is required"))?;
                let substitutions = body.get("substitutions").cloned().unwrap_or(json!({}));
                let stop_on_error = body
                    .get("stop_on_error")
                    .and_then(Value::as_bool)
                    .unwrap_or(true);
                let has_upload = steps
                    .as_array()
                    .map(|a| {
                        a.iter().any(|st| {
                            st.get("action").and_then(Value::as_str) == Some("upload_files")
                        })
                    })
                    .unwrap_or(false);
                if has_upload {
                    self.session(id, Operation::UploadFile, &agent)?;
                }
                let handle = self.session(id, Operation::Replay, &agent)?;
                let mut s = handle.lock().unwrap_or_else(|e| e.into_inner());
                let page = s.active()?;
                let timeout = jx_session::page::wait_timeout(
                    body.get("step_timeout_ms").and_then(Value::as_u64),
                    page.action_timeout,
                )?;
                let report = page.replay(&steps, &substitutions, timeout, stop_on_error)?;
                Ok(Response::json(200, &report))
            }

            // Timed JPEG frame bundle (not an encoded video).
            ["v1", "sessions", id, "capture-frames"] => {
                if req.method != "POST" {
                    return Ok(method_not_allowed("POST"));
                }
                let handle = self.session(id, Operation::Screenshot, &agent)?;
                let mut s = handle.lock().unwrap_or_else(|e| e.into_inner());
                let bundle = s.active()?.capture_frame_bundle(
                    body.get("duration_ms")
                        .and_then(Value::as_u64)
                        .unwrap_or(3000),
                    body.get("max_frames").and_then(Value::as_u64).unwrap_or(60) as usize,
                    body.get("quality").and_then(Value::as_u64).unwrap_or(70) as u8,
                    body.get("max_width")
                        .and_then(Value::as_u64)
                        .unwrap_or(1280) as u32,
                    body.get("max_height")
                        .and_then(Value::as_u64)
                        .unwrap_or(720) as u32,
                )?;
                Ok(Response::json(200, &bundle))
            }

            ["v1", "sessions", id, "wait"] => {
                if req.method != "POST" {
                    return Ok(method_not_allowed("POST"));
                }
                // {"kind": "selector"|"text"|"url"|"load_state"|"frame", ...}
                // with the same fields as the MCP wait tools.
                let kind = required_str(&body, "kind")?;
                let handle = self.session(id, Operation::Wait, &agent)?;
                let mut s = handle.lock().unwrap_or_else(|e| e.into_inner());
                let page = s.active()?;
                let timeout_ms = body.get("timeout_ms").and_then(Value::as_u64);
                let result = match kind.as_str() {
                    "selector" => {
                        let selector = required_str(&body, "selector")?;
                        let state = match body.get("state").and_then(Value::as_str) {
                            None => jx_session::SelectorState::Visible,
                            Some(v) => jx_session::SelectorState::parse(v).ok_or_else(|| {
                                JxError::invalid_argument(format!("unknown state {v}"))
                            })?,
                        };
                        let timeout =
                            jx_session::page::wait_timeout(timeout_ms, page.action_timeout)?;
                        page.wait_for_selector(&selector, state, timeout)?
                    }
                    "text" => {
                        let text = required_str(&body, "text")?;
                        let selector = body.get("selector").and_then(Value::as_str);
                        let case_sensitive = body
                            .get("case_sensitive")
                            .and_then(Value::as_bool)
                            .unwrap_or(false);
                        let timeout =
                            jx_session::page::wait_timeout(timeout_ms, page.action_timeout)?;
                        page.wait_for_text(&text, selector, case_sensitive, timeout)?
                    }
                    "url" => {
                        let pattern = required_str(&body, "pattern")?;
                        let timeout =
                            jx_session::page::wait_timeout(timeout_ms, page.action_timeout)?;
                        page.wait_for_url_timeout(&pattern, timeout)?
                    }
                    "frame" => {
                        let frame_id = body.get("frame_id").and_then(Value::as_str);
                        let pattern = body.get("url_pattern").and_then(Value::as_str);
                        let timeout =
                            jx_session::page::wait_timeout(timeout_ms, page.navigation_timeout)?;
                        page.wait_for_frame(frame_id, pattern, timeout)?
                    }
                    "load_state" => {
                        let state = match body.get("state").and_then(Value::as_str) {
                            None => jx_session::LoadState::Load,
                            Some(v) => jx_session::LoadState::parse(v).ok_or_else(|| {
                                JxError::invalid_argument(format!("unknown load state {v}"))
                            })?,
                        };
                        let timeout =
                            jx_session::page::wait_timeout(timeout_ms, page.navigation_timeout)?;
                        page.wait_for_load_state_timeout(state, timeout)?
                    }
                    other => {
                        return Err(JxError::invalid_argument(format!(
                        "unknown wait kind {other}: use selector, text, url, load_state or frame"
                    )))
                    }
                };
                Ok(Response::json(200, &result))
            }

            ["v1", "sessions", id, "dialog-policy"] => {
                if req.method != "POST" {
                    return Ok(method_not_allowed("POST"));
                }
                let policy_str = required_str(&body, "policy")?;
                let policy = jx_session::DialogPolicy::parse(&policy_str).ok_or_else(|| {
                    JxError::invalid_argument(format!("unknown dialog policy {policy_str}"))
                })?;
                let prompt_text = body
                    .get("prompt_text")
                    .and_then(Value::as_str)
                    .map(str::to_string);
                let handle = self.session(id, Operation::SetDialogPolicy, &agent)?;
                let mut s = handle.lock().unwrap_or_else(|e| e.into_inner());
                s.set_dialog_policy(policy, prompt_text)?;
                Ok(Response::json(
                    200,
                    &json!({
                        "policy": policy.as_str(),
                        "prompt_text_set": s.dialog_prompt_text.is_some(),
                    }),
                ))
            }

            ["v1", "sessions", id, "dialogs"] => {
                if req.method != "GET" {
                    return Ok(method_not_allowed("GET"));
                }
                let handle = self.session(id, Operation::GetDialogs, &agent)?;
                let mut s = handle.lock().unwrap_or_else(|e| e.into_inner());
                Ok(Response::json(200, &s.dialogs()))
            }

            ["v1", "sessions", id, "downloads"] => {
                if req.method != "GET" {
                    return Ok(method_not_allowed("GET"));
                }
                let handle = self.session(id, Operation::Download, &agent)?;
                let mut s = handle.lock().unwrap_or_else(|e| e.into_inner());
                Ok(Response::json(200, &s.downloads()))
            }

            // Request routing rules: NETWORK permission (InterceptNetwork).
            // Fulfill/abort answer locally without network access; continue
            // is still SSRF-policy-checked per request, so rules cannot
            // allowlist private addresses. Not ADMIN: raw CDP (which does
            // bypass interception) is the ADMIN surface.
            ["v1", "sessions", id, "routes"] => match req.method.as_str() {
                "POST" => {
                    let (pattern, action) = jx_network::parse_rule_json(&body)?;
                    let handle = self.session(id, Operation::InterceptNetwork, &agent)?;
                    let s = handle.lock().unwrap_or_else(|e| e.into_inner());
                    let rule_id = s.routes.add(&pattern, action)?;
                    let rule = s
                        .routes
                        .list()
                        .into_iter()
                        .find(|r| r.id == rule_id)
                        .map(|r| r.to_json());
                    Ok(Response::json(201, &json!({ "rule": rule })))
                }
                "GET" => {
                    let handle = self.session(id, Operation::InterceptNetwork, &agent)?;
                    let s = handle.lock().unwrap_or_else(|e| e.into_inner());
                    let rules: Vec<Value> = s.routes.list().iter().map(|r| r.to_json()).collect();
                    Ok(Response::json(200, &json!({ "rules": rules })))
                }
                "DELETE" => {
                    let handle = self.session(id, Operation::InterceptNetwork, &agent)?;
                    let s = handle.lock().unwrap_or_else(|e| e.into_inner());
                    Ok(Response::json(200, &json!({ "removed": s.routes.clear() })))
                }
                _ => Ok(method_not_allowed("GET, POST, DELETE")),
            },

            ["v1", "sessions", id, "routes", rule_id] => match req.method.as_str() {
                "DELETE" => {
                    let rule_id: u64 = rule_id.parse().map_err(|_| {
                        JxError::invalid_argument(format!("invalid rule id {rule_id}"))
                    })?;
                    let handle = self.session(id, Operation::InterceptNetwork, &agent)?;
                    let s = handle.lock().unwrap_or_else(|e| e.into_inner());
                    Ok(Response::json(
                        200,
                        &json!({ "removed": s.routes.remove(rule_id), "rule_id": rule_id }),
                    ))
                }
                _ => Ok(method_not_allowed("DELETE")),
            },

            ["v1", "sessions", id, "page-errors"] => match req.method.as_str() {
                "GET" => {
                    let handle = self.session(id, Operation::GetStatus, &agent)?;
                    let mut s = handle.lock().unwrap_or_else(|e| e.into_inner());
                    let page = s.active()?;
                    let errors = page.page_errors();
                    let dropped = page.page_errors_dropped();
                    if req.query("clear").as_deref() == Some("true") {
                        page.clear_page_errors();
                    }
                    Ok(Response::json(
                        200,
                        &json!({ "errors": errors, "dropped": dropped }),
                    ))
                }
                _ => Ok(method_not_allowed("GET")),
            },

            ["v1", "sessions", id, "console"] => match req.method.as_str() {
                "GET" => {
                    let level = req.query("level");
                    let limit = req.query("limit").and_then(|v| v.parse().ok());
                    let since_seq = req.query("since_seq").and_then(|v| v.parse().ok());
                    let clear = req.query("clear").as_deref() == Some("true");
                    let handle = self.session(id, Operation::GetConsoleLogs, &agent)?;
                    let mut s = handle.lock().unwrap_or_else(|e| e.into_inner());
                    let logs =
                        s.active()?
                            .console_query(level.as_deref(), limit, since_seq, clear)?;
                    Ok(Response::json(200, &logs))
                }
                _ => Ok(method_not_allowed("GET")),
            },

            ["v1", "sessions", id, "a11y-audit"] => match req.method.as_str() {
                "GET" => {
                    let max_findings = req.query("max_findings").and_then(|v| v.parse().ok());
                    let handle = self.session(id, Operation::A11yAudit, &agent)?;
                    let mut s = handle.lock().unwrap_or_else(|e| e.into_inner());
                    let result = match req.query("frame_id") {
                        Some(fid) => s.active()?.a11y_audit_frame(&fid, max_findings)?,
                        None => s.active()?.a11y_audit(max_findings)?,
                    };
                    Ok(Response::json(200, &result))
                }
                _ => Ok(method_not_allowed("GET")),
            },

            // Clipboard: GET reads (ADMIN — may hold copied
            // secrets), POST {text} writes (INTERACT). Content is
            // never logged; audit records route/status only.
            ["v1", "sessions", id, "clipboard"] => match req.method.as_str() {
                "GET" => {
                    let handle = self.session(id, Operation::ClipboardRead, &agent)?;
                    let mut s = handle.lock().unwrap_or_else(|e| e.into_inner());
                    Ok(Response::json(200, &s.clipboard_read()?))
                }
                "POST" => {
                    let text = required_str(&body, "text")?;
                    let handle = self.session(id, Operation::ClipboardWrite, &agent)?;
                    let mut s = handle.lock().unwrap_or_else(|e| e.into_inner());
                    Ok(Response::json(200, &s.clipboard_write(&text)?))
                }
                _ => Ok(method_not_allowed("GET, POST")),
            },

            _ => Ok(Response::error(404, "not_found", "no such route")),
        }
    }

    /// Check the bearer token, if one is configured.
    /// DNS-rebinding / CSRF guard.
    ///
    /// With no credential configured the server is loopback-only by
    /// construction, but a hostile website can still resolve its own
    /// domain to 127.0.0.1 and talk to it same-origin. So: without a
    /// credential, the `Host` must be a loopback name/address. Either
    /// way, a cross-origin `Origin` (host differs from `Host`) is
    /// rejected — legitimate API clients send no Origin, and the
    /// built-in viewer is same-origin.
    pub(crate) fn check_host_origin(&self, req: &Request) -> JxResult<()> {
        let host = req.header("host").unwrap_or("");
        let host_name = host
            .rsplit_once(':')
            .filter(|(_, p)| p.chars().all(|c| c.is_ascii_digit()))
            .map(|(h, _)| h)
            .unwrap_or(host)
            .trim_matches(['[', ']'])
            .to_ascii_lowercase();
        if self.token.is_none() && !self.browser.live_auth().has_scoped_tokens() {
            let loopback = host_name == "localhost"
                || host_name == "::1"
                || host_name
                    .parse::<std::net::IpAddr>()
                    .is_ok_and(|ip| ip.is_loopback());
            if !loopback {
                return Err(JxError::permission_denied(
                    "Host is not loopback and no API credential is configured",
                ));
            }
        }
        if let Some(origin) = req.header("origin") {
            let origin_host = origin
                .split("://")
                .nth(1)
                .unwrap_or(origin)
                .split('/')
                .next()
                .unwrap_or("")
                .to_ascii_lowercase();
            if origin_host != host.to_ascii_lowercase() {
                return Err(JxError::permission_denied(
                    "cross-origin requests are not allowed",
                ));
            }
        }
        Ok(())
    }

    pub(crate) fn authorize(&self, req: &Request) -> JxResult<Principal> {
        self.authorize_inner(req, false)
    }

    /// Auth for the raw CDP endpoints. Browserless clients pass the
    /// credential as `?token=` on `/cdp` and `/json/version` (they
    /// cannot always set headers), so the query form is accepted here
    /// even on the plain-HTTP discovery route. Prefer the header:
    /// query strings leak into proxy logs.
    pub(crate) fn authorize_cdp(&self, req: &Request) -> JxResult<Principal> {
        self.ensure_cdp_enabled()?;
        self.check_host_origin(req)?;
        let principal = self.authorize_inner(req, true)?;
        // Raw CDP is full session control with SSRF interception off:
        // a scoped token needs an ADMIN ceiling to use it.
        if principal.ceiling() < Permission::Admin {
            return Err(JxError::permission_denied(
                "raw CDP endpoint requires an ADMIN-ceiling token",
            ));
        }
        Ok(principal)
    }

    fn authorize_inner(&self, req: &Request, allow_query: bool) -> JxResult<Principal> {
        if self.token.is_none() && !self.browser.live_auth().has_scoped_tokens() {
            return Ok(Principal::Operator);
        }
        // Header first. A query parameter is accepted only on WebSocket
        // upgrades (browser clients cannot set headers there); on plain
        // HTTP routes it would leak the token into logs and history.
        let query_token = if allow_query || req.is_websocket_upgrade() {
            req.query("token")
        } else {
            None
        };
        let provided = req
            .header("authorization")
            .and_then(|v| v.strip_prefix("Bearer "))
            .map(str::trim)
            .or(query_token.as_deref());
        match provided {
            Some(t)
                if self.token.as_deref().is_some_and(|expected| {
                    constant_time_eq(t.as_bytes(), expected.as_bytes())
                }) =>
            {
                Ok(Principal::Operator)
            }
            Some(t) => match match_scoped(&self.browser.live_auth().api_tokens(), t) {
                Some(scoped) => Ok(Principal::Scoped(scoped.clone())),
                None => Err(JxError::permission_denied("invalid API token")),
            },
            None => Err(JxError::permission_denied(
                "missing Authorization: Bearer <token>",
            )),
        }
    }

    pub(crate) fn session(&self, id: &str, op: Operation, agent: &str) -> JxResult<SessionHandle> {
        let sid = parse_session_id(id)?;
        self.browser.get(&sid, agent, op)
    }

    /// Human-operator surface (takeover input/completion): only the
    /// operator token, or a scoped token whose ceiling is ADMIN, may
    /// drive/complete a takeover. A scoped agent token below ADMIN
    /// cannot self-approve its own request. Returns the audit name.
    fn human_session(
        &self,
        id: &str,
        principal: &Principal,
        agent: &str,
    ) -> JxResult<(SessionHandle, String)> {
        let who = match principal {
            Principal::Operator => {
                if agent == "api-client" {
                    "operator".to_string()
                } else {
                    agent.to_string()
                }
            }
            Principal::Scoped(t) if principal.ceiling() == Permission::Admin => t.name.clone(),
            Principal::Scoped(_) => {
                return Err(JxError::permission_denied(
                    "takeover input/completion requires the operator token or a scoped token with an ADMIN ceiling; an agent cannot approve its own takeover",
                ));
            }
        };
        let sid = parse_session_id(id)?;
        Ok((self.browser.get_human(&sid)?, who))
    }

    pub(crate) fn principal_is_human(principal: &Principal) -> bool {
        Self::is_human_principal(principal)
    }

    /// Viewer screencast: the operator (or ADMIN-scoped human) may
    /// watch any session — that is the takeover surface — while an
    /// agent principal stays under owner rules.
    fn screencast_session(&self, id: &str, agent: &str, human: bool) -> JxResult<SessionHandle> {
        if human {
            let sid = parse_session_id(id)?;
            self.browser.get_human(&sid)
        } else {
            self.session(id, Operation::Screenshot, agent)
        }
    }

    fn is_human_principal(principal: &Principal) -> bool {
        principal.is_operator() || principal.ceiling() == Permission::Admin
    }

    fn ensure_cdp_enabled(&self) -> JxResult<()> {
        if self.cdp_enabled {
            Ok(())
        } else {
            Err(JxError::permission_denied(
                "raw CDP endpoint is disabled; set cdp_endpoint_enabled in config to enable it",
            ))
        }
    }

    /// Fresh session for a `/cdp` connection (Browserless semantics:
    /// connect launches, disconnect closes).
    pub(crate) fn cdp_new(&self, agent: &str) -> JxResult<CdpAttach> {
        self.ensure_cdp_enabled()?;
        let owner = if validate_owner(agent).is_ok() {
            agent
        } else {
            "cdp-client"
        };
        let handle = self.browser.new_session_with(
            owner,
            self.browser.handle.default_mode,
            Permission::Admin,
        )?;
        let mut session = handle.lock().unwrap_or_else(|e| e.into_inner());
        let (addr, path) = session.cdp_browser_endpoint()?;
        session.set_fetch_interception(false);
        let session_id = session.id.clone();
        drop(session);
        self.events.publish(json!({
            "event": "session.created", "session_id": session_id.as_str(), "via": "cdp"
        }));
        Ok(CdpAttach {
            session_id,
            addr,
            path,
            close_on_disconnect: true,
        })
    }

    /// Attach to an existing session's Chromium. The API credential is
    /// the tenant boundary; when the caller identifies with `x-agent`
    /// it must own the session (same rule as DELETE). Ephemeral
    /// `/json/version` sessions close on disconnect; managed sessions
    /// stay alive and get Fetch interception back.
    pub(crate) fn cdp_attach(&self, id: &str, caller: Option<&str>) -> JxResult<CdpAttach> {
        self.ensure_cdp_enabled()?;
        let sid = parse_session_id(id)?;
        let owner = self
            .browser
            .owner_of(&sid)
            .ok_or_else(|| JxError::not_found(format!("no session {id}")))?;
        if let Some(caller) = caller {
            if caller != owner {
                return Err(JxError::permission_denied(format!(
                    "session {id} belongs to {owner}, not {caller}"
                )));
            }
        }
        // Resumes a suspended session and fails if the process died.
        let handle = self.browser.get(&sid, &owner, Operation::GetStatus)?;
        let mut session = handle.lock().unwrap_or_else(|e| e.into_inner());
        let (addr, path) = session.cdp_browser_endpoint()?;
        session.set_fetch_interception(false);
        drop(session);
        let close_on_disconnect = self
            .ephemeral_cdp
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .remove(id);
        Ok(CdpAttach {
            session_id: sid,
            addr,
            path,
            close_on_disconnect,
        })
    }

    /// End a CDP attachment: close ephemeral/fresh sessions, restore
    /// Fetch interception on managed ones.
    pub(crate) fn cdp_detach(&self, attach: &CdpAttach) {
        if attach.close_on_disconnect {
            let _ = self
                .browser
                .close_session(&attach.session_id, std::time::Duration::from_secs(5));
            self.events.publish(json!({
                "event": "session.closed",
                "session_id": attach.session_id.as_str(),
                "via": "cdp"
            }));
        } else if let Some(handle) = self.browser.handle_of(&attach.session_id) {
            if let Ok(mut session) = handle.try_lock() {
                session.set_fetch_interception(true);
            }
        }
    }

    /// Keep a CDP-driven session from looking idle to the reaper while
    /// its client is connected but quiet.
    pub(crate) fn cdp_touch(&self, id: &SessionId) {
        if let Some(handle) = self.browser.handle_of(id) {
            if let Ok(mut session) = handle.try_lock() {
                session.touch();
            }
        }
    }

    /// `GET /json/version`: launch an ephemeral session and report its
    /// version payload with our proxy URL as `webSocketDebuggerUrl`.
    fn cdp_version(&self, req: &Request) -> JxResult<Response> {
        let agent = req.header("x-agent").unwrap_or("cdp-client");
        let owner = if validate_owner(agent).is_ok() {
            agent
        } else {
            "cdp-client"
        };
        let handle = self.browser.new_session_with(
            owner,
            self.browser.handle.default_mode,
            Permission::Admin,
        )?;
        let (id, version) = {
            let session = handle.lock().unwrap_or_else(|e| e.into_inner());
            (session.id.clone(), session.devtools_version()?)
        };
        {
            let mut ephemeral = self.ephemeral_cdp.lock().unwrap_or_else(|e| e.into_inner());
            // Drop marks for sessions that died before connecting.
            ephemeral.retain(|sid| {
                SessionId::parse(sid)
                    .is_some_and(|parsed| self.browser.handle_of(&parsed).is_some())
            });
            ephemeral.insert(id.as_str().to_string());
        }
        let host = req.header("host").unwrap_or("127.0.0.1");
        // Puppeteer `browserURL` connects to the returned URL without
        // extra headers; echo a query credential back when one was used.
        let query = match req.query("token") {
            Some(t) => format!("?token={t}"),
            None => String::new(),
        };
        self.events.publish(json!({
            "event": "session.created", "session_id": id.as_str(), "via": "cdp"
        }));
        Ok(Response::json(
            200,
            &json!({
                "Browser": version.browser,
                "Protocol-Version": version.protocol_version,
                "User-Agent": version.user_agent,
                "V8-Version": version.v8_version,
                "WebKit-Version": version.webkit_version,
                "webSocketDebuggerUrl": format!(
                    "ws://{host}/v1/sessions/{}/cdp{query}",
                    id.as_str()
                ),
            }),
        ))
    }

    /// Start a live screencast for a session's active page.
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn start_screencast(
        &self,
        id: &str,
        agent: &str,
        human: bool,
        format: &str,
        quality: u8,
        max_width: u32,
        max_height: u32,
    ) -> JxResult<()> {
        let handle = self.screencast_session(id, agent, human)?;
        let mut s = handle.lock().unwrap_or_else(|e| e.into_inner());
        s.active()?
            .start_screencast(format, quality, max_width, max_height, 1)
    }

    /// Wait for the next frame and acknowledge it so more arrive.
    pub(crate) fn next_screencast_frame(
        &self,
        id: &str,
        agent: &str,
        human: bool,
        timeout: std::time::Duration,
    ) -> JxResult<Option<jx_session::page::ScreencastFrame>> {
        let handle = self.screencast_session(id, agent, human)?;
        let mut s = handle.lock().unwrap_or_else(|e| e.into_inner());
        let page = s.active()?;
        match page.screencast_frame(timeout)? {
            Some(frame) => {
                page.ack_screencast_frame(frame.session_id)?;
                Ok(Some(frame))
            }
            None => Ok(None),
        }
    }

    /// Stop a session's screencast.
    pub(crate) fn stop_screencast(&self, id: &str, agent: &str, human: bool) -> JxResult<()> {
        let handle = self.screencast_session(id, agent, human)?;
        let mut s = handle.lock().unwrap_or_else(|e| e.into_inner());
        s.active()?.stop_screencast()
    }
}

/// A raw CDP attachment: where to proxy, and what to do at the end.
/// The address is Chromium's loopback DevTools endpoint; it stays
/// server-side and is never returned to clients.
pub(crate) struct CdpAttach {
    pub session_id: SessionId,
    pub addr: SocketAddr,
    pub path: String,
    pub close_on_disconnect: bool,
}

/// Which auth rule the gate applies.
#[derive(Clone, Copy)]
enum GateAuth {
    Route,
    Ws(&'static str),
}

/// Result of the hardening gate for one request.
pub(crate) struct Gate {
    pub principal: String,
    pub principal_obj: Option<Principal>,
    pub client_ip: Option<std::net::IpAddr>,
    surface: &'static str,
    audit: bool,
    pub early: Option<Response>,
}

/// Explicit 429 with `Retry-After` (seconds) and `retry_after_ms`.
fn rate_limited(retry_after_ms: u64, scope: &str) -> Response {
    let mut resp = Response::json(
        429,
        &json!({
            "error": {
                "kind": "resource_exhausted",
                "message": format!("rate limit exceeded ({scope}); retry after {retry_after_ms} ms"),
                "retry_after_ms": retry_after_ms,
            }
        }),
    );
    resp.headers.push((
        "Retry-After".to_string(),
        retry_after_ms.div_ceil(1000).max(1).to_string(),
    ));
    resp
}

/// Session id segment of `/v1/sessions/{id}/...`, if present.
fn session_id_in_path(path: &str) -> Option<String> {
    let mut segs = path.split('/').filter(|s| !s.is_empty());
    match (segs.next(), segs.next(), segs.next()) {
        (Some("v1"), Some("sessions"), Some(id)) => Some(id.to_string()),
        _ => None,
    }
}

/// Admin surface (audit log, config reload): operator token or a
/// scoped token with an ADMIN ceiling only.
fn require_admin(principal: &Principal) -> JxResult<()> {
    if principal.is_operator() || principal.ceiling() == Permission::Admin {
        Ok(())
    } else {
        Err(JxError::permission_denied(
            "admin surface requires the operator token or a scoped token with an ADMIN ceiling",
        ))
    }
}

/// Owner/agent name validation lives in jx-core (shared with the
/// MCP dispatch crate); re-exported for existing callers.
pub use jx_core::validate_owner;

fn parse_session_id(id: &str) -> JxResult<SessionId> {
    SessionId::parse(id).ok_or_else(|| JxError::invalid_argument("invalid session id"))
}

fn required_str(body: &Value, field: &str) -> JxResult<String> {
    body.get(field)
        .and_then(Value::as_str)
        .map(str::to_string)
        .ok_or_else(|| JxError::invalid_argument(format!("missing string field `{field}`")))
}

/// Parse a locator object, mirroring the MCP tool's semantics.
fn parse_clip(body: &Value) -> JxResult<Option<BoundingBox>> {
    match body.get("clip") {
        None => Ok(None),
        Some(v) => {
            let num = |k: &str| {
                v.get(k)
                    .and_then(Value::as_f64)
                    .ok_or_else(|| JxError::invalid_argument(format!("clip.{k} must be a number")))
            };
            Ok(Some(BoundingBox {
                x: num("x")?,
                y: num("y")?,
                width: num("width")?,
                height: num("height")?,
            }))
        }
    }
}

pub fn parse_locator(body: &Value) -> JxResult<Locator> {
    parse_locator_key(body, "locator")
}

pub fn parse_locator_key(body: &Value, key: &str) -> JxResult<Locator> {
    let v = body
        .get(key)
        .ok_or_else(|| JxError::invalid_argument(format!("missing {key}")))?;
    let s = |k: &str| v.get(k).and_then(Value::as_str).map(str::to_string);
    let coordinates = v
        .get("coordinates")
        .and_then(Value::as_array)
        .and_then(|a| Some((a.first()?.as_f64()?, a.get(1)?.as_f64()?)));
    let loc = Locator {
        css: s("css"),
        xpath: s("xpath"),
        text: s("text"),
        role: s("role"),
        accessible_name: s("accessible_name"),
        label: s("label"),
        placeholder: s("placeholder"),
        test_id: s("test_id"),
        reference: s("ref"),
        coordinates,
        exact: v.get("exact").and_then(Value::as_bool),
        nth: v.get("nth").and_then(Value::as_u64).map(|n| n as usize),
    };
    if loc.field_count() == 0 {
        return Err(JxError::invalid_argument(
            "locator must set at least one field",
        ));
    }
    Ok(loc)
}

fn parse_files(body: &Value) -> JxResult<Vec<String>> {
    let arr = body
        .get("files")
        .and_then(Value::as_array)
        .ok_or_else(|| JxError::invalid_argument("missing files array"))?;
    let mut files = Vec::with_capacity(arr.len());
    for item in arr {
        files.push(
            item.as_str()
                .ok_or_else(|| JxError::invalid_argument("files entries must be strings"))?
                .to_string(),
        );
    }
    Ok(files)
}

/// Static assets that need no browser access.
///
/// Served directly so a browser navigating to the viewer cannot contend
/// with the request that is driving it.
pub fn static_response(req: &Request) -> Option<Response> {
    let path = req.path.trim_end_matches('/');
    if !matches!(path, "" | "/viewer") {
        return None;
    }
    Some(match req.method.as_str() {
        "GET" | "HEAD" => {
            let mut resp = Response::new(200, "text/html; charset=utf-8", VIEWER_HTML);
            // The viewer holds the API token; even with output encoding
            // fixed, deny it any external resource or framing.
            resp.headers.push((
                "Content-Security-Policy".to_string(),
                "default-src 'self'; script-src 'self' 'unsafe-inline';                  style-src 'self' 'unsafe-inline'; img-src 'self' blob:;                  connect-src 'self' ws: wss:; frame-ancestors 'none'"
                    .to_string(),
            ));
            resp.headers
                .push(("X-Content-Type-Options".to_string(), "nosniff".to_string()));
            resp
        }
        _ => method_not_allowed("GET"),
    })
}

fn method_not_allowed(allow: &str) -> Response {
    let mut r = Response::error(405, "method_not_allowed", format!("allowed: {allow}"));
    r.headers.push(("Allow".to_string(), allow.to_string()));
    r
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn locator_parsing() {
        let body = json!({"locator": {"css": "#a", "text": "Go"}});
        let loc = parse_locator(&body).unwrap();
        assert_eq!(loc.css.as_deref(), Some("#a"));
        assert_eq!(loc.text.as_deref(), Some("Go"));
        assert!(parse_locator(&json!({"locator": {}})).is_err());
        assert!(parse_locator(&json!({})).is_err());
    }

    #[test]
    fn constant_time_comparison() {
        assert!(constant_time_eq(b"secret", b"secret"));
        assert!(!constant_time_eq(b"secret", b"secreT"));
        assert!(!constant_time_eq(b"secret", b"secre"));
    }

    #[test]
    fn static_assets_are_recognized() {
        let get = |path: &str, method: &str| {
            let raw = format!("{method} {path} HTTP/1.1\r\nHost: x\r\n\r\n");
            let mut c = std::io::Cursor::new(raw.into_bytes());
            crate::http::Request::read(&mut c).unwrap().unwrap()
        };
        // Served without the browser lock.
        assert!(static_response(&get("/", "GET")).is_some());
        assert!(static_response(&get("/viewer", "GET")).is_some());
        // Everything else takes the normal route.
        assert!(static_response(&get("/v1/status", "GET")).is_none());
        assert!(static_response(&get("/health", "GET")).is_none());
        // Wrong method is rejected, not silently served.
        assert_eq!(static_response(&get("/", "POST")).unwrap().status, 405);
    }

    #[test]
    fn session_id_validation() {
        assert!(parse_session_id("ses_0123456789abcdef").is_ok());
        assert!(parse_session_id("").is_err());
    }
}
