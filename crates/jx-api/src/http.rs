//! A minimal, dependency-free HTTP/1.1 server-side codec.
//!
//! Only what an agent-facing JSON API needs: request line, headers, a bounded
//! body, and simple responses. Connections are handled one request at a time by
//! the caller; keep-alive is supported by looping on the same stream.

use jx_core::{JxError, JxResult};
use serde_json::Value;
use std::collections::BTreeMap;
use std::io::{BufRead, Write};

/// Largest request body accepted. Agent calls carry small JSON documents.
pub const MAX_BODY: usize = 8 * 1024 * 1024;
/// Largest request/header line. Without a cap, one connection can stream
/// an unbounded "header" and grow memory until the process dies.
pub const MAX_LINE: usize = 8 * 1024;
/// Largest total header block (all lines) and header count, counted on
/// raw lines — duplicate names count too, so repeating one header cannot
/// loop forever past a map-size check.
pub const MAX_HEADERS_BYTES: usize = 64 * 1024;
pub const MAX_HEADERS: usize = 100;

/// Read one line with a hard length cap. Returns bytes read (0 = EOF).
/// The line is appended to `out` (cleared first by the caller).
fn read_line_bounded(stream: &mut impl BufRead, out: &mut String) -> JxResult<usize> {
    let mut buf = Vec::new();
    loop {
        let available = stream
            .fill_buf()
            .map_err(|e| JxError::internal(format!("read line: {e}")))?;
        if available.is_empty() {
            break; // EOF
        }
        let (chunk, consumed, done) = match available.iter().position(|&b| b == b'\n') {
            Some(i) => (&available[..=i], i + 1, true),
            None => (available, available.len(), false),
        };
        if buf.len() + chunk.len() > MAX_LINE {
            return Err(JxError::invalid_argument(format!(
                "HTTP line too long (max {MAX_LINE} bytes)"
            )));
        }
        buf.extend_from_slice(chunk);
        stream.consume(consumed);
        if done {
            break;
        }
    }
    let n = buf.len();
    *out = String::from_utf8_lossy(&buf).into_owned();
    Ok(n)
}

/// One parsed HTTP request.
#[derive(Debug, Clone)]
pub struct Request {
    pub method: String,
    /// Path with the query string removed.
    pub path: String,
    /// Raw query string (without `?`), if any.
    pub query_string: String,
    /// Header map with lowercased names.
    pub headers: BTreeMap<String, String>,
    pub body: Vec<u8>,
    /// Direct TCP peer, set by the server after parsing (never from
    /// headers). Forwarded headers are only believed from trusted
    /// proxies; see `jx_core::hardening::client_ip`.
    pub remote: Option<std::net::SocketAddr>,
}

impl Request {
    /// Read one request from `stream`. Returns `Ok(None)` on a clean EOF.
    pub fn read(stream: &mut impl BufRead) -> JxResult<Option<Request>> {
        let mut line = String::new();
        loop {
            line.clear();
            let n = read_line_bounded(stream, &mut line)?;
            if n == 0 {
                return Ok(None);
            }
            // Tolerate leading empty lines between pipelined requests.
            if line.trim().is_empty() {
                continue;
            }
            break;
        }
        let mut parts = line.split_whitespace();
        let method = parts.next().unwrap_or_default().to_uppercase();
        let target = parts.next().unwrap_or("/").to_string();
        let version = parts.next().unwrap_or("HTTP/1.1");
        if !version.starts_with("HTTP/") || method.is_empty() {
            return Err(JxError::invalid_argument("malformed HTTP request line"));
        }
        let (path, query_string) = match target.split_once('?') {
            Some((p, q)) => (p.to_string(), q.to_string()),
            None => (target, String::new()),
        };

        let mut headers = BTreeMap::new();
        let mut header_lines = 0usize;
        let mut header_bytes = 0usize;
        loop {
            let mut h = String::new();
            let n = read_line_bounded(stream, &mut h)?;
            if n == 0 {
                return Err(JxError::invalid_argument("truncated HTTP headers"));
            }
            header_lines += 1;
            header_bytes += n;
            if header_lines > MAX_HEADERS || header_bytes > MAX_HEADERS_BYTES {
                return Err(JxError::invalid_argument("too many HTTP headers"));
            }
            let h = h.trim_end();
            if h.is_empty() {
                break;
            }
            let (name, value) = h
                .split_once(':')
                .ok_or_else(|| JxError::invalid_argument(format!("malformed header: {h}")))?;
            let name = name.trim().to_ascii_lowercase();
            // Duplicate Content-Length / any Transfer-Encoding is a
            // request-smuggling surface behind proxies; reject both
            // instead of guessing at framing.
            if name == "transfer-encoding" {
                return Err(JxError::invalid_argument(
                    "Transfer-Encoding is not supported; send Content-Length",
                ));
            }
            if name == "content-length" && headers.contains_key(&name) {
                return Err(JxError::invalid_argument("duplicate Content-Length"));
            }
            headers.insert(name, value.trim().to_string());
        }

        let len = headers
            .get("content-length")
            .map(|v| {
                v.parse::<usize>()
                    .map_err(|_| JxError::invalid_argument("invalid Content-Length"))
            })
            .transpose()?
            .unwrap_or(0);
        if len > MAX_BODY {
            return Err(JxError::invalid_argument(format!(
                "request body too large: {len} bytes (max {MAX_BODY})"
            )));
        }
        let mut body = vec![0u8; len];
        if len > 0 {
            stream
                .read_exact(&mut body)
                .map_err(|e| JxError::internal(format!("read body: {e}")))?;
        }
        Ok(Some(Request {
            method,
            path,
            query_string,
            headers,
            body,
            remote: None,
        }))
    }

    /// A single header value, case-insensitively.
    pub fn header(&self, name: &str) -> Option<&str> {
        self.headers
            .get(&name.to_ascii_lowercase())
            .map(String::as_str)
    }

    /// A query-string parameter, if present.
    pub fn query(&self, name: &str) -> Option<String> {
        if self.query_string.is_empty() {
            return None;
        }
        self.query_string.split('&').find_map(|pair| {
            let (k, v) = pair.split_once('=').unwrap_or((pair, ""));
            if percent_decode(k) == name {
                Some(percent_decode(v))
            } else {
                None
            }
        })
    }

    /// Parse the body as a JSON object (an empty body is `{}`).
    pub fn json(&self) -> JxResult<Value> {
        if self.body.is_empty() {
            return Ok(Value::Object(Default::default()));
        }
        let text = std::str::from_utf8(&self.body)
            .map_err(|_| JxError::invalid_argument("request body is not UTF-8"))?;
        serde_json::from_str(text)
            .map_err(|e| JxError::invalid_argument(format!("invalid JSON body: {e}")))
    }

    /// Whether the client asked to keep the connection open.
    pub fn keep_alive(&self) -> bool {
        match self.header("connection") {
            Some(v) if v.eq_ignore_ascii_case("close") => false,
            Some(v) if v.eq_ignore_ascii_case("keep-alive") => true,
            _ => true, // HTTP/1.1 default
        }
    }

    /// Whether this request is a WebSocket upgrade.
    pub fn is_websocket_upgrade(&self) -> bool {
        self.header("upgrade")
            .is_some_and(|v| v.eq_ignore_ascii_case("websocket"))
    }
}

/// One HTTP response.
#[derive(Debug, Clone)]
pub struct Response {
    pub status: u16,
    pub content_type: &'static str,
    pub body: Vec<u8>,
    /// Extra headers (name, value).
    pub headers: Vec<(String, String)>,
}

impl Response {
    pub fn new(status: u16, content_type: &'static str, body: impl Into<Vec<u8>>) -> Self {
        Self {
            status,
            content_type,
            body: body.into(),
            headers: Vec::new(),
        }
    }

    pub fn json(status: u16, value: &Value) -> Self {
        Self::new(status, "application/json", value.to_string())
    }

    pub fn text(status: u16, body: impl Into<String>) -> Self {
        Self::new(status, "text/plain; charset=utf-8", body.into())
    }

    /// A structured error body: `{ "error": { "kind", "message" } }`.
    pub fn error(status: u16, kind: &str, message: impl Into<String>) -> Self {
        Self::json(
            status,
            &serde_json::json!({ "error": { "kind": kind, "message": message.into() } }),
        )
    }

    /// Map an engine error to a response with the right status code.
    pub fn from_jx(err: &JxError) -> Self {
        let status = match err.kind {
            jx_core::ErrorKind::InvalidArgument => 400,
            jx_core::ErrorKind::NotFound | jx_core::ErrorKind::ElementNotFound => 404,
            jx_core::ErrorKind::AmbiguousLocator | jx_core::ErrorKind::Conflict => 409,
            jx_core::ErrorKind::PermissionDenied => 403,
            jx_core::ErrorKind::Timeout => 504,
            jx_core::ErrorKind::Unsupported => 501,
            jx_core::ErrorKind::ResourceExhausted => 429,
            jx_core::ErrorKind::BrowserUnavailable => 503,
            jx_core::ErrorKind::NavigationFailed => 502,
            _ => 500,
        };
        // Stable snake_case kind, as documented (not Debug-lowercased
        // "invalidargument").
        Self::error(status, err.kind.as_str(), err.to_string())
    }

    /// Serialize and write the response. `head_only` suppresses the body.
    pub fn write(
        &self,
        stream: &mut impl Write,
        keep_alive: bool,
        head_only: bool,
    ) -> std::io::Result<()> {
        let mut out = Vec::with_capacity(self.body.len() + 128);
        out.extend_from_slice(
            format!("HTTP/1.1 {} {}\r\n", self.status, reason(self.status)).as_bytes(),
        );
        out.extend_from_slice(format!("Content-Type: {}\r\n", self.content_type).as_bytes());
        out.extend_from_slice(format!("Content-Length: {}\r\n", self.body.len()).as_bytes());
        out.extend_from_slice(b"Cache-Control: no-store\r\n");
        for (name, value) in &self.headers {
            out.extend_from_slice(format!("{name}: {value}\r\n").as_bytes());
        }
        out.extend_from_slice(if keep_alive {
            b"Connection: keep-alive\r\n"
        } else {
            b"Connection: close\r\n"
        });
        out.extend_from_slice(b"\r\n");
        if !head_only {
            out.extend_from_slice(&self.body);
        }
        stream.write_all(&out)?;
        stream.flush()
    }
}

fn reason(status: u16) -> &'static str {
    match status {
        200 => "OK",
        201 => "Created",
        204 => "No Content",
        400 => "Bad Request",
        401 => "Unauthorized",
        403 => "Forbidden",
        404 => "Not Found",
        405 => "Method Not Allowed",
        409 => "Conflict",
        413 => "Payload Too Large",
        429 => "Too Many Requests",
        502 => "Bad Gateway",
        503 => "Service Unavailable",
        426 => "Upgrade Required",
        500 => "Internal Server Error",
        501 => "Not Implemented",
        504 => "Gateway Timeout",
        _ => "Unknown",
    }
}

/// Decode `%XX` escapes and `+` as space.
fn percent_decode(s: &str) -> String {
    let bytes = s.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        match bytes[i] {
            b'%' if i + 2 < bytes.len() => {
                let hex = std::str::from_utf8(&bytes[i + 1..i + 3]).unwrap_or("");
                match u8::from_str_radix(hex, 16) {
                    Ok(b) => {
                        out.push(b);
                        i += 3;
                    }
                    Err(_) => {
                        out.push(b'%');
                        i += 1;
                    }
                }
            }
            b'+' => {
                out.push(b' ');
                i += 1;
            }
            b => {
                out.push(b);
                i += 1;
            }
        }
    }
    String::from_utf8_lossy(&out).into_owned()
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Cursor;

    fn parse(raw: &str) -> Request {
        let mut c = Cursor::new(raw.as_bytes().to_vec());
        Request::read(&mut c).unwrap().expect("request")
    }

    #[test]
    fn parses_request_line_headers_and_body() {
        let req = parse(
            "POST /v1/sessions/ses_1/navigate?wait=true HTTP/1.1\r\n\
             Host: localhost\r\nContent-Type: application/json\r\nContent-Length: 29\r\n\r\n\
             {\"url\":\"https://example.com\"}",
        );
        assert_eq!(req.method, "POST");
        assert_eq!(req.path, "/v1/sessions/ses_1/navigate");
        assert_eq!(req.query("wait").as_deref(), Some("true"));
        assert_eq!(req.header("content-type"), Some("application/json"));
        assert_eq!(req.json().unwrap()["url"], "https://example.com");
        assert!(req.keep_alive());
    }

    #[test]
    fn empty_stream_is_none() {
        let mut c = Cursor::new(Vec::new());
        assert!(Request::read(&mut c).unwrap().is_none());
    }

    #[test]
    fn percent_decoding_and_plus() {
        assert_eq!(percent_decode("a%20b+c"), "a b c");
        assert_eq!(percent_decode("100%"), "100%");
    }

    #[test]
    fn connection_close_is_respected() {
        let req = parse("GET /health HTTP/1.1\r\nConnection: close\r\n\r\n");
        assert!(!req.keep_alive());
    }

    #[test]
    fn oversized_body_is_rejected() {
        let raw = format!(
            "POST /x HTTP/1.1\r\nContent-Length: {}\r\n\r\n",
            MAX_BODY + 1
        );
        let mut c = Cursor::new(raw.into_bytes());
        assert!(Request::read(&mut c).is_err());
    }

    #[test]
    fn rejects_smuggling_and_oversized_headers() {
        let parse_err = |raw: String| {
            let mut c = Cursor::new(raw.into_bytes());
            Request::read(&mut c).unwrap_err()
        };
        // Duplicate Content-Length.
        parse_err("POST /x HTTP/1.1\r\nContent-Length: 2\r\nContent-Length: 2\r\n\r\n{}".into());
        // Transfer-Encoding.
        parse_err("POST /x HTTP/1.1\r\nTransfer-Encoding: chunked\r\n\r\n0\r\n\r\n".into());
        // One endless header line.
        parse_err(format!(
            "GET / HTTP/1.1\r\nX-A: {}\r\n\r\n",
            "a".repeat(9000)
        ));
        // Duplicate-name header flood (map size never grows).
        let mut raw = String::from("GET / HTTP/1.1\r\n");
        for _ in 0..200 {
            raw.push_str("X-A: 1\r\n");
        }
        raw.push_str("\r\n");
        parse_err(raw);
    }

    #[test]
    fn error_kind_is_snake_case_with_mapped_status() {
        let r = Response::from_jx(&JxError::new(
            jx_core::ErrorKind::ResourceExhausted,
            "cap reached",
        ));
        assert_eq!(r.status, 429);
        assert!(String::from_utf8_lossy(&r.body).contains("\"resource_exhausted\""));
    }

    #[test]
    fn writes_a_response_with_content_length() {
        let mut out = Vec::new();
        Response::json(200, &serde_json::json!({"ok": true}))
            .write(&mut out, false, false)
            .unwrap();
        let text = String::from_utf8(out).unwrap();
        assert!(text.starts_with("HTTP/1.1 200 OK\r\n"));
        assert!(text.contains("Content-Type: application/json\r\n"));
        assert!(text.contains("Connection: close\r\n"));
        assert!(text.ends_with("{\"ok\":true}"));
    }

    #[test]
    fn maps_engine_errors_to_status_codes() {
        let not_found = JxError::not_found("no session");
        assert_eq!(Response::from_jx(&not_found).status, 404);
        let denied = JxError::permission_denied("nope");
        assert_eq!(Response::from_jx(&denied).status, 403);
        let bad = JxError::invalid_argument("bad");
        assert_eq!(Response::from_jx(&bad).status, 400);
    }
}
