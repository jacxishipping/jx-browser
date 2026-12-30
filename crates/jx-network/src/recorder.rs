//! Collects CDP Network events into redacted [`NetworkEvent`]s.

use jx_cdp::{CdpConnection, CdpEvent};
use jx_core::NetworkEvent;
use serde_json::Value;
use std::collections::BTreeMap;
use std::collections::HashMap;
use std::time::Instant;

use crate::redact::{redact_headers, redact_url};

/// Per-browser network recorder. Keeps at most `capacity` events (ring).
#[derive(Debug)]
pub struct NetworkRecorder {
    capacity: usize,
    events: Vec<NetworkEvent>,
    dropped: u64,
    /// request_id -> (url, method, started)
    inflight: HashMap<String, (String, String, Instant)>,
}

impl NetworkRecorder {
    pub fn new(capacity: usize) -> Self {
        Self {
            capacity: capacity.max(1),
            events: Vec::new(),
            dropped: 0,
            inflight: HashMap::new(),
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
                };
                self.push(event.clone());
                Some(event)
            }
            "Network.loadingFinished" => {
                let request_id = ev.params.get("requestId")?.as_str()?;
                self.inflight.remove(request_id);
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
                };
                self.push(event.clone());
                Some(event)
            }
            _ => None,
        }
    }

    /// Export recorded request/response pairs as HAR 1.2 JSON.
    /// Headers and URLs are the already-redacted forms; bodies are not
    /// recorded, so entries carry sizes/timings only where known.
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
                        "content": {
                            "size": 0,
                            "mimeType": resp.and_then(|r| r.content_type.clone()).unwrap_or_default()
                        },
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
