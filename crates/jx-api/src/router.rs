//! REST routing over the [`Browser`] session API.
//!
//! Every route maps to one browser operation. The service is synchronous
//! with no async runtime, matching the rest of the engine; concurrency comes
//! from a thread per connection and the browser manager's per-session locks,
//! so requests against different sessions run in parallel.

use crate::events::EventBus;
use crate::http::{Request, Response};
use jx_core::{
    ElementType, InteractiveQuery, JxError, JxResult, Locator, ScreenshotOptions, SessionId,
};
use jx_permission::guard::Operation;
use jx_session::browser::Browser;
use jx_session::SessionHandle;
use serde_json::{json, Value};
use std::time::Instant;

/// The built-in live viewer, served at `/`.
pub const VIEWER_HTML: &str = include_str!("viewer.html");

/// API contract version reported by `/v1/status` as `api_version`.
pub const API_VERSION: &str = "1.0";
/// Binary/crate version reported as `version`.
pub const VERSION: &str = env!("CARGO_PKG_VERSION");

/// The API application: one browser plus auth and events.
pub struct Api {
    browser: Browser,
    /// Required bearer token; `None` disables auth (loopback dev only).
    token: Option<String>,
    events: EventBus,
    started: Instant,
}

impl Api {
    pub fn new(browser: Browser, token: Option<String>) -> Self {
        Self {
            browser,
            token,
            events: EventBus::new(),
            started: Instant::now(),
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
    pub fn handle(&self, req: &Request) -> Response {
        let started = Instant::now();
        // A panic in one request must not kill the connection thread or
        // poison shared state for everyone else.
        let resp = match std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| self.route(req)))
        {
            Ok(Ok(r)) => r,
            Ok(Err(e)) => Response::from_jx(&e),
            Err(_) => {
                jx_core::log::error(
                    "jx-api",
                    &format!("panic handling {} {}", req.method, req.path),
                );
                Response::error(500, "internal", "internal error")
            }
        };
        if req.path.starts_with("/v1/") {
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

        if segs.first() != Some(&"v1") {
            return Ok(Response::error(404, "not_found", "no such route"));
        }
        self.check_host_origin(req)?;
        self.authorize(req)?;

        let agent = req.header("x-agent").unwrap_or("api-client").to_string();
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

            ["v1", "sessions"] => match req.method.as_str() {
                "GET" => Ok(Response::json(200, &json!(self.browser.list()))),
                "POST" => {
                    let owner = body
                        .get("owner")
                        .and_then(Value::as_str)
                        .unwrap_or(&agent)
                        .to_string();
                    validate_owner(&owner)?;
                    let handle = self.browser.new_session(&owner)?;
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

            ["v1", "sessions", id, "text"] => {
                let handle = self.session(id, Operation::GetText, &agent)?;
                let mut s = handle.lock().unwrap_or_else(|e| e.into_inner());
                let text = s.active()?.text()?;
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
                let handle = self.session(id, Operation::GetCompactPage, &agent)?;
                let mut s = handle.lock().unwrap_or_else(|e| e.into_inner());
                let page = s.active()?.get_compact_page(&opts)?;
                let rendered = if markdown {
                    jx_compress::to_markdown(&page)
                } else {
                    jx_compress::to_json(&page)
                };
                Ok(Response::json(
                    200,
                    &json!({
                        "format": if markdown { "markdown" } else { "json" },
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

            ["v1", "sessions", id, "elements"] => {
                let query = InteractiveQuery {
                    element_type: req.query("element_type").map(|t| ElementType::parse(&t)),
                    text: req.query("text"),
                    visible_only: req.query("visible_only").as_deref() == Some("true"),
                    limit: req.query("limit").and_then(|v| v.parse().ok()),
                };
                let handle = self.session(id, Operation::GetInteractiveElements, &agent)?;
                let mut s = handle.lock().unwrap_or_else(|e| e.into_inner());
                let elements = s.active()?.get_interactive_elements(&query)?;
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

            ["v1", "sessions", id, "tabs"] => match req.method.as_str() {
                "GET" => {
                    let handle = self.session(id, Operation::GetStatus, &agent)?;
                    let mut s = handle.lock().unwrap_or_else(|e| e.into_inner());
                    Ok(Response::json(200, &json!(s.info().tabs)))
                }
                _ => Ok(method_not_allowed("GET")),
            },

            ["v1", "sessions", id, "click"] => {
                let loc = parse_locator(&body)?;
                let handle = self.session(id, Operation::Click, &agent)?;
                let mut s = handle.lock().unwrap_or_else(|e| e.into_inner());
                let outcome = s.active()?.click(&loc)?;
                Ok(Response::json(
                    200,
                    &json!({ "element": outcome.element, "strategy": outcome.strategy }),
                ))
            }

            ["v1", "sessions", id, "fill"] => {
                let loc = parse_locator(&body)?;
                let text = required_str(&body, "text")?;
                let handle = self.session(id, Operation::Fill, &agent)?;
                let mut s = handle.lock().unwrap_or_else(|e| e.into_inner());
                let outcome = s.active()?.fill(&loc, &text)?;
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

            ["v1", "sessions", id, "screenshot"] => {
                let opts = ScreenshotOptions {
                    full_page: body
                        .get("full_page")
                        .and_then(Value::as_bool)
                        .unwrap_or(false),
                    element: body
                        .get("element")
                        .and_then(Value::as_str)
                        .map(str::to_string),
                    ..Default::default()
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

            ["v1", "sessions", id, "network"] => {
                let handle = self.session(id, Operation::GetNetworkLogs, &agent)?;
                let mut s = handle.lock().unwrap_or_else(|e| e.into_inner());
                let events = s.active()?.network_events();
                Ok(Response::json(200, &json!(events)))
            }

            ["v1", "sessions", id, "console"] => {
                let handle = self.session(id, Operation::GetStatus, &agent)?;
                let mut s = handle.lock().unwrap_or_else(|e| e.into_inner());
                let logs = s.active()?.console_logs();
                Ok(Response::json(200, &json!(logs)))
            }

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
    fn check_host_origin(&self, req: &Request) -> JxResult<()> {
        let host = req.header("host").unwrap_or("");
        let host_name = host
            .rsplit_once(':')
            .filter(|(_, p)| p.chars().all(|c| c.is_ascii_digit()))
            .map(|(h, _)| h)
            .unwrap_or(host)
            .trim_matches(['[', ']'])
            .to_ascii_lowercase();
        if self.token.is_none() {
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

    pub(crate) fn authorize(&self, req: &Request) -> JxResult<()> {
        let Some(expected) = &self.token else {
            return Ok(());
        };
        // Header first. A query parameter is accepted only on WebSocket
        // upgrades (browser clients cannot set headers there); on plain
        // HTTP routes it would leak the token into logs and history.
        let query_token = if req.is_websocket_upgrade() {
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
            Some(t) if constant_time_eq(t.as_bytes(), expected.as_bytes()) => Ok(()),
            Some(_) => Err(JxError::permission_denied("invalid API token")),
            None => Err(JxError::permission_denied(
                "missing Authorization: Bearer <token>",
            )),
        }
    }

    pub(crate) fn session(&self, id: &str, op: Operation, agent: &str) -> JxResult<SessionHandle> {
        let sid = parse_session_id(id)?;
        self.browser.get(&sid, agent, op)
    }

    /// Start a live screencast for a session's active page.
    pub(crate) fn start_screencast(
        &self,
        id: &str,
        agent: &str,
        format: &str,
        quality: u8,
        max_width: u32,
        max_height: u32,
    ) -> JxResult<()> {
        let handle = self.session(id, Operation::Screenshot, agent)?;
        let mut s = handle.lock().unwrap_or_else(|e| e.into_inner());
        s.active()?
            .start_screencast(format, quality, max_width, max_height, 1)
    }

    /// Wait for the next frame and acknowledge it so more arrive.
    pub(crate) fn next_screencast_frame(
        &self,
        id: &str,
        agent: &str,
        timeout: std::time::Duration,
    ) -> JxResult<Option<jx_session::page::ScreencastFrame>> {
        let handle = self.session(id, Operation::Screenshot, agent)?;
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
    pub(crate) fn stop_screencast(&self, id: &str, agent: &str) -> JxResult<()> {
        let handle = self.session(id, Operation::Screenshot, agent)?;
        let mut s = handle.lock().unwrap_or_else(|e| e.into_inner());
        s.active()?.stop_screencast()
    }
}

/// Owner/agent names end up in listings and the viewer; keep them to a
/// boring charset and length so they can never carry markup or log
/// injection, whatever the client sends.
pub fn validate_owner(owner: &str) -> JxResult<()> {
    if owner.is_empty()
        || owner.len() > 64
        || !owner
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-' | '@'))
    {
        return Err(JxError::invalid_argument(
            "owner must be 1-64 chars of [A-Za-z0-9._@-]",
        ));
    }
    Ok(())
}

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
pub fn parse_locator(body: &Value) -> JxResult<Locator> {
    let v = body
        .get("locator")
        .ok_or_else(|| JxError::invalid_argument("missing locator"))?;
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
    };
    if loc.field_count() == 0 {
        return Err(JxError::invalid_argument(
            "locator must set at least one field",
        ));
    }
    Ok(loc)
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

/// Compare in time independent of where the strings differ.
fn constant_time_eq(a: &[u8], b: &[u8]) -> bool {
    if a.len() != b.len() {
        return false;
    }
    let mut diff = 0u8;
    for (x, y) in a.iter().zip(b) {
        diff |= x ^ y;
    }
    diff == 0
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
