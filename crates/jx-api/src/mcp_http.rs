//! Remote MCP: the Streamable HTTP transport at `/mcp`
//! (MCP revision 2025-06-18, the revision the stdio server speaks).
//!
//! One endpoint, three methods:
//!
//! - `POST /mcp` — one JSON-RPC request, notification or response
//!   per POST (batching was removed in 2025-06-18 and is refused).
//!   Requests answer `application/json`, or a single-event
//!   `text/event-stream` when the client accepts only SSE.
//!   Notifications and responses answer `202` with no body.
//! - `GET /mcp` — `405`: this server never initiates messages, so
//!   it offers no standalone SSE stream (the spec allows refusing).
//! - `DELETE /mcp` — terminate the MCP session (`204`).
//!
//! `initialize` issues an `Mcp-Session-Id`; every later request must
//! carry it, bound to the authenticated principal that created it.
//! Sessions are bounded in count and idle TTL; an unknown or
//! expired id answers `404`, telling the client to re-initialize.
//!
//! Auth is exactly the REST model, enforced by the hardening gate
//! before routing (bearer operator/scoped tokens, per-principal and
//! per-IP rate limits, failed-auth brake, Origin/Host validation,
//! audit): a scoped token over remote MCP has precisely its REST
//! privileges, because dispatch is the shared `jx-mcp` path with
//! the principal attached. Unauthenticated access exists only in
//! the existing no-token loopback mode.

use crate::http::{Request, Response};
use crate::router::Api;
use jx_core::{JxError, JxResult};
use serde_json::{json, Value};
use std::collections::HashMap;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

/// Header carrying the MCP session id (spec spelling; HTTP header
/// names are case-insensitive and our parser lowercases them).
pub const SESSION_HEADER: &str = "mcp-session-id";
/// Header carrying the negotiated protocol version after initialize.
pub const VERSION_HEADER: &str = "mcp-protocol-version";
/// Protocol versions accepted in [`VERSION_HEADER`]. The server
/// negotiates [`jx_mcp::PROTOCOL_VERSION`]; the previous revision
/// is accepted in the header because its message shapes for the
/// methods we implement are identical (batching aside, which is
/// refused under both).
const ACCEPTED_VERSIONS: [&str; 2] = [jx_mcp::PROTOCOL_VERSION, "2025-03-26"];
/// Hard cap on live MCP sessions (one registry entry each; browser
/// sessions created through tools have their own caps/quotas).
const MAX_MCP_SESSIONS: usize = 256;
/// Idle MCP sessions expire after this long; the next request with
/// that id answers 404 and the client re-initializes. Browser
/// sessions are unaffected (they belong to the principal, with
/// their own TTL/idle rules).
const MCP_SESSION_IDLE_TTL: Duration = Duration::from_secs(1800);

/// One remote MCP session: the principal that initialized it and
/// whether `notifications/initialized` has arrived.
pub(crate) struct McpHttpSession {
    principal: String,
    initialized: bool,
    last_seen: Instant,
}

pub(crate) type McpSessions = std::sync::Mutex<HashMap<String, McpHttpSession>>;

fn rpc_error(status: u16, id: Value, code: i64, message: impl Into<String>) -> Response {
    Response::json(
        status,
        &json!({
            "jsonrpc": "2.0",
            "id": id,
            "error": { "code": code, "message": message.into() },
        }),
    )
}

/// Unguessable session id: 128 bits from the OS RNG where available
/// (the spec recommends cryptographically secure ids), else a
/// SHA-256 mix of time/pid/counter. Visible ASCII, per spec.
fn new_session_id() -> String {
    let mut bytes = [0u8; 16];
    if let Ok(mut f) = std::fs::File::open("/dev/urandom") {
        use std::io::Read;
        if f.read_exact(&mut bytes).is_ok() {
            return bytes.iter().map(|b| format!("{b:02x}")).collect();
        }
    }
    static COUNTER: AtomicU64 = AtomicU64::new(0);
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    let seed = format!(
        "{nanos}-{}-{}",
        std::process::id(),
        COUNTER.fetch_add(1, Ordering::Relaxed)
    );
    jx_core::hash::sha256_hex(seed.as_bytes())[..32].to_string()
}

/// What the client's `Accept` header allows us to answer with.
struct Accept {
    json: bool,
    sse: bool,
}

fn parse_accept(req: &Request) -> Accept {
    let Some(header) = req.header("accept") else {
        // No Accept header: any media type is acceptable.
        return Accept {
            json: true,
            sse: true,
        };
    };
    let mut accept = Accept {
        json: false,
        sse: false,
    };
    for range in header.split(',') {
        let media = range.split(';').next().unwrap_or("").trim();
        match media {
            "application/json" | "application/*" | "*/*" => accept.json = true,
            "text/event-stream" | "text/*" => accept.sse = true,
            _ => {}
        }
        if media == "*/*" {
            accept.sse = true;
        }
    }
    accept
}

impl Api {
    /// `POST|GET|DELETE /mcp`. The hardening gate has already
    /// authenticated, rate-limited and origin-checked the request;
    /// routing re-checks auth as the authority (cheap), like REST.
    pub(crate) fn mcp_http(&self, req: &Request) -> JxResult<Response> {
        if !self.browser.live_auth().mcp_http_enabled() {
            return Ok(Response::error(
                404,
                "not_found",
                "remote MCP is disabled (mcp_http_enabled=false in config)",
            ));
        }
        self.check_host_origin(req)?;
        let principal = match self.authorize(req) {
            Ok(p) => p,
            Err(e) => return Ok(unauthorized(&e)),
        };
        match req.method.as_str() {
            "POST" => Ok(self.mcp_post(req, principal)),
            "DELETE" => Ok(self.mcp_delete(req, &principal)),
            "GET" => {
                let mut resp = rpc_error(
                    405,
                    Value::Null,
                    -32601,
                    "this server offers no standalone SSE stream; POST JSON-RPC messages to /mcp",
                );
                resp.headers
                    .push(("Allow".to_string(), "POST, DELETE".to_string()));
                Ok(resp)
            }
            _ => {
                let mut resp = rpc_error(405, Value::Null, -32601, "method not allowed");
                resp.headers
                    .push(("Allow".to_string(), "POST, DELETE".to_string()));
                Ok(resp)
            }
        }
    }

    fn mcp_delete(&self, req: &Request, principal: &jx_core::Principal) -> Response {
        let Some(id) = req.header(SESSION_HEADER) else {
            return rpc_error(400, Value::Null, -32600, "missing Mcp-Session-Id header");
        };
        let mut sessions = self.mcp_sessions.lock().unwrap_or_else(|e| e.into_inner());
        match sessions.get(id) {
            // Bound to its principal: another principal's session id
            // is indistinguishable from an unknown one.
            Some(s) if s.principal == principal.name() => {
                sessions.remove(id);
                Response::new(204, "application/json", Vec::new())
            }
            _ => rpc_error(
                404,
                Value::Null,
                -32000,
                "unknown or expired MCP session; re-initialize",
            ),
        }
    }

    fn mcp_post(&self, req: &Request, principal: jx_core::Principal) -> Response {
        // Content-Type must be JSON (parameters like charset allowed).
        let content_type = req.header("content-type").unwrap_or("");
        let media = content_type.split(';').next().unwrap_or("").trim();
        if !media.eq_ignore_ascii_case("application/json") {
            return rpc_error(
                415,
                Value::Null,
                -32600,
                "Content-Type must be application/json",
            );
        }
        let accept = parse_accept(req);
        if !accept.json && !accept.sse {
            return rpc_error(
                406,
                Value::Null,
                -32600,
                "Accept must include application/json and/or text/event-stream",
            );
        }
        if let Some(version) = req.header(VERSION_HEADER) {
            if !ACCEPTED_VERSIONS.contains(&version.trim()) {
                return rpc_error(
                    400,
                    Value::Null,
                    -32600,
                    format!(
                        "unsupported MCP-Protocol-Version {version:?}; supported: {}",
                        ACCEPTED_VERSIONS.join(", ")
                    ),
                );
            }
        }
        let msg: Value = match serde_json::from_slice(&req.body) {
            Ok(v) => v,
            Err(e) => {
                return rpc_error(400, Value::Null, -32700, format!("parse error: {e}"));
            }
        };
        if msg.is_array() {
            return rpc_error(
                400,
                Value::Null,
                -32600,
                "JSON-RPC batching was removed in MCP 2025-06-18; send a single message",
            );
        }
        let Some(obj) = msg.as_object() else {
            return rpc_error(400, Value::Null, -32600, "expected a JSON-RPC object");
        };
        if obj.get("jsonrpc").and_then(Value::as_str) != Some("2.0") {
            return rpc_error(
                400,
                obj.get("id").cloned().unwrap_or(Value::Null),
                -32600,
                "jsonrpc must be \"2.0\"",
            );
        }
        let method = obj.get("method").and_then(Value::as_str);
        let id = obj.get("id").cloned();
        let caller = jx_mcp::Caller::remote(principal.clone());

        // initialize opens a session; it is the one request that
        // must not require an existing session id.
        if method == Some("initialize") {
            let Some(id) = id else {
                return rpc_error(400, Value::Null, -32600, "initialize requires an id");
            };
            let session_id = match self.open_mcp_session(principal.name()) {
                Ok(id) => id,
                Err(resp) => return resp,
            };
            let reply = jx_mcp::handle_message(&self.browser, &caller, &msg)
                .unwrap_or_else(|| json!({ "jsonrpc": "2.0", "id": id, "result": {} }));
            let mut resp = self.mcp_reply(&accept, &reply);
            resp.headers
                .push(("Mcp-Session-Id".to_string(), session_id));
            return resp;
        }

        // Everything else rides an existing session bound to this
        // principal.
        let Some(session_id) = req.header(SESSION_HEADER) else {
            return rpc_error(
                400,
                id.unwrap_or(Value::Null),
                -32600,
                "missing Mcp-Session-Id header; initialize first",
            );
        };
        let initialized = {
            let mut sessions = self.mcp_sessions.lock().unwrap_or_else(|e| e.into_inner());
            prune_expired(&mut sessions);
            match sessions.get_mut(session_id) {
                Some(s) if s.principal == principal.name() => {
                    s.last_seen = Instant::now();
                    if method == Some("notifications/initialized") {
                        s.initialized = true;
                    }
                    s.initialized
                }
                _ => {
                    return rpc_error(
                        404,
                        id.unwrap_or(Value::Null),
                        -32000,
                        "unknown or expired MCP session; re-initialize",
                    );
                }
            }
        };

        // Notifications and responses are acknowledged, never answered.
        if id.is_none() {
            return Response::new(202, "application/json", Vec::new());
        }
        let Some(method) = method else {
            // A response to a server-initiated request. We never
            // send any, but acknowledging is the spec behavior.
            return Response::new(202, "application/json", Vec::new());
        };
        if !initialized && method != "ping" {
            return rpc_error(
                400,
                id.unwrap_or(Value::Null),
                -32600,
                "session not initialized: send notifications/initialized after initialize",
            );
        }
        match jx_mcp::handle_message(&self.browser, &caller, &msg) {
            Some(reply) => self.mcp_reply(&accept, &reply),
            None => Response::new(202, "application/json", Vec::new()),
        }
    }

    fn open_mcp_session(&self, principal: &str) -> Result<String, Response> {
        let mut sessions = self.mcp_sessions.lock().unwrap_or_else(|e| e.into_inner());
        prune_expired(&mut sessions);
        if sessions.len() >= MAX_MCP_SESSIONS {
            return Err(rpc_error(
                503,
                Value::Null,
                -32000,
                format!(
                    "too many MCP sessions (max {MAX_MCP_SESSIONS}); DELETE one or wait for expiry"
                ),
            ));
        }
        let id = new_session_id();
        sessions.insert(
            id.clone(),
            McpHttpSession {
                principal: principal.to_string(),
                initialized: false,
                last_seen: Instant::now(),
            },
        );
        Ok(id)
    }

    /// Answer a JSON-RPC reply as JSON, or as a single SSE event
    /// when the client accepts only `text/event-stream`.
    fn mcp_reply(&self, accept: &Accept, reply: &Value) -> Response {
        if accept.sse && !accept.json {
            Response::new(
                200,
                "text/event-stream",
                format!("event: message\ndata: {reply}\n\n"),
            )
        } else {
            Response::json(200, reply)
        }
    }
}

fn prune_expired(sessions: &mut HashMap<String, McpHttpSession>) {
    let now = Instant::now();
    sessions.retain(|_, s| now.duration_since(s.last_seen) < MCP_SESSION_IDLE_TTL);
}

/// 401 with the bearer challenge, for MCP clients that key their
/// auth flow off it (REST keeps its historical 403).
pub(crate) fn unauthorized(err: &JxError) -> Response {
    let mut resp = Response::error(401, "permission_denied", err.to_string());
    resp.headers.push((
        "WWW-Authenticate".to_string(),
        "Bearer realm=\"jx-browser\"".to_string(),
    ));
    resp
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn session_ids_are_unguessable_shaped() {
        let a = new_session_id();
        let b = new_session_id();
        assert_ne!(a, b);
        assert_eq!(a.len(), 32);
        assert!(a.chars().all(|c| c.is_ascii_hexdigit()));
    }

    #[test]
    fn accept_parsing() {
        let req = |accept: Option<&str>| {
            let mut headers = std::collections::BTreeMap::new();
            if let Some(a) = accept {
                headers.insert("accept".to_string(), a.to_string());
            }
            Request {
                method: "POST".into(),
                path: "/mcp".into(),
                query_string: String::new(),
                headers,
                body: Vec::new(),
                remote: None,
            }
        };
        let both = parse_accept(&req(Some("application/json, text/event-stream")));
        assert!(both.json && both.sse);
        let sse = parse_accept(&req(Some("text/event-stream")));
        assert!(!sse.json && sse.sse);
        let none = parse_accept(&req(Some("text/html")));
        assert!(!none.json && !none.sse);
        let absent = parse_accept(&req(None));
        assert!(absent.json && absent.sse);
        let star = parse_accept(&req(Some("*/*")));
        assert!(star.json && star.sse);
    }
}
