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

/// Version reported by `/v1/status`.
pub const API_VERSION: &str = "1.0";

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
        let resp = match self.route(req) {
            Ok(r) => r,
            Err(e) => Response::from_jx(&e),
        };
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

        // Health is open; everything under /v1 requires the token.
        if segs.as_slice() == ["health"] {
            return match req.method.as_str() {
                "GET" => Ok(Response::json(
                    200,
                    &json!({"status": "ok", "version": API_VERSION}),
                )),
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
        self.authorize(req)?;

        let agent = req.header("x-agent").unwrap_or("api-client").to_string();
        let body = req.json()?;

        match segs.as_slice() {
            ["v1", "status"] => match req.method.as_str() {
                "GET" => Ok(Response::json(
                    200,
                    &json!({
                        "version": API_VERSION,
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
                    let handle = self.browser.new_session(&owner)?;
                    let info = handle.lock().unwrap().info();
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
                        let mut s = handle.lock().unwrap();
                        Ok(Response::json(200, &json!(s.info())))
                    }
                    "DELETE" => {
                        let sid = parse_session_id(id)?;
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
                let mut s = handle.lock().unwrap();
                s.active()?.goto(&url)?;
                Ok(Response::json(200, &json!({"url": url})))
            }

            ["v1", "sessions", id, "back"] => {
                let handle = self.session(id, Operation::Navigate, &agent)?;
                let mut s = handle.lock().unwrap();
                s.active()?.back()?;
                Ok(Response::json(200, &json!({"ok": true})))
            }

            ["v1", "sessions", id, "forward"] => {
                let handle = self.session(id, Operation::Navigate, &agent)?;
                let mut s = handle.lock().unwrap();
                s.active()?.forward()?;
                Ok(Response::json(200, &json!({"ok": true})))
            }

            ["v1", "sessions", id, "reload"] => {
                let handle = self.session(id, Operation::Navigate, &agent)?;
                let mut s = handle.lock().unwrap();
                s.active()?.reload()?;
                Ok(Response::json(200, &json!({"ok": true})))
            }

            ["v1", "sessions", id, "url"] => {
                let handle = self.session(id, Operation::GetStatus, &agent)?;
                let mut s = handle.lock().unwrap();
                let url = s.active()?.url()?;
                Ok(Response::json(200, &json!({"url": url})))
            }

            ["v1", "sessions", id, "title"] => {
                let handle = self.session(id, Operation::GetStatus, &agent)?;
                let mut s = handle.lock().unwrap();
                let title = s.active()?.title()?;
                Ok(Response::json(200, &json!({"title": title})))
            }

            ["v1", "sessions", id, "text"] => {
                let handle = self.session(id, Operation::GetText, &agent)?;
                let mut s = handle.lock().unwrap();
                let text = s.active()?.text()?;
                Ok(Response::json(200, &json!({"text": text})))
            }

            ["v1", "sessions", id, "dom"] => {
                let selector = req.query("selector");
                let handle = self.session(id, Operation::GetDom, &agent)?;
                let mut s = handle.lock().unwrap();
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
                let mut s = handle.lock().unwrap();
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
                let mut s = handle.lock().unwrap();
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
                let mut s = handle.lock().unwrap();
                let elements = s.active()?.get_interactive_elements(&query)?;
                Ok(Response::json(200, &json!(elements)))
            }

            ["v1", "sessions", id, "links"] => {
                let handle = self.session(id, Operation::GetDom, &agent)?;
                let mut s = handle.lock().unwrap();
                let links = s.active()?.get_links()?;
                Ok(Response::json(200, &json!(links)))
            }

            ["v1", "sessions", id, "forms"] => {
                let handle = self.session(id, Operation::GetDom, &agent)?;
                let mut s = handle.lock().unwrap();
                let forms = s.active()?.get_forms()?;
                Ok(Response::json(200, &json!(forms)))
            }

            ["v1", "sessions", id, "tabs"] => match req.method.as_str() {
                "GET" => {
                    let handle = self.session(id, Operation::GetStatus, &agent)?;
                    let mut s = handle.lock().unwrap();
                    Ok(Response::json(200, &json!(s.info().tabs)))
                }
                _ => Ok(method_not_allowed("GET")),
            },

            ["v1", "sessions", id, "click"] => {
                let loc = parse_locator(&body)?;
                let handle = self.session(id, Operation::Click, &agent)?;
                let mut s = handle.lock().unwrap();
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
                let mut s = handle.lock().unwrap();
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
                let mut s = handle.lock().unwrap();
                let outcome = s.active()?.type_text(&loc, &text)?;
                Ok(Response::json(
                    200,
                    &json!({ "element": outcome.element, "strategy": outcome.strategy }),
                ))
            }

            ["v1", "sessions", id, "press"] => {
                let key = required_str(&body, "key")?;
                let handle = self.session(id, Operation::Press, &agent)?;
                let mut s = handle.lock().unwrap();
                s.active()?.press(&key)?;
                Ok(Response::json(200, &json!({"ok": true})))
            }

            ["v1", "sessions", id, "scroll"] => {
                let selector = body.get("selector").and_then(Value::as_str);
                let dx = body.get("dx").and_then(Value::as_f64).unwrap_or(0.0);
                let dy = body.get("dy").and_then(Value::as_f64).unwrap_or(0.0);
                let handle = self.session(id, Operation::Scroll, &agent)?;
                let mut s = handle.lock().unwrap();
                s.active()?.scroll(selector, dx, dy)?;
                Ok(Response::json(200, &json!({"ok": true})))
            }

            ["v1", "sessions", id, "select"] => {
                let loc = parse_locator(&body)?;
                let value = required_str(&body, "value")?;
                let handle = self.session(id, Operation::SelectOption, &agent)?;
                let mut s = handle.lock().unwrap();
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
                let mut s = handle.lock().unwrap();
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
                let mut s = handle.lock().unwrap();
                let events = s.active()?.network_events();
                Ok(Response::json(200, &json!(events)))
            }

            ["v1", "sessions", id, "console"] => {
                let handle = self.session(id, Operation::GetStatus, &agent)?;
                let mut s = handle.lock().unwrap();
                let logs = s.active()?.console_logs();
                Ok(Response::json(200, &json!(logs)))
            }

            _ => Ok(Response::error(404, "not_found", "no such route")),
        }
    }

    /// Check the bearer token, if one is configured.
    pub(crate) fn authorize(&self, req: &Request) -> JxResult<()> {
        let Some(expected) = &self.token else {
            return Ok(());
        };
        // Header first; a query parameter is accepted for browser clients,
        // which cannot set headers on a WebSocket handshake.
        let query_token = req.query("token");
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
        let mut s = handle.lock().unwrap();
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
        let mut s = handle.lock().unwrap();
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
        let mut s = handle.lock().unwrap();
        s.active()?.stop_screencast()
    }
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
        "GET" | "HEAD" => Response::new(200, "text/html; charset=utf-8", VIEWER_HTML),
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
