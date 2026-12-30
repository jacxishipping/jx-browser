//! Collects CDP Network events into redacted [`NetworkEvent`]s.

use jx_cdp::{CdpConnection, CdpEvent};
use jx_core::NetworkEvent;
use serde_json::Value;
use std::collections::BTreeMap;
use std::collections::HashMap;
use std::time::Instant;

use crate::redact::{redact_headers, redact_url};

/// Default per-body capture cap (bytes of body text kept).
pub const DEFAULT_MAX_BODY_BYTES: usize = 64 * 1024;
/// Hard per-body capture cap; callers may ask for less, never more.
pub const MAX_BODY_BYTES: usize = 256 * 1024;
/// Total captured-body budget per recorder (one page). Oldest bodies
/// are evicted (event kept, `body_truncated` set) past this, so
/// enabling capture cannot grow memory without bound.
pub const MAX_TOTAL_BODY_BYTES: usize = 4 * 1024 * 1024;
/// Finished requests awaiting a body fetch. Bounded; oldest drop
/// (their bodies are simply not captured).
const MAX_PENDING_BODIES: usize = 256;

/// A finished response whose body the page should fetch via
/// `Network.getResponseBody` on `session_id` (the page's own session
/// when `None`, a service-worker/worker session otherwise).
#[derive(Debug, Clone)]
pub struct PendingBody {
    pub request_id: String,
    pub session_id: Option<String>,
    pub encoded_bytes: Option<u64>,
}

/// Content types whose bodies may be captured. Everything else
/// (images, fonts, archives, octet-stream, media) is never stored,
/// however capture is configured.
pub fn body_content_type_allowed(content_type: Option<&str>) -> bool {
    let Some(ct) = content_type else { return false };
    let ct = ct
        .split(';')
        .next()
        .unwrap_or("")
        .trim()
        .to_ascii_lowercase();
    ct.starts_with("text/")
        || ct == "application/json"
        || ct.ends_with("+json")
        || ct == "application/javascript"
        || ct == "application/x-javascript"
        || ct == "application/xml"
        || ct.ends_with("+xml")
        || ct == "application/x-www-form-urlencoded"
        || ct == "application/graphql"
}

/// Per-browser network recorder. Keeps at most `capacity` events (ring).
#[derive(Debug)]
pub struct NetworkRecorder {
    capacity: usize,
    events: Vec<NetworkEvent>,
    dropped: u64,
    /// request_id -> (url, method, started)
    inflight: HashMap<String, (String, String, Instant)>,
    /// Opt-in response-body capture (off by default).
    capture_bodies: bool,
    max_body_bytes: usize,
    pending_bodies: std::collections::VecDeque<PendingBody>,
    /// Cumulative usage totals. Unlike `events` (a bounded ring),
    /// these never roll off, so accounting stays true for long
    /// sessions. Counts/bytes only, no content.
    total_requests: u64,
    total_responses: u64,
    total_failed: u64,
    total_bytes_in: u64,
    total_bytes_out: u64,
}

/// Cumulative network totals observed by a recorder.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct NetworkTotals {
    pub requests: u64,
    pub responses: u64,
    pub failed: u64,
    /// Wire bytes in (`encodedDataLength`, headers included).
    pub bytes_in: u64,
    /// Request-body (`postData`) bytes out; headers not counted.
    pub bytes_out: u64,
}

impl NetworkRecorder {
    pub fn new(capacity: usize) -> Self {
        Self {
            capacity: capacity.max(1),
            events: Vec::new(),
            dropped: 0,
            inflight: HashMap::new(),
            capture_bodies: false,
            max_body_bytes: DEFAULT_MAX_BODY_BYTES,
            pending_bodies: std::collections::VecDeque::new(),
            total_requests: 0,
            total_responses: 0,
            total_failed: 0,
            total_bytes_in: 0,
            total_bytes_out: 0,
        }
    }

    /// Cumulative totals since creation (not cleared by `clear`:
    /// accounting is for the session's whole life).
    pub fn totals(&self) -> NetworkTotals {
        NetworkTotals {
            requests: self.total_requests,
            responses: self.total_responses,
            failed: self.total_failed,
            bytes_in: self.total_bytes_in,
            bytes_out: self.total_bytes_out,
        }
    }

    /// Number of events dropped because of the ring capacity.
    pub fn dropped(&self) -> u64 {
        self.dropped
    }

    /// Recorded events, oldest first.
    pub fn events(&self) -> &[NetworkEvent] {
        &self.events
    }

    /// Requests started but not yet finished/failed, as observed so
    /// far. Stale entries (page navigated away mid-request, recorder
    /// missed the finish) older than 120 s are pruned so network-idle
    /// waits cannot wedge on ghosts.
    pub fn inflight_count(&mut self) -> usize {
        self.inflight
            .retain(|_, (_, _, started)| started.elapsed() < std::time::Duration::from_secs(120));
        self.inflight.len()
    }

    /// Clear recorded events but keep in-flight requests.
    pub fn clear(&mut self) {
        self.events.clear();
        self.dropped = 0;
        self.pending_bodies.clear();
    }

    /// Configure opt-in response-body capture. `max_body_bytes` is
    /// clamped to [`MAX_BODY_BYTES`]. Disabling drops pending fetches;
    /// already-captured bodies stay until cleared/evicted.
    pub fn set_body_capture(&mut self, enabled: bool, max_body_bytes: usize) {
        self.capture_bodies = enabled;
        self.max_body_bytes = max_body_bytes.clamp(1, MAX_BODY_BYTES);
        if !enabled {
            self.pending_bodies.clear();
        }
    }

    pub fn body_capture(&self) -> (bool, usize) {
        (self.capture_bodies, self.max_body_bytes)
    }

    /// Finished responses awaiting `Network.getResponseBody`.
    pub fn take_pending_bodies(&mut self) -> Vec<PendingBody> {
        self.pending_bodies.drain(..).collect()
    }

    /// Attach a fetched body to its response event, applying the
    /// content-type allowlist, per-body cap, and total budget.
    /// `body`/`base64_encoded` are CDP `Network.getResponseBody`'s
    /// return values. Returns false when no matching response event
    /// exists (already evicted from the ring).
    pub fn attach_body(
        &mut self,
        request_id: &str,
        body: &str,
        base64_encoded: bool,
        encoded_bytes: Option<u64>,
    ) -> bool {
        let max = self.max_body_bytes;
        let Some(ev) = self
            .events
            .iter_mut()
            .rev()
            .find(|e| e.event == "response" && e.request_id == request_id)
        else {
            return false;
        };
        ev.body_bytes = encoded_bytes.or(Some(body.len() as u64));
        if !body_content_type_allowed(ev.content_type.as_deref()) {
            return true;
        }
        if base64_encoded {
            match base64_decode(body) {
                Some(bytes) => {
                    ev.body_bytes = encoded_bytes.or(Some(bytes.len() as u64));
                    let truncated = bytes.len() > max;
                    let kept = &bytes[..bytes.len().min(max)];
                    // Allowlisted types are textual; if the decoded
                    // bytes are UTF-8, store text, else base64 of
                    // the truncated bytes (still valid base64).
                    if let Ok(text) = std::str::from_utf8(kept) {
                        ev.body = Some(text.to_string());
                        ev.body_encoding = Some("utf-8".into());
                    } else {
                        ev.body = Some(jx_core::hash::base64(kept));
                        ev.body_encoding = Some("base64".into());
                    }
                    ev.body_truncated = truncated;
                }
                None => return true,
            }
        } else {
            let truncated = body.len() > max;
            let mut end = body.len().min(max);
            while end > 0 && !body.is_char_boundary(end) {
                end -= 1;
            }
            ev.body = Some(body[..end].to_string());
            ev.body_encoding = Some("utf-8".into());
            ev.body_truncated = truncated;
        }
        // Total budget: evict oldest bodies first.
        loop {
            let total: usize = self
                .events
                .iter()
                .filter_map(|e| e.body.as_ref().map(|b| b.len()))
                .sum();
            if total <= MAX_TOTAL_BODY_BYTES {
                break;
            }
            let Some(oldest) = self.events.iter_mut().find(|e| e.body.is_some()) else {
                break;
            };
            oldest.body = None;
            oldest.body_encoding = None;
            oldest.body_truncated = true;
        }
        true
    }

    fn push(&mut self, ev: NetworkEvent) {
        if self.events.len() >= self.capacity {
            self.events.remove(0);
            self.dropped += 1;
        }
        self.events.push(ev);
    }

    /// Feed one CDP event; returns the produced NetworkEvent, if any.
    pub fn handle(&mut self, ev: &CdpEvent) -> Option<NetworkEvent> {
        match ev.method.as_str() {
            "Network.requestWillBeSent" => {
                let p = &ev.params;
                let request_id = p.get("requestId")?.as_str()?.to_string();
                let req = p.get("request")?;
                let url = redact_url(req.get("url")?.as_str()?);
                let method = req
                    .get("method")
                    .and_then(Value::as_str)
                    .unwrap_or("GET")
                    .to_string();
                let headers = header_map(req.get("headers"));
                self.total_requests = self.total_requests.saturating_add(1);
                // postData length only; the body itself is never stored.
                if let Some(body) = req.get("postData").and_then(Value::as_str) {
                    self.total_bytes_out = self.total_bytes_out.saturating_add(body.len() as u64);
                }
                // Bound in-flight tracking: a page flooding requests that
                // never finish must not grow this map without limit.
                if self.inflight.len() >= 4096 {
                    self.inflight.retain(|_, (_, _, started)| {
                        started.elapsed() < std::time::Duration::from_secs(120)
                    });
                }
                if self.inflight.len() < 8192 {
                    self.inflight.insert(
                        request_id.clone(),
                        (url.clone(), method.clone(), Instant::now()),
                    );
                }
                let event = NetworkEvent {
                    event: "request".into(),
                    request_id,
                    url,
                    method: Some(method),
                    status: None,
                    content_type: None,
                    duration_ms: None,
                    resource_type: p.get("type").and_then(Value::as_str).map(str::to_string),
                    failed: false,
                    headers,
                    body: None,
                    body_encoding: None,
                    body_truncated: false,
                    body_bytes: None,
                };
                self.push(event.clone());
                Some(event)
            }
            "Network.responseReceived" => {
                let p = &ev.params;
                let request_id = p.get("requestId")?.as_str()?.to_string();
                let resp = p.get("response")?;
                let url = redact_url(resp.get("url").and_then(Value::as_str).unwrap_or(""));
                let status = resp.get("status").and_then(Value::as_i64);
                let content_type = resp
                    .get("mimeType")
                    .and_then(Value::as_str)
                    .map(str::to_string);
                let duration_ms = self
                    .inflight
                    .get(&request_id)
                    .map(|(_, _, started)| started.elapsed().as_secs_f64() * 1000.0);
                self.total_responses = self.total_responses.saturating_add(1);
                let event = NetworkEvent {
                    event: "response".into(),
                    request_id,
                    url,
                    method: None,
                    status,
                    content_type,
                    duration_ms,
                    resource_type: p.get("type").and_then(Value::as_str).map(str::to_string),
                    failed: false,
                    headers: header_map(resp.get("headers")),
                    body: None,
                    body_encoding: None,
                    body_truncated: false,
                    body_bytes: None,
                };
                self.push(event.clone());
                Some(event)
            }
            "Network.loadingFinished" => {
                let request_id = ev.params.get("requestId")?.as_str()?;
                self.inflight.remove(request_id);
                let encoded = ev
                    .params
                    .get("encodedDataLength")
                    .and_then(Value::as_f64)
                    .map(|n| n.max(0.0) as u64);
                if let Some(n) = encoded {
                    self.total_bytes_in = self.total_bytes_in.saturating_add(n);
                    if let Some(resp) = self
                        .events
                        .iter_mut()
                        .rev()
                        .find(|e| e.event == "response" && e.request_id == request_id)
                    {
                        resp.body_bytes = Some(n);
                    }
                }
                if self.capture_bodies {
                    if self.pending_bodies.len() >= MAX_PENDING_BODIES {
                        self.pending_bodies.pop_front();
                    }
                    self.pending_bodies.push_back(PendingBody {
                        request_id: request_id.to_string(),
                        session_id: ev.session_id.clone(),
                        encoded_bytes: ev
                            .params
                            .get("encodedDataLength")
                            .and_then(Value::as_f64)
                            .map(|n| n.max(0.0) as u64),
                    });
                }
                None
            }
            "Network.loadingFailed" => {
                let p = &ev.params;
                let request_id = p.get("requestId")?.as_str()?.to_string();
                let (url, _) = self
                    .inflight
                    .get(&request_id)
                    .map(|(u, m, _)| (u.clone(), m.clone()))
                    .unwrap_or_default();
                let duration_ms = self
                    .inflight
                    .remove(&request_id)
                    .map(|(_, _, started)| started.elapsed().as_secs_f64() * 1000.0);
                self.total_failed = self.total_failed.saturating_add(1);
                let event = NetworkEvent {
                    event: "failed".into(),
                    request_id,
                    url,
                    method: None,
                    status: None,
                    content_type: None,
                    duration_ms,
                    resource_type: None,
                    failed: true,
                    headers: BTreeMap::new(),
                    body: None,
                    body_encoding: None,
                    body_truncated: false,
                    body_bytes: None,
                };
                self.push(event.clone());
                Some(event)
            }
            "Network.webSocketCreated" => {
                let p = &ev.params;
                let url = redact_url(p.get("url").and_then(Value::as_str).unwrap_or(""));
                let event = NetworkEvent {
                    event: "websocket".into(),
                    request_id: p
                        .get("requestId")
                        .and_then(Value::as_str)
                        .unwrap_or_default()
                        .to_string(),
                    url,
                    method: None,
                    status: None,
                    content_type: None,
                    duration_ms: None,
                    resource_type: Some("websocket".into()),
                    failed: false,
                    headers: BTreeMap::new(),
                    body: None,
                    body_encoding: None,
                    body_truncated: false,
                    body_bytes: None,
                };
                self.push(event.clone());
                Some(event)
            }
            _ => None,
        }
    }

    /// Export recorded request/response pairs as HAR 1.2 JSON.
    /// Headers and URLs are the already-redacted forms. Bodies appear
    /// only when body capture was explicitly enabled (see
    /// `set_body_capture`); otherwise entries carry sizes/timings only.
    pub fn to_har(&self) -> Value {
        use std::collections::HashMap;
        let mut responses: HashMap<&str, &NetworkEvent> = HashMap::new();
        for ev in &self.events {
            if ev.event == "response" || ev.event == "failed" {
                responses.insert(ev.request_id.as_str(), ev);
            }
        }
        let entries: Vec<Value> = self
            .events
            .iter()
            .filter(|e| e.event == "request" || e.event == "websocket")
            .map(|req| {
                let resp = responses.get(req.request_id.as_str());
                let headers = |h: &BTreeMap<String, String>| -> Vec<Value> {
                    h.iter()
                        .map(|(k, v)| serde_json::json!({ "name": k, "value": v }))
                        .collect()
                };
                serde_json::json!({
                    "startedDateTime": "1970-01-01T00:00:00.000Z",
                    "time": resp.and_then(|r| r.duration_ms).unwrap_or(0.0),
                    "request": {
                        "method": req.method.clone().unwrap_or_else(|| "GET".into()),
                        "url": req.url,
                        "httpVersion": "HTTP/1.1",
                        "headers": headers(&req.headers),
                        "queryString": [],
                        "cookies": [],
                        "headersSize": -1,
                        "bodySize": -1
                    },
                    "response": {
                        "status": resp.and_then(|r| r.status).unwrap_or(0),
                        "statusText": if resp.map(|r| r.failed).unwrap_or(false) { "failed" } else { "" },
                        "httpVersion": "HTTP/1.1",
                        "headers": resp.map(|r| headers(&r.headers)).unwrap_or_default(),
                        "cookies": [],
                        "content": har_content(resp.copied()),
                        "redirectURL": "",
                        "headersSize": -1,
                        "bodySize": -1
                    },
                    "cache": {},
                    "timings": { "send": 0, "wait": resp.and_then(|r| r.duration_ms).unwrap_or(0.0), "receive": 0 },
                    "_resourceType": req.resource_type,
                    "_requestId": req.request_id
                })
            })
            .collect();
        serde_json::json!({
            "log": {
                "version": "1.2",
                "creator": { "name": "jx-browser", "version": env!("CARGO_PKG_VERSION") },
                "entries": entries
            }
        })
    }

    /// Drain every buffered CDP event through the recorder and return the
    /// resulting events.
    pub fn drain_connection(&mut self, conn: &mut CdpConnection) -> Vec<NetworkEvent> {
        conn.take_buffered_events()
            .iter()
            .filter_map(|e| self.handle(e))
            .collect()
    }
}

/// HAR `content` object: captured body when present (with
/// `encoding: "base64"` when applicable), size/mime otherwise.
fn har_content(resp: Option<&NetworkEvent>) -> Value {
    let mut content = serde_json::json!({
        "size": resp.and_then(|r| r.body_bytes).unwrap_or(0),
        "mimeType": resp.and_then(|r| r.content_type.clone()).unwrap_or_default(),
    });
    if let Some(body) = resp.and_then(|r| r.body.as_ref()) {
        content["text"] = Value::String(body.clone());
        if resp.and_then(|r| r.body_encoding.as_deref()) == Some("base64") {
            content["encoding"] = Value::String("base64".into());
        }
        if resp.map(|r| r.body_truncated).unwrap_or(false) {
            content["_truncated"] = Value::Bool(true);
        }
    }
    content
}

/// Minimal standard-base64 decoder (padding optional). Returns None
/// on any invalid character; input is CDP-produced, not trusted.
fn base64_decode(input: &str) -> Option<Vec<u8>> {
    fn val(c: u8) -> Option<u32> {
        match c {
            b'A'..=b'Z' => Some((c - b'A') as u32),
            b'a'..=b'z' => Some((c - b'a' + 26) as u32),
            b'0'..=b'9' => Some((c - b'0' + 52) as u32),
            b'+' => Some(62),
            b'/' => Some(63),
            _ => None,
        }
    }
    let bytes: Vec<u8> = input.bytes().filter(|b| !b.is_ascii_whitespace()).collect();
    let mut out = Vec::with_capacity(bytes.len() * 3 / 4);
    for chunk in bytes.chunks(4) {
        if chunk.len() == 1 {
            return None;
        }
        let mut acc: u32 = 0;
        let mut n = 0;
        for &c in chunk {
            if c == b'=' {
                break;
            }
            acc = (acc << 6) | val(c)?;
            n += 1;
        }
        if n < 2 {
            return None;
        }
        acc <<= 6 * (4 - n);
        out.push((acc >> 16) as u8);
        if n > 2 {
            out.push((acc >> 8) as u8);
        }
        if n > 3 {
            out.push(acc as u8);
        }
    }
    Some(out)
}

fn header_map(v: Option<&Value>) -> BTreeMap<String, String> {
    let raw: BTreeMap<String, String> = v
        .and_then(Value::as_object)
        .map(|obj| {
            obj.iter()
                .filter_map(|(k, v)| v.as_str().map(|s| (k.clone(), s.to_string())))
                .collect()
        })
        .unwrap_or_default();
    redact_headers(&raw)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn ev(method: &str, params: Value) -> CdpEvent {
        CdpEvent {
            method: method.into(),
            params,
            session_id: None,
        }
    }

    #[test]
    fn records_request_and_response_with_duration() {
        let mut rec = NetworkRecorder::new(10);
        let req = rec
            .handle(&ev(
                "Network.requestWillBeSent",
                json!({ "requestId": "1", "type": "Fetch", "request": { "url": "https://example.com/api?token=secret", "method": "POST", "headers": { "Authorization": "Bearer x", "Accept": "application/json" } } }),
            ))
            .unwrap();
        assert_eq!(req.event, "request");
        assert_eq!(req.url, "https://example.com/api?token=[REDACTED]");
        assert_eq!(req.headers["Authorization"], "[REDACTED]");
        assert_eq!(req.headers["Accept"], "application/json");

        std::thread::sleep(std::time::Duration::from_millis(5));
        let resp = rec
            .handle(&ev(
                "Network.responseReceived",
                json!({ "requestId": "1", "type": "Fetch", "response": { "url": "https://example.com/api", "status": 200, "mimeType": "application/json", "headers": { "Set-Cookie": "a=b" } } }),
            ))
            .unwrap();
        assert_eq!(resp.event, "response");
        assert_eq!(resp.status, Some(200));
        assert_eq!(resp.headers["Set-Cookie"], "[REDACTED]");
        assert!(resp.duration_ms.unwrap() >= 5.0);
    }

    #[test]
    fn totals_are_cumulative_and_survive_ring_and_clear() {
        let mut rec = NetworkRecorder::new(2);
        rec.handle(&ev(
            "Network.requestWillBeSent",
            json!({ "requestId": "1", "request": { "url": "https://e.com/", "method": "POST", "postData": "hello" } }),
        ));
        rec.handle(&ev(
            "Network.responseReceived",
            json!({ "requestId": "1", "response": { "url": "https://e.com/", "status": 200, "mimeType": "text/html", "headers": {} } }),
        ));
        rec.handle(&ev(
            "Network.loadingFinished",
            json!({ "requestId": "1", "encodedDataLength": 1234 }),
        ));
        rec.handle(&ev(
            "Network.requestWillBeSent",
            json!({ "requestId": "2", "request": { "url": "https://e.com/x", "method": "GET" } }),
        ));
        rec.handle(&ev(
            "Network.loadingFailed",
            json!({ "requestId": "2", "errorText": "net::ERR_FAILED" }),
        ));
        let t = rec.totals();
        assert_eq!(t.requests, 2);
        assert_eq!(t.responses, 1);
        assert_eq!(t.failed, 1);
        assert_eq!(t.bytes_in, 1234);
        assert_eq!(t.bytes_out, 5);
        // Response event carries the wire size even without capture.
        assert!(rec.events().iter().all(|e| e.body.is_none()));
        rec.clear();
        assert_eq!(rec.totals(), t);
    }

    #[test]
    fn ring_buffer_drops_oldest() {
        let mut rec = NetworkRecorder::new(2);
        for id in ["1", "2", "3"] {
            rec.handle(&ev(
                "Network.requestWillBeSent",
                json!({ "requestId": id, "request": { "url": "https://e.com/", "method": "GET" } }),
            ));
        }
        assert_eq!(rec.events().len(), 2);
        assert_eq!(rec.dropped(), 1);
        assert_eq!(rec.events().last().unwrap().request_id, "3");
    }

    #[test]
    fn body_capture_allowlist_caps_and_har() {
        assert!(body_content_type_allowed(Some(
            "application/json; charset=utf-8"
        )));
        assert!(body_content_type_allowed(Some("text/html")));
        assert!(body_content_type_allowed(Some("application/vnd.api+json")));
        assert!(!body_content_type_allowed(Some("image/png")));
        assert!(!body_content_type_allowed(Some("application/octet-stream")));
        assert!(!body_content_type_allowed(None));

        let mut rec = NetworkRecorder::new(10);
        // Off by default: loadingFinished queues nothing.
        rec.handle(&ev("Network.loadingFinished", json!({ "requestId": "1" })));
        assert!(rec.take_pending_bodies().is_empty());

        rec.set_body_capture(true, 4);
        rec.handle(&ev(
            "Network.requestWillBeSent",
            json!({ "requestId": "1", "request": { "url": "https://e.com/api", "method": "GET" } }),
        ));
        rec.handle(&ev(
            "Network.responseReceived",
            json!({ "requestId": "1", "response": { "url": "https://e.com/api", "status": 200, "mimeType": "application/json", "headers": {} } }),
        ));
        rec.handle(&ev(
            "Network.loadingFinished",
            json!({ "requestId": "1", "encodedDataLength": 11 }),
        ));
        let pending = rec.take_pending_bodies();
        assert_eq!(pending.len(), 1);
        assert_eq!(pending[0].encoded_bytes, Some(11));
        assert!(rec.attach_body("1", "{\"hello\":1}", false, Some(11)));
        let resp = rec.events().iter().find(|e| e.event == "response").unwrap();
        assert_eq!(resp.body.as_deref(), Some("{\"he"));
        assert!(resp.body_truncated);
        assert_eq!(resp.body_bytes, Some(11));
        let har = rec.to_har();
        let content = &har["log"]["entries"][0]["response"]["content"];
        assert_eq!(content["text"], "{\"he");
        assert_eq!(content["_truncated"], true);
        assert_eq!(content["size"], 11);

        // Base64 binary-ish body on an allowlisted type stays base64.
        rec.handle(&ev(
            "Network.responseReceived",
            json!({ "requestId": "2", "response": { "url": "https://e.com/t", "status": 200, "mimeType": "text/plain", "headers": {} } }),
        ));
        let raw = jx_core::hash::base64(&[0xff, 0xfe, 0x00, 0x01]);
        assert!(rec.attach_body("2", &raw, true, None));
        let resp2 = rec.events().iter().find(|e| e.request_id == "2").unwrap();
        assert_eq!(resp2.body_encoding.as_deref(), Some("base64"));
        assert_eq!(resp2.body.as_deref(), Some(raw.as_str()));
    }

    #[test]
    fn failed_request_marks_failure() {
        let mut rec = NetworkRecorder::new(5);
        rec.handle(&ev(
            "Network.requestWillBeSent",
            json!({ "requestId": "9", "request": { "url": "https://e.com/x", "method": "GET" } }),
        ));
        let failed = rec
            .handle(&ev(
                "Network.loadingFailed",
                json!({ "requestId": "9", "errorText": "net::ERR_NAME_NOT_RESOLVED" }),
            ))
            .unwrap();
        assert!(failed.failed);
        assert_eq!(failed.url, "https://e.com/x");
        assert!(failed.duration_ms.is_some());
    }
}
