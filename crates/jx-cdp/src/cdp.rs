//! CDP connection: request/response correlation and an event queue.
//!
//! `CdpConnection` owns one WebSocket to one CDP target. `call` sends a
//! command and blocks until the matching response id arrives, buffering any
//! events that arrive in between. `next_event` returns buffered events first,
//! then reads from the socket.
//!
//! Not `Send`-shared: use one connection per thread (the process manager runs
//! one browser thread per session).

use crate::pipe::PipeEndpoint;
use crate::ws::WebSocket;
use jx_core::{ErrorKind, JxError, JxResult};
use serde_json::{json, Value};
use std::collections::VecDeque;
use std::net::SocketAddr;
use std::time::Duration;

/// One CDP event.
#[derive(Debug, Clone, PartialEq)]
pub struct CdpEvent {
    pub method: String,
    pub params: Value,
    /// Session id for flat-mode targets.
    pub session_id: Option<String>,
}

/// Description of a CDP target from `/json/list`.
#[derive(Debug, Clone, PartialEq)]
pub struct CdpTarget {
    pub id: String,
    pub target_type: String,
    pub url: String,
    pub title: String,
    pub web_socket_debugger_url: Option<String>,
}

/// One fire-and-forget command an interceptor wants sent immediately.
/// `session_id` targets a flat-mode child session (service worker,
/// worker) attached via `Target.setAutoAttach`; `None` uses the
/// connection's own session.
#[derive(Debug, Clone)]
pub struct InterceptorCommand {
    pub method: String,
    pub params: Value,
    pub session_id: Option<String>,
}

impl InterceptorCommand {
    pub fn new(method: impl Into<String>, params: Value) -> Self {
        Self {
            method: method.into(),
            params,
            session_id: None,
        }
    }
    pub fn to_session(
        method: impl Into<String>,
        params: Value,
        session_id: Option<String>,
    ) -> Self {
        Self {
            method: method.into(),
            params,
            session_id,
        }
    }
}

/// Event interceptor: given an event, return commands to send back
/// immediately (fire-and-forget). Used for Fetch-domain request
/// interception, where a paused request must be continued or failed as
/// soon as it is seen — including while another call is waiting for its
/// response, which is exactly when redirects and subresources arrive.
/// Also used to arm interception on auto-attached child targets
/// (service workers / workers) before they are released to run.
pub type EventInterceptor = Box<dyn FnMut(&CdpEvent) -> Vec<InterceptorCommand> + Send>;

/// Cap on auto-attached child sessions tracked per connection. A page
/// spawning workers without bound must not grow this set forever;
/// children past the cap are not tracked (their events are dropped in
/// flat mode, and the interceptor still sees the attach event).
/// Wire transport under a connection: WebSocket to the loopback
/// DevTools port (default), or one endpoint of the
/// `--remote-debugging-pipe` multiplexer (no listening socket).
enum Transport {
    Ws(WebSocket),
    Pipe(PipeEndpoint),
}

impl Transport {
    fn send_text(&mut self, text: &str) -> JxResult<()> {
        match self {
            Transport::Ws(ws) => ws.send_text(text),
            Transport::Pipe(ep) => ep.send_text(text),
        }
    }
    fn read_text(&mut self) -> JxResult<Option<String>> {
        match self {
            Transport::Ws(ws) => ws.read_text(),
            Transport::Pipe(ep) => ep.read_text(),
        }
    }
    fn set_read_timeout(&mut self, timeout: Option<Duration>) -> JxResult<()> {
        match self {
            Transport::Ws(ws) => ws.set_read_timeout(timeout),
            Transport::Pipe(ep) => ep.set_read_timeout(timeout),
        }
    }
    fn close(&mut self) {
        match self {
            Transport::Ws(ws) => ws.close(),
            Transport::Pipe(ep) => ep.close(),
        }
    }
}

const MAX_CHILD_SESSIONS: usize = 128;

/// Buffered events are capped: a page flooding console/network events
/// during a long call must not grow memory without bound. Oldest events
/// are dropped first (the network recorder is best-effort telemetry;
/// request interception happens before buffering, never through it).
const MAX_BUFFERED_EVENTS: usize = 4096;

/// A live CDP connection.
pub struct CdpConnection {
    transport: Transport,
    next_id: u64,
    events: VecDeque<CdpEvent>,
    interceptor: Option<EventInterceptor>,
    dropped_events: u64,
    /// Flat-mode session id (Target.attachToTarget with flatten) for
    /// targets that have no direct DevTools socket, e.g. pages inside
    /// a browser context. Outgoing commands carry it; incoming events
    /// for other sessions are dropped.
    session_id: Option<String>,
    /// Flat-mode child sessions (service workers, workers, iframes)
    /// auto-attached under this connection's session. Their events are
    /// ours; other sessions' events are dropped.
    child_sessions: std::collections::HashSet<String>,
}

impl std::fmt::Debug for CdpConnection {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("CdpConnection")
            .field("next_id", &self.next_id)
            .finish_non_exhaustive()
    }
}

impl CdpConnection {
    /// Connect to a target's `webSocketDebuggerUrl` (`ws://host:port/path`).
    pub fn connect(addr: SocketAddr, path: &str, timeout: Duration) -> JxResult<Self> {
        let ws = WebSocket::connect(addr, path, timeout)?;
        Ok(Self {
            transport: Transport::Ws(ws),
            next_id: 1,
            events: VecDeque::new(),
            interceptor: None,
            dropped_events: 0,
            session_id: None,
            child_sessions: std::collections::HashSet::new(),
        })
    }

    /// Connect directly to a page target's browser-level socket.
    pub fn connect_to_target(
        target: &CdpTarget,
        addr: SocketAddr,
        timeout: Duration,
    ) -> JxResult<Self> {
        let ws_url = target.web_socket_debugger_url.as_deref().ok_or_else(|| {
            JxError::protocol(format!("target {} has no webSocketDebuggerUrl", target.id))
        })?;
        let path = ws_url
            .strip_prefix("ws://")
            .and_then(|rest| rest.find('/').map(|i| &rest[i..]))
            .ok_or_else(|| JxError::protocol(format!("unsupported DevTools URL: {ws_url}")))?;
        Self::connect(addr, path, timeout)
    }

    /// Wrap one endpoint of a `--remote-debugging-pipe` hub. The
    /// endpoint starts at browser level; `attach_flat` routes it to a
    /// target session like a context-mode page connection.
    pub fn from_pipe(endpoint: PipeEndpoint) -> Self {
        Self {
            transport: Transport::Pipe(endpoint),
            next_id: 1,
            events: VecDeque::new(),
            interceptor: None,
            dropped_events: 0,
            session_id: None,
            child_sessions: std::collections::HashSet::new(),
        }
    }

    /// Whether this connection runs over the debugging pipe (no
    /// DevTools TCP listener exists for its browser).
    pub fn is_pipe(&self) -> bool {
        matches!(self.transport, Transport::Pipe(_))
    }

    /// Attach this (browser-level) connection to a target in flat mode
    /// and route all further commands/events through that session.
    pub fn attach_flat(&mut self, target_id: &str) -> JxResult<String> {
        let result = self.call(
            "Target.attachToTarget",
            json!({ "targetId": target_id, "flatten": true }),
        )?;
        let session_id = result
            .get("sessionId")
            .and_then(Value::as_str)
            .ok_or_else(|| JxError::protocol("attachToTarget returned no sessionId"))?
            .to_string();
        if let Transport::Pipe(ep) = &self.transport {
            ep.register_session(&session_id);
        }
        self.session_id = Some(session_id.clone());
        Ok(session_id)
    }

    fn envelope(&self, id: u64, method: &str, params: &Value) -> String {
        self.envelope_to(id, method, params, None)
    }

    fn envelope_to(
        &self,
        id: u64,
        method: &str,
        params: &Value,
        session_id: Option<&str>,
    ) -> String {
        let mut msg = json!({ "id": id, "method": method, "params": params });
        if let Some(sid) = session_id.or(self.session_id.as_deref()) {
            msg["sessionId"] = json!(sid);
        }
        msg.to_string()
    }

    /// Send a command to a specific flat-mode session (e.g. an
    /// auto-attached service worker) and wait for its response.
    /// `None` uses the connection's own session.
    pub fn call_to(
        &mut self,
        session_id: Option<&str>,
        method: &str,
        params: Value,
    ) -> JxResult<Value> {
        let id = self.next_id;
        self.next_id += 1;
        let msg = self.envelope_to(id, method, &params, session_id);
        self.transport.send_text(&msg)?;
        let deadline = std::time::Instant::now() + Duration::from_secs(60);
        loop {
            let text = match self.transport.read_text() {
                Ok(Some(text)) => text,
                Ok(None) => {
                    return Err(JxError::new(
                        ErrorKind::BrowserUnavailable,
                        "CDP socket closed while waiting for a response",
                    ))
                }
                Err(e) if e.kind == ErrorKind::Timeout && std::time::Instant::now() < deadline => {
                    continue
                }
                Err(e) => return Err(e),
            };
            let value: Value = serde_json::from_str(&text)?;
            if value.get("id").and_then(Value::as_u64) == Some(id) {
                if let Some(err) = value.get("error") {
                    return Err(JxError::protocol(format!(
                        "{method} failed: {}",
                        err.get("message")
                            .and_then(Value::as_str)
                            .unwrap_or("unknown CDP error")
                    ))
                    .with_details(err.clone()));
                }
                return Ok(value.get("result").cloned().unwrap_or(Value::Null));
            }
            if value.get("id").is_none() {
                self.push_event_value(&value);
            }
            // Responses to fire-and-forget commands are ignored.
        }
    }

    /// Fire-and-forget command to a specific flat-mode session.
    pub fn send_raw_to(
        &mut self,
        session_id: Option<&str>,
        method: &str,
        params: Value,
    ) -> JxResult<()> {
        let id = self.next_id;
        self.next_id += 1;
        let msg = self.envelope_to(id, method, &params, session_id);
        self.transport.send_text(&msg)
    }

    /// Send a CDP command and wait for its response.
    pub fn call(&mut self, method: &str, params: Value) -> JxResult<Value> {
        let mut results = self.call_many(&[(method, params)])?;
        Ok(results.pop().unwrap_or(Value::Null))
    }

    /// Send several CDP commands back-to-back and wait for every response,
    /// returning results in request order.
    ///
    /// Chromium executes commands on one connection in order, so a sequence
    /// whose steps do not depend on each other's results (domain enables,
    /// mouse move/press/release, key down/up) costs one round trip of waiting
    /// instead of one per step. Events arriving meanwhile are buffered as
    /// usual. On error every outstanding response is still drained first, so
    /// the connection stays in sync for the next caller.
    pub fn call_many(&mut self, commands: &[(&str, Value)]) -> JxResult<Vec<Value>> {
        let mut pending: std::collections::HashMap<u64, (usize, &str)> =
            std::collections::HashMap::with_capacity(commands.len());
        for (idx, (method, params)) in commands.iter().enumerate() {
            let id = self.next_id;
            self.next_id += 1;
            let msg = self.envelope(id, method, params);
            self.transport.send_text(&msg)?;
            pending.insert(id, (idx, method));
        }
        let mut results: Vec<Value> = vec![Value::Null; commands.len()];
        let mut first_error: Option<JxError> = None;
        // The socket carries a short read timeout (the connect timeout), so a
        // slow browser can make one read time out while the reply is still
        // coming. Keep waiting until a real deadline instead of failing.
        let deadline = std::time::Instant::now() + Duration::from_secs(60);
        while !pending.is_empty() {
            let text = match self.transport.read_text() {
                Ok(Some(text)) => text,
                Ok(None) => {
                    return Err(JxError::new(
                        ErrorKind::BrowserUnavailable,
                        "CDP socket closed while waiting for a response",
                    ))
                }
                Err(e) if e.kind == ErrorKind::Timeout && std::time::Instant::now() < deadline => {
                    continue
                }
                Err(e) => return Err(e),
            };
            let value: Value = serde_json::from_str(&text)?;
            if let Some(msg_id) = value.get("id").and_then(Value::as_u64) {
                let Some((idx, method)) = pending.remove(&msg_id) else {
                    // Response to a fire-and-forget command (send_raw) or one
                    // we did not send; ignore it.
                    continue;
                };
                if let Some(err) = value.get("error") {
                    if first_error.is_none() {
                        first_error = Some(
                            JxError::protocol(format!(
                                "{method} failed: {}",
                                err.get("message")
                                    .and_then(Value::as_str)
                                    .unwrap_or("unknown CDP error")
                            ))
                            .with_details(err.clone()),
                        );
                    }
                } else {
                    results[idx] = value.get("result").cloned().unwrap_or(Value::Null);
                }
                continue;
            }
            self.push_event_value(&value);
        }
        match first_error {
            Some(e) => Err(e),
            None => Ok(results),
        }
    }

    /// Send a command without waiting for the response. Useful for
    /// fire-and-forget actions such as `Page.close`.
    pub fn send_raw(&mut self, method: &str, params: Value) -> JxResult<()> {
        let id = self.next_id;
        self.next_id += 1;
        let msg = self.envelope(id, method, &params);
        self.transport.send_text(&msg)
    }

    /// Bound each transport read (call loops still enforce their
    /// own overall deadline). Used for pipe startup probing.
    pub fn set_read_timeout(&mut self, timeout: Duration) -> JxResult<()> {
        self.transport.set_read_timeout(Some(timeout))
    }

    /// Install the event interceptor (see [`EventInterceptor`]). Events it
    /// handles are still buffered for other consumers.
    pub fn set_interceptor(&mut self, interceptor: EventInterceptor) {
        self.interceptor = Some(interceptor);
    }

    /// Events dropped because the buffer was full.
    pub fn dropped_events(&self) -> u64 {
        self.dropped_events
    }

    fn push_event_value(&mut self, value: &Value) {
        let Some(method) = value.get("method").and_then(Value::as_str) else {
            return;
        };
        let event = CdpEvent {
            method: method.to_string(),
            params: value.get("params").cloned().unwrap_or(Value::Null),
            session_id: value
                .get("sessionId")
                .and_then(Value::as_str)
                .map(str::to_string),
        };
        // Track auto-attached children before filtering: the attach
        // event itself arrives on the parent session and names the
        // child session in its params.
        match event.method.as_str() {
            "Target.attachedToTarget" => {
                if let Some(child) = event.params.get("sessionId").and_then(Value::as_str) {
                    if self.child_sessions.len() < MAX_CHILD_SESSIONS {
                        self.child_sessions.insert(child.to_string());
                    }
                }
            }
            "Target.detachedFromTarget" => {
                if let Some(child) = event.params.get("sessionId").and_then(Value::as_str) {
                    self.child_sessions.remove(child);
                }
            }
            _ => {}
        }
        // Flat mode: events for other sessions are not ours, except
        // our own auto-attached children (service workers, workers).
        if let Some(sid) = &self.session_id {
            let ev_sid = event.session_id.as_deref();
            if ev_sid != Some(sid.as_str())
                && !ev_sid
                    .map(|c| self.child_sessions.contains(c))
                    .unwrap_or(false)
            {
                return;
            }
        }
        if let Some(interceptor) = self.interceptor.as_mut() {
            for cmd in interceptor(&event) {
                // Fire-and-forget: the response (if any) is ignored by the
                // call loop as an unknown id.
                let id = self.next_id;
                self.next_id += 1;
                let msg = self.envelope_to(id, &cmd.method, &cmd.params, cmd.session_id.as_deref());
                let _ = self.transport.send_text(&msg);
            }
        }
        if self.events.len() >= MAX_BUFFERED_EVENTS {
            self.events.pop_front();
            self.dropped_events += 1;
        }
        self.events.push_back(event);
    }

    /// Next event: buffered first, then read from the socket.
    /// `timeout` bounds the socket read; returns `Ok(None)` on timeout with no event.
    pub fn next_event(&mut self, timeout: Duration) -> JxResult<Option<CdpEvent>> {
        if let Some(ev) = self.events.pop_front() {
            return Ok(Some(ev));
        }
        self.transport.set_read_timeout(Some(timeout))?;
        let read = self.transport.read_text();
        // Restore a generous default for subsequent calls.
        self.transport
            .set_read_timeout(Some(Duration::from_secs(60)))?;
        match read {
            Ok(Some(text)) => {
                let value: Value = serde_json::from_str(&text)?;
                self.push_event_value(&value);
                Ok(self.events.pop_front())
            }
            Ok(None) => Err(JxError::new(
                ErrorKind::BrowserUnavailable,
                "CDP socket closed",
            )),
            Err(e) => {
                // A read timeout surfaces as ErrorKind::Timeout.
                if e.kind == ErrorKind::Timeout {
                    Ok(None)
                } else {
                    Err(e)
                }
            }
        }
    }

    /// Drain events that are already buffered.
    pub fn take_buffered_events(&mut self) -> Vec<CdpEvent> {
        self.events.drain(..).collect()
    }

    /// Put events back at the front of the queue, preserving their order.
    /// Used by callers that consumed events they did not want.
    pub fn requeue_events(&mut self, events: Vec<CdpEvent>) {
        for ev in events.into_iter().rev() {
            self.events.push_front(ev);
        }
    }

    /// Wait for the first event whose method matches any of `methods`,
    /// discarding other events (they remain available to the network engine
    /// only if it was draining them; see `wait_event_keep`).
    pub fn wait_event(&mut self, methods: &[&str], timeout: Duration) -> JxResult<CdpEvent> {
        let start = std::time::Instant::now();
        loop {
            let remaining = timeout.saturating_sub(start.elapsed());
            if remaining.is_zero() {
                return Err(JxError::new(
                    ErrorKind::Timeout,
                    format!("timed out waiting for CDP events {methods:?}"),
                ));
            }
            match self.next_event(remaining.min(Duration::from_millis(500)))? {
                Some(ev) if methods.contains(&ev.method.as_str()) => return Ok(ev),
                Some(_) => continue,
                None => continue,
            }
        }
    }

    /// Close the socket.
    pub fn close(&mut self) {
        self.transport.close();
    }
}
