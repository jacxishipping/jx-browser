//! `--remote-debugging-pipe` transport: CDP over inherited file
//! descriptors instead of a loopback TCP/WebSocket listener.
//!
//! Chromium spawned with `--remote-debugging-pipe` reads NUL-delimited
//! JSON commands from fd 3 and writes NUL-delimited JSON messages to
//! fd 4. There is exactly one pipe pair per browser process, but the
//! rest of JX Browser holds several logical CDP connections per
//! process (one per tab, plus short-lived browser-level ones for
//! downloads/permissions/target creation). [`PipeHub`] multiplexes
//! them onto the single pipe:
//!
//! - Outgoing command ids are rewritten to hub-unique wire ids and
//!   responses are routed back to the endpoint that sent the command,
//!   with the original id restored.
//! - Events are routed by flat-mode `sessionId`: an endpoint owns the
//!   session it attached (`Target.attachToTarget` flatten) plus any
//!   child sessions auto-attached under it (service workers, workers).
//!   Events for unknown sessions are dropped — in context mode that is
//!   what keeps one tenant's events out of another tenant's endpoint.
//! - Events with no `sessionId` (browser domain) are broadcast to all
//!   endpoints; page endpoints filter them out by session as before.
//!
//! A background reader thread owns the read end. Frames are capped
//! (same 64 MiB as the WebSocket transport); an oversized or
//! unparseable frame closes the hub fail-closed rather than letting
//! the stream desynchronise. Per-endpoint inboxes are bounded: events
//! past the cap are dropped (telemetry is best-effort; interception
//! happens when the endpoint pumps), responses are never dropped
//! while their endpoint is alive.

use jx_core::{ErrorKind, JxError, JxResult};
use serde_json::Value;
use std::collections::HashMap;
use std::io::{Read, Write};
use std::sync::mpsc::{sync_channel, Receiver, RecvTimeoutError, SyncSender};
use std::sync::{Arc, Mutex};
use std::time::Duration;

/// Same frame cap as the WebSocket transport.
const MAX_FRAME_BYTES: usize = 64 * 1024 * 1024;
/// Per-endpoint inbox cap. Page event floods must not grow memory
/// without bound; oldest behaviour is drop-newest for events.
const MAX_INBOX: usize = 8192;
/// Cap on endpoints per browser process (tabs are capped at 32 per
/// session and contexts at 20 per process; this is a backstop).
const MAX_ENDPOINTS: usize = 512;
/// Cap on tracked flat-mode sessions (pages + workers) per process.
const MAX_SESSIONS: usize = 1024;

struct HubState {
    next_wire_id: u64,
    next_endpoint_id: u64,
    /// wire id -> (endpoint id, endpoint-local id)
    pending: HashMap<u64, (u64, u64)>,
    endpoints: HashMap<u64, SyncSender<String>>,
    /// flat-mode session id -> owning endpoint ids. Normally one;
    /// a browser-level auto-attached child (popup) is owned by
    /// every endpoint that armed browser-level auto-attach (the
    /// per-session popup watchers), each of which filters by
    /// browserContextId before acting.
    sessions: HashMap<String, Vec<u64>>,
    /// Endpoints that sent browser-level `Target.setAutoAttach`
    /// (no sessionId): the popup watchers.
    browser_watchers: Vec<u64>,
    closed: bool,
}

/// Shared multiplexer for one Chromium pipe pair. Clone the `Arc` to
/// mint endpoints; the reader thread lives as long as the hub.
pub struct PipeHub {
    state: Mutex<HubState>,
    writer: Mutex<std::fs::File>,
}

impl std::fmt::Debug for PipeHub {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("PipeHub").finish_non_exhaustive()
    }
}

impl PipeHub {
    /// Take ownership of the parent ends of the pipe pair:
    /// `reader` receives Chromium's messages (child fd 4),
    /// `writer` sends commands (child fd 3).
    pub fn new(mut reader: std::fs::File, writer: std::fs::File) -> Arc<Self> {
        let hub = Arc::new(Self {
            state: Mutex::new(HubState {
                next_wire_id: 1,
                next_endpoint_id: 1,
                pending: HashMap::new(),
                endpoints: HashMap::new(),
                sessions: HashMap::new(),
                browser_watchers: Vec::new(),
                closed: false,
            }),
            writer: Mutex::new(writer),
        });
        let reader_hub = Arc::clone(&hub);
        std::thread::spawn(move || {
            let mut buf: Vec<u8> = Vec::new();
            let mut chunk = [0u8; 64 * 1024];
            loop {
                match reader.read(&mut chunk) {
                    Ok(0) => break,
                    Ok(n) => {
                        buf.extend_from_slice(&chunk[..n]);
                        loop {
                            let Some(pos) = buf.iter().position(|b| *b == 0) else {
                                if buf.len() > MAX_FRAME_BYTES {
                                    // Fail closed: a frame past the cap
                                    // means the stream cannot be trusted
                                    // to resynchronise.
                                    reader_hub.close();
                                    return;
                                }
                                break;
                            };
                            if pos > MAX_FRAME_BYTES {
                                reader_hub.close();
                                return;
                            }
                            let frame: Vec<u8> = buf.drain(..=pos).collect();
                            let text = &frame[..frame.len() - 1];
                            if text.is_empty() {
                                continue;
                            }
                            let Ok(text) = std::str::from_utf8(text) else {
                                reader_hub.close();
                                return;
                            };
                            reader_hub.dispatch(text);
                        }
                    }
                    Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
                    Err(_) => break,
                }
            }
            reader_hub.close();
        });
        hub
    }

    fn close(&self) {
        let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
        state.closed = true;
        // Dropping senders closes every endpoint inbox: reads surface
        // as a clean CDP close instead of hanging.
        state.endpoints.clear();
        state.pending.clear();
        state.sessions.clear();
        state.browser_watchers.clear();
    }

    pub fn is_closed(&self) -> bool {
        self.state.lock().unwrap_or_else(|e| e.into_inner()).closed
    }

    /// Mint a new logical connection endpoint on this pipe.
    pub fn endpoint(self: &Arc<Self>) -> JxResult<PipeEndpoint> {
        let (tx, rx) = sync_channel(MAX_INBOX);
        let id = {
            let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
            if state.closed {
                return Err(JxError::new(
                    ErrorKind::BrowserUnavailable,
                    "CDP pipe is closed",
                ));
            }
            if state.endpoints.len() >= MAX_ENDPOINTS {
                return Err(JxError::new(
                    ErrorKind::ResourceExhausted,
                    "too many CDP pipe endpoints for one browser process",
                ));
            }
            let id = state.next_endpoint_id;
            state.next_endpoint_id += 1;
            state.endpoints.insert(id, tx);
            id
        };
        Ok(PipeEndpoint {
            hub: Arc::clone(self),
            id,
            rx: Some(rx),
            read_timeout: Duration::from_secs(60),
            closed: false,
        })
    }

    fn dispatch(&self, text: &str) {
        let Ok(value) = serde_json::from_str::<Value>(text) else {
            // Unparseable message: the stream is desynchronised.
            self.close();
            return;
        };
        // Response: route by wire id, restore the endpoint-local id.
        if let Some(wire_id) = value.get("id").and_then(Value::as_u64) {
            let target = {
                let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
                state
                    .pending
                    .remove(&wire_id)
                    .and_then(|(endpoint_id, local_id)| {
                        state
                            .endpoints
                            .get(&endpoint_id)
                            .cloned()
                            .map(|tx| (tx, local_id))
                    })
            };
            if let Some((tx, local_id)) = target {
                let mut value = value;
                value["id"] = Value::from(local_id);
                // Responses are never dropped while the endpoint lives:
                // blocking here only stalls if that endpoint stopped
                // reading, and its pending entry is removed on drop,
                // so an abandoned endpoint cannot wedge the reader.
                let _ = tx.send(value.to_string());
            }
            return;
        }
        // Event: track auto-attached children before routing so the
        // child's own events reach the parent endpoint.
        let method = value.get("method").and_then(Value::as_str).unwrap_or("");
        let event_session = value
            .get("sessionId")
            .and_then(Value::as_str)
            .map(str::to_string);
        let mut targets: Vec<SyncSender<String>> = Vec::new();
        {
            let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
            match method {
                "Target.attachedToTarget" => {
                    if let Some(child) = value.pointer("/params/sessionId").and_then(Value::as_str)
                    {
                        // Child of a page session inherits its owners;
                        // a browser-level attach (popup watcher, no
                        // parent session) belongs to every watcher
                        // endpoint, which filters by context. Without
                        // this the child's Fetch.requestPaused events
                        // would drop as unknown-session and the popup
                        // would hang paused forever in pipe mode.
                        let owners = match event_session.as_deref() {
                            Some(parent) => state.sessions.get(parent).cloned(),
                            None => {
                                if state.browser_watchers.is_empty() {
                                    None
                                } else {
                                    Some(state.browser_watchers.clone())
                                }
                            }
                        };
                        if let Some(owners) = owners {
                            if state.sessions.len() < MAX_SESSIONS
                                || state.sessions.contains_key(child)
                            {
                                state.sessions.insert(child.to_string(), owners);
                            }
                        }
                    }
                }
                "Target.detachedFromTarget" => {
                    if let Some(child) = value.pointer("/params/sessionId").and_then(Value::as_str)
                    {
                        state.sessions.remove(child);
                    }
                }
                _ => {}
            }
            match &event_session {
                Some(sid) => {
                    if let Some(owners) = state.sessions.get(sid) {
                        for owner in owners {
                            if let Some(tx) = state.endpoints.get(owner) {
                                targets.push(tx.clone());
                            }
                        }
                    }
                    // Unknown session: another tenant's context or a
                    // session nobody attached through us. Drop it.
                }
                None => {
                    // Browser-domain event: broadcast; page endpoints
                    // filter by session before their interceptors run.
                    targets.extend(state.endpoints.values().cloned());
                }
            }
        }
        for tx in targets {
            // Drop-newest past the inbox cap: telemetry is
            // best-effort and a flooded endpoint must not stall the
            // reader for every other session on the pipe.
            let _ = tx.try_send(text.to_string());
        }
    }

    fn send(&self, endpoint_id: u64, text: &str) -> JxResult<()> {
        let mut value: Value = serde_json::from_str(text)?;
        let local_id = value
            .get("id")
            .and_then(Value::as_u64)
            .ok_or_else(|| JxError::protocol("CDP pipe command without numeric id"))?;
        if value.get("method").and_then(Value::as_str) == Some("Target.setAutoAttach")
            && value.get("sessionId").is_none()
        {
            let auto = value
                .pointer("/params/autoAttach")
                .and_then(Value::as_bool)
                .unwrap_or(false);
            let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
            if auto {
                if !state.browser_watchers.contains(&endpoint_id) {
                    state.browser_watchers.push(endpoint_id);
                }
            } else {
                state.browser_watchers.retain(|id| *id != endpoint_id);
            }
        }
        let wire_id = {
            let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
            if state.closed {
                return Err(JxError::new(
                    ErrorKind::BrowserUnavailable,
                    "CDP pipe is closed",
                ));
            }
            let wire_id = state.next_wire_id;
            state.next_wire_id += 1;
            state.pending.insert(wire_id, (endpoint_id, local_id));
            wire_id
        };
        value["id"] = Value::from(wire_id);
        let mut bytes = value.to_string().into_bytes();
        if bytes.len() > MAX_FRAME_BYTES {
            let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
            state.pending.remove(&wire_id);
            return Err(JxError::protocol(format!(
                "CDP pipe frame too large: {} bytes",
                bytes.len()
            )));
        }
        bytes.push(0);
        let mut writer = self.writer.lock().unwrap_or_else(|e| e.into_inner());
        if let Err(e) = writer.write_all(&bytes).and_then(|_| writer.flush()) {
            drop(writer);
            let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
            state.pending.remove(&wire_id);
            return Err(JxError::new(
                ErrorKind::BrowserUnavailable,
                format!("write to CDP pipe failed: {e}"),
            ));
        }
        Ok(())
    }

    fn register_session(&self, endpoint_id: u64, session_id: &str) {
        let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
        if state.sessions.len() < MAX_SESSIONS || state.sessions.contains_key(session_id) {
            state
                .sessions
                .insert(session_id.to_string(), vec![endpoint_id]);
        }
    }

    fn unregister(&self, endpoint_id: u64) {
        let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
        state.endpoints.remove(&endpoint_id);
        state.pending.retain(|_, (owner, _)| *owner != endpoint_id);
        state.browser_watchers.retain(|id| *id != endpoint_id);
        for owners in state.sessions.values_mut() {
            owners.retain(|id| *id != endpoint_id);
        }
        state.sessions.retain(|_, owners| !owners.is_empty());
    }
}

/// One logical CDP connection over a [`PipeHub`]. Mirrors the
/// WebSocket transport's send/read/timeout/close surface.
pub struct PipeEndpoint {
    hub: Arc<PipeHub>,
    id: u64,
    rx: Option<Receiver<String>>,
    read_timeout: Duration,
    closed: bool,
}

impl std::fmt::Debug for PipeEndpoint {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("PipeEndpoint")
            .field("id", &self.id)
            .field("closed", &self.closed)
            .finish_non_exhaustive()
    }
}

impl PipeEndpoint {
    pub fn send_text(&mut self, text: &str) -> JxResult<()> {
        if self.closed {
            return Err(JxError::new(
                ErrorKind::BrowserUnavailable,
                "CDP pipe endpoint is closed",
            ));
        }
        self.hub.send(self.id, text)
    }

    /// Next message for this endpoint. `Ok(None)` on hub close,
    /// `ErrorKind::Timeout` when the read timeout expires — the same
    /// contract as the WebSocket transport.
    pub fn read_text(&mut self) -> JxResult<Option<String>> {
        let Some(rx) = &self.rx else {
            return Ok(None);
        };
        match rx.recv_timeout(self.read_timeout) {
            Ok(text) => Ok(Some(text)),
            Err(RecvTimeoutError::Timeout) => {
                Err(JxError::new(ErrorKind::Timeout, "CDP read timed out"))
            }
            Err(RecvTimeoutError::Disconnected) => {
                self.closed = true;
                Ok(None)
            }
        }
    }

    pub fn set_read_timeout(&mut self, timeout: Option<Duration>) -> JxResult<()> {
        self.read_timeout = timeout.unwrap_or(Duration::from_secs(60));
        Ok(())
    }

    /// Claim a flat-mode session for this endpoint so its events are
    /// routed here. Called after `Target.attachToTarget` (flatten).
    pub fn register_session(&self, session_id: &str) {
        self.hub.register_session(self.id, session_id);
    }

    pub fn close(&mut self) {
        if !self.closed {
            self.closed = true;
            self.hub.unregister(self.id);
            self.rx = None;
        }
    }
}

impl Drop for PipeEndpoint {
    fn drop(&mut self) {
        self.close();
    }
}

// The fake-browser harness wires real os pipes, which only exist in
// this form on Unix; pipe transport itself is Unix-only (Windows
// requires tcp), so the tests are too.
#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use std::os::unix::io::FromRawFd;

    /// Two os pipes wired as a fake Chromium: returns the hub plus
    /// the fake-browser ends (read commands, write messages).
    fn fake_browser() -> (Arc<PipeHub>, std::fs::File, std::fs::File) {
        let mut cmd_pipe = [0i32; 2]; // parent writes, browser reads
        let mut msg_pipe = [0i32; 2]; // browser writes, parent reads
        unsafe {
            assert_eq!(libc::pipe(cmd_pipe.as_mut_ptr()), 0);
            assert_eq!(libc::pipe(msg_pipe.as_mut_ptr()), 0);
            let hub = PipeHub::new(
                std::fs::File::from_raw_fd(msg_pipe[0]),
                std::fs::File::from_raw_fd(cmd_pipe[1]),
            );
            (
                hub,
                std::fs::File::from_raw_fd(cmd_pipe[0]),
                std::fs::File::from_raw_fd(msg_pipe[1]),
            )
        }
    }

    fn read_frame(file: &mut std::fs::File) -> Value {
        let mut buf = Vec::new();
        let mut byte = [0u8; 1];
        loop {
            assert_eq!(file.read(&mut byte).unwrap(), 1);
            if byte[0] == 0 {
                break;
            }
            buf.push(byte[0]);
        }
        serde_json::from_slice(&buf).unwrap()
    }

    fn write_frame(file: &mut std::fs::File, value: &Value) {
        file.write_all(value.to_string().as_bytes()).unwrap();
        file.write_all(&[0]).unwrap();
        file.flush().unwrap();
    }

    #[test]
    fn responses_route_to_sending_endpoint_with_local_id() {
        let (hub, mut browser_read, mut browser_write) = fake_browser();
        let mut a = hub.endpoint().unwrap();
        let mut b = hub.endpoint().unwrap();
        a.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
        b.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
        // Both endpoints use local id 1; wire ids must differ.
        a.send_text(r#"{"id":1,"method":"A.one","params":{}}"#)
            .unwrap();
        b.send_text(r#"{"id":1,"method":"B.one","params":{}}"#)
            .unwrap();
        let cmd_a = read_frame(&mut browser_read);
        let cmd_b = read_frame(&mut browser_read);
        assert_ne!(cmd_a["id"], cmd_b["id"]);
        // Answer B first, then A: each endpoint gets only its own.
        write_frame(
            &mut browser_write,
            &serde_json::json!({"id": cmd_b["id"], "result": {"who": "b"}}),
        );
        write_frame(
            &mut browser_write,
            &serde_json::json!({"id": cmd_a["id"], "result": {"who": "a"}}),
        );
        let got_b: Value = serde_json::from_str(&b.read_text().unwrap().unwrap()).unwrap();
        let got_a: Value = serde_json::from_str(&a.read_text().unwrap().unwrap()).unwrap();
        assert_eq!(got_b["id"], 1);
        assert_eq!(got_b["result"]["who"], "b");
        assert_eq!(got_a["id"], 1);
        assert_eq!(got_a["result"]["who"], "a");
    }

    #[test]
    fn events_route_by_session_and_unknown_sessions_drop() {
        let (hub, _browser_read, mut browser_write) = fake_browser();
        let mut a = hub.endpoint().unwrap();
        let mut b = hub.endpoint().unwrap();
        a.set_read_timeout(Some(Duration::from_millis(300)))
            .unwrap();
        b.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
        a.register_session("sess-a");
        b.register_session("sess-b");
        write_frame(
            &mut browser_write,
            &serde_json::json!({"method":"Page.loadEventFired","params":{},"sessionId":"sess-b"}),
        );
        write_frame(
            &mut browser_write,
            &serde_json::json!({"method":"Page.loadEventFired","params":{},"sessionId":"sess-unknown"}),
        );
        let got: Value = serde_json::from_str(&b.read_text().unwrap().unwrap()).unwrap();
        assert_eq!(got["sessionId"], "sess-b");
        // A received nothing (its session's events only), and the
        // unknown-session event went nowhere.
        assert_eq!(a.read_text().unwrap_err().kind, jx_core::ErrorKind::Timeout);
    }

    #[test]
    fn browser_level_auto_attach_child_events_reach_watcher() {
        // Popup watcher: browser-level setAutoAttach, then a popup
        // attaches with no parent session; its Fetch events must
        // reach the watcher, not drop as unknown-session.
        let (hub, mut browser_read, mut browser_write) = fake_browser();
        let mut watcher = hub.endpoint().unwrap();
        let mut other = hub.endpoint().unwrap();
        watcher
            .set_read_timeout(Some(Duration::from_secs(5)))
            .unwrap();
        other
            .set_read_timeout(Some(Duration::from_millis(300)))
            .unwrap();
        watcher
            .send_text(
                r#"{"id":1,"method":"Target.setAutoAttach","params":{"autoAttach":true,"waitForDebuggerOnStart":true,"flatten":true}}"#,
            )
            .unwrap();
        let _cmd = read_frame(&mut browser_read);
        write_frame(
            &mut browser_write,
            &serde_json::json!({"method":"Target.attachedToTarget","params":{"sessionId":"popup-sess","targetInfo":{"type":"page"}}}),
        );
        write_frame(
            &mut browser_write,
            &serde_json::json!({"method":"Fetch.requestPaused","params":{},"sessionId":"popup-sess"}),
        );
        let attached: Value = serde_json::from_str(&watcher.read_text().unwrap().unwrap()).unwrap();
        assert_eq!(attached["method"], "Target.attachedToTarget");
        let paused: Value = serde_json::from_str(&watcher.read_text().unwrap().unwrap()).unwrap();
        assert_eq!(paused["method"], "Fetch.requestPaused");
        // The non-watcher endpoint got only the broadcast attach
        // event, not the popup session's Fetch event.
        let bcast: Value = serde_json::from_str(&other.read_text().unwrap().unwrap()).unwrap();
        assert_eq!(bcast["method"], "Target.attachedToTarget");
        assert_eq!(
            other.read_text().unwrap_err().kind,
            jx_core::ErrorKind::Timeout
        );
    }

    #[test]
    fn hub_close_surfaces_as_clean_close() {
        let (hub, _browser_read, browser_write) = fake_browser();
        let mut a = hub.endpoint().unwrap();
        a.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
        drop(browser_write); // Chromium exited: EOF on the pipe.
        assert!(a.read_text().unwrap().is_none());
        assert!(hub.is_closed());
        assert!(hub.endpoint().is_err());
    }
}
