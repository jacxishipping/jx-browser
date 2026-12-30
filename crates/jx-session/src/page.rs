//! One CDP page: navigation, inspection, actions, screenshot, network.

use jx_cdp::{CdpConnection, InterceptorCommand};
use jx_core::{
    BoundingBox, ElementInfo, ErrorKind, InteractiveQuery, JxError, JxResult, Locator,
    NetworkEvent, PdfOptions, ScreenshotFormat, ScreenshotOptions, TabId,
};
use jx_dom::dom::DEEP_JS;
use jx_dom::snapshot::{
    build_snapshot, build_snapshot_in, filter_snapshot, resolve_locator, resolve_locator_any,
    resolve_locator_wait, resolve_locator_wait_in, ElementSnapshot, LocatorOutcome,
};
use jx_network::routing::{RouteDecision, RouteRuleSet};
use jx_network::{policy::NavigationPolicy, recorder::NetworkRecorder};
use serde_json::{json, Value};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

/// Longest wait a caller may request. Waits hold the session lock, so
/// an unbounded timeout would wedge the session for every other call.
pub const MAX_WAIT_TIMEOUT: Duration = Duration::from_secs(120);
/// Recent-dialog ring size per page.
const MAX_DIALOG_RECORDS: usize = 100;
/// Dialog message / prompt truncation (chars) in records.
const MAX_DIALOG_TEXT_CHARS: usize = 500;
/// Frame-tree listing cap (pathological pages nest unboundedly).
pub const MAX_FRAMES: usize = 200;

/// Resolve an optional caller timeout against a default, bounded.
pub fn wait_timeout(timeout_ms: Option<u64>, default: Duration) -> JxResult<Duration> {
    match timeout_ms {
        None => Ok(default.min(MAX_WAIT_TIMEOUT)),
        Some(0) => Err(JxError::invalid_argument("timeout_ms must be at least 1")),
        Some(ms) if ms > MAX_WAIT_TIMEOUT.as_millis() as u64 => {
            Err(JxError::invalid_argument(format!(
                "timeout_ms must be at most {}",
                MAX_WAIT_TIMEOUT.as_millis()
            )))
        }
        Some(ms) => Ok(Duration::from_millis(ms)),
    }
}

/// What to do when a page opens a JavaScript dialog
/// (`alert`/`confirm`/`prompt`/`beforeunload`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum DialogPolicy {
    /// Accept: confirm returns true, prompt returns the configured
    /// prompt text (or the page's default), beforeunload leaves.
    Accept,
    /// Dismiss (default): confirm/prompt return false/null,
    /// beforeunload stays. A dialog never blocks the agent either
    /// way; it is answered as soon as Chromium reports it.
    #[default]
    Dismiss,
}

impl DialogPolicy {
    pub fn parse(s: &str) -> Option<Self> {
        match s {
            "accept" => Some(Self::Accept),
            "dismiss" => Some(Self::Dismiss),
            _ => None,
        }
    }
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Accept => "accept",
            Self::Dismiss => "dismiss",
        }
    }
}

/// Shared with the CDP event interceptor, which answers dialogs the
/// moment they open — including mid-click/evaluate, where no agent
/// call is pumping events explicitly.
#[derive(Debug)]
struct DialogState {
    policy: DialogPolicy,
    prompt_text: Option<String>,
    records: Vec<Value>,
    dropped: u64,
    started: Instant,
}

/// Screenshot clip bounds: finite, positive, capped like the
/// full-page capture so a clip cannot request an unbounded image.
fn validate_clip(clip: &BoundingBox) -> JxResult<()> {
    const MAX_CLIP_PX: f64 = 16384.0;
    let ok = [clip.x, clip.y, clip.width, clip.height]
        .iter()
        .all(|v| v.is_finite())
        && clip.width > 0.0
        && clip.height > 0.0
        && clip.width <= MAX_CLIP_PX
        && clip.height <= MAX_CLIP_PX
        && clip.x.abs() <= MAX_CLIP_PX
        && clip.y.abs() <= MAX_CLIP_PX;
    if ok {
        Ok(())
    } else {
        Err(JxError::invalid_argument(format!(
            "screenshot clip must be finite with width/height in (0, {MAX_CLIP_PX}]"
        )))
    }
}

/// Auto-attached child targets (service workers / workers) of this
/// page, shared with the CDP event interceptor. The interceptor arms
/// Fetch/Network/Runtime on each child before releasing it to run, so
/// service-worker and worker requests get the same SSRF policy and
/// route rules as page requests. `interception` mirrors
/// `set_fetch_interception` (raw-CDP trusted mode turns it off).
#[derive(Debug)]
struct ChildTargets {
    /// Child session ids with interception armed (bounded by the
    /// connection's child-session cap).
    armed: std::collections::HashSet<String>,
    interception: bool,
}

/// Child target types whose requests Fetch interception must cover.
/// Iframes are excluded: their requests already pause in the page's
/// Fetch session, and arming both would double-pause them.
fn child_needs_interception(target_type: &str) -> bool {
    matches!(target_type, "service_worker" | "worker" | "shared_worker")
}

fn truncate_chars(s: &str, max: usize) -> String {
    if s.chars().count() <= max {
        s.to_string()
    } else {
        let cut: String = s.chars().take(max).collect();
        format!("{cut}…")
    }
}

/// Element state awaited by `wait_for_selector`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SelectorState {
    Visible,
    Hidden,
    Attached,
    Detached,
}

impl SelectorState {
    pub fn parse(s: &str) -> Option<Self> {
        match s {
            "visible" => Some(Self::Visible),
            "hidden" => Some(Self::Hidden),
            "attached" => Some(Self::Attached),
            "detached" => Some(Self::Detached),
            _ => None,
        }
    }
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Visible => "visible",
            Self::Hidden => "hidden",
            Self::Attached => "attached",
            Self::Detached => "detached",
        }
    }
    fn matches(self, observed: &str) -> bool {
        match self {
            Self::Visible => observed == "visible",
            // Playwright semantics: hidden includes absent.
            Self::Hidden => observed == "hidden" || observed == "absent",
            Self::Attached => observed != "absent",
            Self::Detached => observed == "absent",
        }
    }
}

/// Page lifecycle state awaited by `wait_for_load_state`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LoadState {
    DomContentLoaded,
    Load,
    NetworkIdle,
}

impl LoadState {
    pub fn parse(s: &str) -> Option<Self> {
        match s {
            "domcontentloaded" | "dom_content_loaded" => Some(Self::DomContentLoaded),
            "load" => Some(Self::Load),
            "networkidle" | "network_idle" => Some(Self::NetworkIdle),
            _ => None,
        }
    }
    pub fn as_str(self) -> &'static str {
        match self {
            Self::DomContentLoaded => "domcontentloaded",
            Self::Load => "load",
            Self::NetworkIdle => "networkidle",
        }
    }
}

/// `*`-glob match over the whole string (URL patterns). Iterative
/// two-pointer matcher; inputs are length-bounded by callers.
pub fn glob_match(pattern: &str, text: &str) -> bool {
    let p: Vec<char> = pattern.chars().collect();
    let t: Vec<char> = text.chars().collect();
    let (mut pi, mut ti) = (0usize, 0usize);
    let (mut star, mut mark) = (usize::MAX, 0usize);
    while ti < t.len() {
        if pi < p.len() && p[pi] == t[ti] {
            pi += 1;
            ti += 1;
        } else if pi < p.len() && p[pi] == '*' {
            star = pi;
            mark = ti;
            pi += 1;
        } else if star != usize::MAX {
            pi = star + 1;
            mark += 1;
            ti = mark;
        } else {
            return false;
        }
    }
    while pi < p.len() && p[pi] == '*' {
        pi += 1;
    }
    pi == p.len()
}

/// A page (one CDP target).
#[derive(Debug)]
pub struct Page {
    pub id: TabId,
    pub target_id: String,
    pub conn: CdpConnection,
    pub recorder: NetworkRecorder,
    pub created_at: Instant,
    /// Every navigation is checked against this policy.
    pub policy: NavigationPolicy,
    pub navigation_timeout: Duration,
    pub action_timeout: Duration,
    dialog: Arc<Mutex<DialogState>>,
    /// Last compact snapshot and its id, for `since` diffs. Bounded:
    /// only the most recent snapshot is retained.
    last_compact: Option<jx_compress::CompactPage>,
    next_snapshot_id: u64,
    /// Bounded action trace for debugging agent runs (see `trace_bundle`).
    trace: Vec<Value>,
    /// Structured replayable steps (see `recording.rs`); sensitive
    /// values are placeholders, never stored.
    pub(crate) steps: Vec<Value>,
    pub(crate) placeholders: Vec<Value>,
    /// True while `replay` executes, so replayed steps are not
    /// re-recorded.
    pub(crate) replaying: bool,
    /// Session routing rules, shared with every tab and with the Fetch
    /// interceptor closure below.
    pub routes: RouteRuleSet,
    /// Bounded ring of page errors (exceptions + Log-domain errors).
    page_errors: Vec<Value>,
    page_errors_dropped: u64,
    /// Bounded console-message ring (oldest drop past capacity).
    /// `console_logs` drains it for the trace bundle; the query API
    /// reads it non-destructively by seq/level.
    console_ring: Vec<Value>,
    console_next_seq: u64,
    console_dropped: u64,
    /// Isolated-world execution contexts per frame id (bounded by the
    /// frame-tree cap; entries die with their frame and are recreated
    /// on demand after navigation).
    frame_contexts: std::collections::HashMap<String, i64>,
    /// Auto-attached service-worker/worker sessions (see ChildTargets).
    children: Arc<Mutex<ChildTargets>>,
    /// Tab lifecycle events observed on this page (main-frame
    /// navigations, crashes), drained by the session. Bounded.
    pending_tab_events: Vec<Value>,
    /// Init-script identifiers for imported storage-state
    /// localStorage, by origin, so a re-import replaces the script
    /// instead of accumulating stale values.
    pub(crate) storage_state_scripts: std::collections::BTreeMap<String, String>,
}

/// Page-error ring capacity; oldest drop past this.
pub const MAX_PAGE_ERRORS: usize = 200;
/// Console ring capacity; oldest drop past this (counted).
pub const MAX_CONSOLE_RING: usize = 500;

/// One frame from a live screencast.
#[derive(Debug, Clone)]
pub struct ScreencastFrame {
    /// Base64-encoded image data (JPEG or PNG as requested).
    pub data: String,
    /// CDP frame id that must be acknowledged before the next frame arrives.
    pub session_id: i64,
    /// Capture timestamp in seconds since the epoch, as reported by Chromium.
    pub timestamp: f64,
    pub device_width: u32,
    pub device_height: u32,
}

impl Page {
    pub fn new(
        target_id: String,
        conn: CdpConnection,
        policy: NavigationPolicy,
        navigation_timeout: Duration,
        action_timeout: Duration,
        routes: RouteRuleSet,
    ) -> Self {
        let mut conn = conn;
        // SSRF enforcement on *every* request, not just the initial goto:
        // redirects, subresources, form posts and page fetch() all pause in
        // the Fetch domain and are checked against the same policy before
        // Chromium connects. A request that arrives while no agent call is
        // pumping the socket simply stays paused (fail-closed) until the
        // next call processes it.
        let intercept_policy = policy.clone();
        let dialog = Arc::new(Mutex::new(DialogState {
            policy: DialogPolicy::default(),
            prompt_text: None,
            records: Vec::new(),
            dropped: 0,
            started: Instant::now(),
        }));
        let intercept_dialog = Arc::clone(&dialog);
        let intercept_routes = routes.clone();
        let children = Arc::new(Mutex::new(ChildTargets {
            armed: std::collections::HashSet::new(),
            interception: true,
        }));
        let intercept_children = Arc::clone(&children);
        conn.set_interceptor(Box::new(move |ev| {
            if ev.method == "Page.javascriptDialogOpening" {
                // Answer immediately, whatever call is in flight: an
                // unanswered dialog freezes the renderer and every
                // later evaluate/click with it.
                let kind = ev
                    .params
                    .get("type")
                    .and_then(Value::as_str)
                    .unwrap_or("alert")
                    .to_string();
                let mut state = intercept_dialog.lock().unwrap_or_else(|e| e.into_inner());
                let accept = state.policy == DialogPolicy::Accept;
                let mut params = json!({ "accept": accept });
                if accept && kind == "prompt" {
                    if let Some(text) = &state.prompt_text {
                        params["promptText"] = json!(text);
                    }
                }
                if state.records.len() >= MAX_DIALOG_RECORDS {
                    state.records.remove(0);
                    state.dropped += 1;
                }
                let record = json!({
                    "type": kind,
                    "message": truncate_chars(
                        ev.params.get("message").and_then(Value::as_str).unwrap_or(""),
                        MAX_DIALOG_TEXT_CHARS,
                    ),
                    "default_prompt": ev.params.get("defaultPrompt").and_then(Value::as_str)
                        .map(|d| truncate_chars(d, MAX_DIALOG_TEXT_CHARS)),
                    "url": truncate_chars(
                        &jx_network::redact::redact_url(
                            ev.params.get("url").and_then(Value::as_str).unwrap_or(""),
                        ),
                        MAX_DIALOG_TEXT_CHARS,
                    ),
                    "action": if accept { "accept" } else { "dismiss" },
                    "at_ms": state.started.elapsed().as_millis() as u64,
                });
                state.records.push(record);
                return vec![InterceptorCommand::new(
                    "Page.handleJavaScriptDialog",
                    params,
                )];
            }
            if ev.method == "Target.attachedToTarget" {
                // A child target (service worker, worker, iframe) is
                // paused waiting for the debugger (waitForDebuggerOnStart).
                // Arm interception on service workers/workers BEFORE
                // releasing them, so their very first fetch is already
                // policy-checked; release everything else immediately.
                let child_sid = ev
                    .params
                    .get("sessionId")
                    .and_then(Value::as_str)
                    .map(str::to_string);
                let target_type = ev
                    .params
                    .pointer("/targetInfo/type")
                    .and_then(Value::as_str)
                    .unwrap_or("");
                let mut cmds = Vec::new();
                if let Some(sid) = &child_sid {
                    if child_needs_interception(target_type) {
                        let mut state =
                            intercept_children.lock().unwrap_or_else(|e| e.into_inner());
                        if state.armed.len() < 128 {
                            state.armed.insert(sid.clone());
                        }
                        if state.interception {
                            cmds.push(InterceptorCommand::to_session(
                                "Fetch.enable",
                                json!({ "patterns": [{ "urlPattern": "*" }] }),
                                Some(sid.clone()),
                            ));
                        }
                        // Network/Runtime on the child: its requests and
                        // exceptions land in the same recorder/page-error
                        // stores as the page's.
                        cmds.push(InterceptorCommand::to_session(
                            "Network.enable",
                            json!({}),
                            Some(sid.clone()),
                        ));
                        cmds.push(InterceptorCommand::to_session(
                            "Runtime.enable",
                            json!({}),
                            Some(sid.clone()),
                        ));
                    }
                    cmds.push(InterceptorCommand::to_session(
                        "Runtime.runIfWaitingForDebugger",
                        json!({}),
                        Some(sid.clone()),
                    ));
                }
                return cmds;
            }
            if ev.method == "Target.detachedFromTarget" {
                if let Some(sid) = ev.params.get("sessionId").and_then(Value::as_str) {
                    intercept_children
                        .lock()
                        .unwrap_or_else(|e| e.into_inner())
                        .armed
                        .remove(sid);
                }
                return Vec::new();
            }
            if ev.method != "Fetch.requestPaused" {
                return Vec::new();
            }
            let Some(request_id) = ev.params.get("requestId").and_then(Value::as_str) else {
                return Vec::new();
            };
            let request_id = request_id.to_string();
            let url = ev
                .params
                .get("request")
                .and_then(|r| r.get("url"))
                .and_then(Value::as_str)
                .unwrap_or("");
            // Routing composes with the SSRF policy inside `decide`:
            // fulfill/abort are answered locally (no network), while
            // continue/no-match must still pass the policy check. A
            // route rule can therefore never allowlist a private URL.
            // The paused request may belong to the page or to an
            // auto-attached service worker/worker; answer on the
            // session it arrived on.
            let ev_sid = ev.session_id.clone();
            match intercept_routes.decide(url, &intercept_policy) {
                RouteDecision::Continue => vec![InterceptorCommand::to_session(
                    "Fetch.continueRequest",
                    json!({ "requestId": request_id }),
                    ev_sid,
                )],
                RouteDecision::Blocked(reason) => {
                    jx_core::log::warn(
                        "jx-session",
                        &format!(
                            "blocked request to {}: {reason}",
                            jx_network::redact::redact_url(url)
                        ),
                    );
                    vec![InterceptorCommand::to_session(
                        "Fetch.failRequest",
                        json!({
                            "requestId": request_id,
                            "errorReason": "BlockedByClient",
                        }),
                        ev_sid,
                    )]
                }
                RouteDecision::Abort { error_reason } => {
                    vec![InterceptorCommand::to_session(
                        "Fetch.failRequest",
                        json!({
                            "requestId": request_id,
                            "errorReason": error_reason,
                        }),
                        ev_sid,
                    )]
                }
                RouteDecision::Fulfill {
                    status,
                    headers,
                    body,
                } => {
                    let mut hdrs: Vec<Value> = headers
                        .iter()
                        .map(|(name, value)| json!({ "name": name, "value": value }))
                        .collect();
                    if !headers
                        .iter()
                        .any(|(n, _)| n.eq_ignore_ascii_case("content-type"))
                    {
                        hdrs.push(json!({
                            "name": "Content-Type",
                            "value": "text/plain; charset=utf-8"
                        }));
                    }
                    vec![InterceptorCommand::to_session(
                        "Fetch.fulfillRequest",
                        json!({
                            "requestId": request_id,
                            "responseCode": status,
                            "responseHeaders": hdrs,
                            "body": jx_core::hash::base64(body.as_bytes()),
                        }),
                        ev_sid,
                    )]
                }
            }
        }));
        Self {
            id: TabId::new(),
            target_id,
            conn,
            recorder: NetworkRecorder::new(1000),
            created_at: Instant::now(),
            policy,
            navigation_timeout,
            action_timeout,
            dialog,
            last_compact: None,
            next_snapshot_id: 1,
            trace: Vec::new(),
            steps: Vec::new(),
            placeholders: Vec::new(),
            replaying: false,
            routes,
            page_errors: Vec::new(),
            page_errors_dropped: 0,
            console_ring: Vec::new(),
            console_next_seq: 1,
            console_dropped: 0,
            frame_contexts: std::collections::HashMap::new(),
            children,
            pending_tab_events: Vec::new(),
            storage_state_scripts: std::collections::BTreeMap::new(),
        }
    }

    /// Enable the CDP domains the page uses. Idempotent per domain.
    pub fn enable_domains(&mut self) -> JxResult<()> {
        // Independent enables: pipeline them into one round trip of waiting.
        self.conn.call_many(&[
            ("Page.enable", json!({})),
            // Inspector.targetCrashed -> tab lifecycle events.
            ("Inspector.enable", json!({})),
            ("Runtime.enable", json!({})),
            ("Log.enable", json!({})),
            ("Network.enable", json!({})),
            (
                "Fetch.enable",
                json!({ "patterns": [{ "urlPattern": "*" }] }),
            ),
            // Auto-attach child targets (service workers, workers,
            // iframes) paused at start; the interceptor arms Fetch
            // interception on service workers/workers and releases
            // them, so SW/worker requests are SSRF-policy-checked and
            // route-ruled like page requests instead of bypassing both.
            (
                "Target.setAutoAttach",
                json!({
                    "autoAttach": true,
                    "waitForDebuggerOnStart": true,
                    "flatten": true,
                }),
            ),
        ])?;
        // Fetch does not pause WebSocket handshakes (verified Chrome
        // 159); guard the constructor via an init script instead.
        if let Some(script) = self.policy.websocket_guard_script() {
            self.conn.call(
                "Page.addScriptToEvaluateOnNewDocument",
                json!({ "source": script }),
            )?;
        }
        Ok(())
    }

    /// Enable/disable Fetch-domain SSRF interception on this page.
    ///
    /// Disabled while a raw CDP client (Browserless-compatible
    /// endpoint) drives the session: two Fetch clients on one target
    /// would each have to continue every paused request, and our
    /// connection only pumps during agent calls, so the external
    /// client's navigation would stall. Raw CDP mode is therefore
    /// trusted-operator mode without policy interception.
    pub fn set_fetch_interception(&mut self, enabled: bool) -> JxResult<()> {
        let armed: Vec<String> = {
            let mut state = self.children.lock().unwrap_or_else(|e| e.into_inner());
            state.interception = enabled;
            state.armed.iter().cloned().collect()
        };
        if enabled {
            self.conn.call(
                "Fetch.enable",
                json!({ "patterns": [{ "urlPattern": "*" }] }),
            )?;
            for sid in armed {
                let _ = self.conn.send_raw_to(
                    Some(&sid),
                    "Fetch.enable",
                    json!({ "patterns": [{ "urlPattern": "*" }] }),
                );
            }
        } else {
            self.conn.call("Fetch.disable", json!({}))?;
            for sid in armed {
                let _ = self
                    .conn
                    .send_raw_to(Some(&sid), "Fetch.disable", json!({}));
            }
        }
        Ok(())
    }

    /// Configure opt-in response-body capture for this page.
    /// Enabling also raises Chromium's Network buffer bounds (8 MiB
    /// total / 1 MiB per resource) so bodies survive until read;
    /// stored bodies are capped per-body and in total by the
    /// recorder (see `jx_network::recorder`).
    pub fn set_body_capture(&mut self, enabled: bool, max_body_bytes: usize) -> JxResult<()> {
        self.recorder.set_body_capture(enabled, max_body_bytes);
        if enabled {
            let params = json!({
                "maxTotalBufferSize": 8 * 1024 * 1024,
                "maxResourceBufferSize": 1024 * 1024,
            });
            self.conn.call("Network.enable", params.clone())?;
            let armed: Vec<String> = self
                .children
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .armed
                .iter()
                .cloned()
                .collect();
            for sid in armed {
                let _ = self
                    .conn
                    .send_raw_to(Some(&sid), "Network.enable", params.clone());
            }
        }
        Ok(())
    }

    pub fn body_capture(&self) -> (bool, usize) {
        self.recorder.body_capture()
    }

    /// Append to the bounded action trace (oldest entries drop past 1000).
    pub(crate) fn record(&mut self, action: &str, detail: Value) {
        if self.trace.len() >= 1000 {
            self.trace.remove(0);
        }
        self.trace.push(json!({
            "at_ms": self.created_at.elapsed().as_millis() as u64,
            "action": action,
            "detail": detail,
        }));
    }

    /// Action trace entries, oldest first.
    pub fn trace(&self) -> &[Value] {
        &self.trace
    }

    /// HAR 1.2 export of recorded network activity (redacted).
    pub fn har(&mut self) -> Value {
        self.drain_pumped();
        self.recorder.to_har()
    }

    /// One debugging bundle: action trace, current compact page,
    /// network HAR, console logs and a viewport screenshot (base64).
    /// Everything an operator needs to see what an agent did and what
    /// the page looked like, in one JSON document.
    pub fn trace_bundle(&mut self) -> JxResult<Value> {
        let compact = self.get_compact_page(&jx_compress::CompressOptions::default())?;
        let (shot, mime) = self.screenshot_base64(&ScreenshotOptions {
            format: ScreenshotFormat::Jpeg,
            quality: 70,
            ..Default::default()
        })?;
        let har = self.har();
        Ok(json!({
            "url": compact.url,
            "title": compact.title,
            "snapshot_id": compact.snapshot_id,
            "trace": self.trace,
            "compact": serde_json::to_value(&compact).unwrap_or(Value::Null),
            "har": har,
            "console": self.console_logs(),
            "page_errors": self.page_errors(),
            "screenshot": { "mime": mime, "base64": shot },
        }))
    }

    // ----- Navigation -----

    /// Navigate and wait for the load event. Rejects URLs the policy blocks.
    pub fn goto(&mut self, url: &str) -> JxResult<()> {
        // A fulfill/abort route answers this navigation locally in the
        // Fetch domain; it never reaches the network, so the policy
        // pre-check does not apply (mocking a private/nonexistent URL
        // grants no access to anything real). Continue rules and
        // unmatched URLs keep the full check, here and per-request.
        if !self.routes.answers_locally(url) {
            match self.policy.check(url) {
                jx_network::CheckOutcome::Allow => {}
                jx_network::CheckOutcome::Block(reason) => {
                    return Err(JxError::new(
                        ErrorKind::PermissionDenied,
                        format!("navigation blocked: {reason}"),
                    )
                    .with_details(json!({ "url": jx_network::redact::redact_url(url) })));
                }
            }
        }
        let result = self.conn.call("Page.navigate", json!({ "url": url }))?;
        if let Some(err) = result.get("errorText").and_then(Value::as_str) {
            return Err(JxError::new(
                ErrorKind::NavigationFailed,
                format!("navigation to {url} failed: {err}"),
            ));
        }
        let redacted = jx_network::redact::redact_url(url);
        self.record("goto", json!({ "url": redacted }));
        let step_url = if redacted == url {
            url.to_string()
        } else {
            // Credential-bearing URL: the recording gets a
            // placeholder, never the original or a broken redaction.
            self.placeholder("url")
        };
        self.record_step(json!({ "action": "goto", "url": step_url }));
        self.wait_loaded()
    }

    fn wait_loaded(&mut self) -> JxResult<()> {
        let deadline = Instant::now() + self.navigation_timeout;
        let mut ready = false;
        while Instant::now() < deadline {
            let remaining = deadline
                .saturating_duration_since(Instant::now())
                .min(Duration::from_millis(500));
            match self.conn.next_event(remaining) {
                Ok(Some(ev)) => {
                    self.observe_event(&ev);
                    // Dialogs are answered by the event interceptor
                    // the moment they open; nothing to do here.
                    if ev.method == "Page.loadEventFired" {
                        ready = true;
                    }
                }
                Ok(None) => {}
                Err(e) if e.kind == ErrorKind::BrowserUnavailable => return Err(e),
                Err(_) => {}
            }
            if ready {
                // Give late subresources a moment, then stop.
                return Ok(());
            }
        }
        Err(JxError::new(
            ErrorKind::Timeout,
            format!(
                "page did not finish loading within {:?}",
                self.navigation_timeout
            ),
        ))
    }

    pub fn back(&mut self) -> JxResult<()> {
        self.record_step(json!({ "action": "back" }));
        self.history(-1)
    }

    pub fn forward(&mut self) -> JxResult<()> {
        self.record_step(json!({ "action": "forward" }));
        self.history(1)
    }

    fn history(&mut self, delta: i64) -> JxResult<()> {
        // Ask Chromium for the navigation history instead of evaluating
        // history.back()/forward() and sleeping: the target entry is known
        // up front, a missing entry fails immediately, and completion is
        // detected from the load event or the URL+readyState landing.
        let hist = self.conn.call("Page.getNavigationHistory", json!({}))?;
        let current = hist
            .get("currentIndex")
            .and_then(Value::as_i64)
            .unwrap_or(0);
        let entries = hist
            .get("entries")
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default();
        let target = current + delta;
        let entry = entries.get(target as usize).ok_or_else(|| {
            JxError::invalid_argument(if delta < 0 {
                "no page to go back to"
            } else {
                "no page to go forward to"
            })
        })?;
        let entry_id = entry.get("id").and_then(Value::as_i64).unwrap_or(0);
        let target_url = entry
            .get("url")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_string();
        self.conn.call(
            "Page.navigateToHistoryEntry",
            json!({ "entryId": entry_id }),
        )?;
        self.wait_history_landed(&target_url)
    }

    /// Wait for a history navigation to land. Same-document entries never
    /// fire `Page.loadEventFired`, so also accept the target URL being
    /// current with `readyState === 'complete'`.
    fn wait_history_landed(&mut self, target_url: &str) -> JxResult<()> {
        let deadline = Instant::now() + self.navigation_timeout;
        loop {
            match self.conn.next_event(Duration::from_millis(100)) {
                Ok(Some(ev)) => {
                    self.observe_event(&ev);
                    if ev.method == "Page.loadEventFired" {
                        return Ok(());
                    }
                }
                Ok(None) => {}
                Err(e) if e.kind == ErrorKind::BrowserUnavailable => return Err(e),
                Err(_) => {}
            }
            if let Ok(v) =
                jx_dom::dom::evaluate(&mut self.conn, "[location.href, document.readyState]")
            {
                let landed = v
                    .as_array()
                    .map(|a| {
                        a.first().and_then(Value::as_str) == Some(target_url)
                            && a.get(1).and_then(Value::as_str) == Some("complete")
                    })
                    .unwrap_or(false);
                if landed {
                    return Ok(());
                }
            }
            if Instant::now() >= deadline {
                return Err(JxError::new(
                    ErrorKind::Timeout,
                    format!(
                        "history navigation did not finish within {:?}",
                        self.navigation_timeout
                    ),
                ));
            }
        }
    }

    pub fn reload(&mut self) -> JxResult<()> {
        self.record_step(json!({ "action": "reload" }));
        self.conn.call("Page.reload", json!({}))?;
        self.wait_loaded()
    }

    /// Wait until `document.readyState === 'complete'` or timeout.
    pub fn wait_for_load_state(&mut self) -> JxResult<()> {
        self.wait_loaded()
    }

    /// Wait until `predicate` (a JS boolean expression) is truthy.
    pub fn wait_for_function(&mut self, expression: &str) -> JxResult<()> {
        let deadline = Instant::now() + self.action_timeout;
        loop {
            let v = jx_dom::dom::evaluate(&mut self.conn, expression)?;
            if v.as_bool().unwrap_or(false) {
                return Ok(());
            }
            if Instant::now() >= deadline {
                return Err(JxError::new(
                    ErrorKind::Timeout,
                    format!(
                        "condition not met within {:?}: {expression}",
                        self.action_timeout
                    ),
                ));
            }
            std::thread::sleep(Duration::from_millis(50));
        }
    }

    /// Wait until the URL matches `pattern` (substring, or `*`-glob
    /// over the whole URL when it contains `*`).
    pub fn wait_for_url(&mut self, pattern: &str) -> JxResult<()> {
        self.wait_for_url_timeout(pattern, self.action_timeout)
            .map(|_| ())
    }

    fn bounded_input(value: &str, what: &str, max_chars: usize) -> JxResult<()> {
        if value.is_empty() {
            return Err(JxError::invalid_argument(format!(
                "{what} must not be empty"
            )));
        }
        if value.chars().count() > max_chars {
            return Err(JxError::invalid_argument(format!(
                "{what} must be at most {max_chars} chars"
            )));
        }
        Ok(())
    }

    /// Poll `probe` until it reports a match or `timeout` expires.
    /// Probe returns (matched, last observed state, extra fields).
    /// Transient page errors (navigation destroying the context)
    /// become the last observed state instead of failing the wait;
    /// invalid arguments and a dead browser fail immediately. The
    /// timeout error names what was awaited and the last state.
    fn wait_poll<F>(&mut self, awaited: &str, timeout: Duration, mut probe: F) -> JxResult<Value>
    where
        F: FnMut(&mut Self) -> JxResult<(bool, String, Value)>,
    {
        let started = Instant::now();
        let deadline = started + timeout;
        let mut last_state: String;
        loop {
            match probe(self) {
                Ok((true, state, extra)) => {
                    let mut out = json!({
                        "matched": true,
                        "awaited": awaited,
                        "state": state,
                        "elapsed_ms": started.elapsed().as_millis() as u64,
                        "timeout_ms": timeout.as_millis() as u64,
                    });
                    if let (Some(out), Some(extra)) = (out.as_object_mut(), extra.as_object()) {
                        for (k, v) in extra {
                            out.insert(k.clone(), v.clone());
                        }
                    }
                    return Ok(out);
                }
                Ok((false, state, _)) => last_state = state,
                Err(e)
                    if matches!(
                        e.kind,
                        ErrorKind::InvalidArgument | ErrorKind::BrowserUnavailable
                    ) =>
                {
                    return Err(e)
                }
                Err(e) => last_state = truncate_chars(&format!("error: {}", e.message), 200),
            }
            if Instant::now() >= deadline {
                return Err(JxError::new(
                    ErrorKind::Timeout,
                    format!(
                        "timed out after {}ms waiting for {awaited}; last observed state: {}",
                        timeout.as_millis(),
                        if last_state.is_empty() {
                            "not yet observed"
                        } else {
                            &last_state
                        }
                    ),
                )
                .with_details(json!({
                    "awaited": awaited,
                    "last_state": last_state,
                    "timeout_ms": timeout.as_millis() as u64,
                })));
            }
            std::thread::sleep(
                Duration::from_millis(50).min(deadline.saturating_duration_since(Instant::now())),
            );
        }
    }

    /// Wait for a CSS selector to reach `state`
    /// (visible/hidden/attached/detached; hidden includes absent).
    pub fn wait_for_selector(
        &mut self,
        selector: &str,
        state: SelectorState,
        timeout: Duration,
    ) -> JxResult<Value> {
        Self::bounded_input(selector, "selector", 2048)?;
        self.record_step(json!({
            "action": "wait_for_selector", "selector": selector, "state": state.as_str(),
        }));
        self.record(
            "wait_for_selector",
            json!({ "selector": selector, "state": state.as_str() }),
        );
        let expr = format!(
            "(() => {{ {DEEP_JS} let el; try {{ el = deepQuery({sel}); }} catch (e) {{ return {{ error: 'invalid_selector' }}; }} \
             if (!el) return {{ state: 'absent' }}; \
             const r = el.getBoundingClientRect(); const cs = getComputedStyle(el); \
             const visible = r.width > 0 && r.height > 0 && cs.display !== 'none' \
               && cs.visibility !== 'hidden' && cs.opacity !== '0'; \
             return {{ state: visible ? 'visible' : 'hidden', tag: el.tagName.toLowerCase() }}; }})()",
            sel = serde_json::to_string(selector)?
        );
        let awaited = format!("selector {selector:?} to be {}", state.as_str());
        self.wait_poll(&awaited, timeout, |page| {
            let v = jx_dom::dom::evaluate(&mut page.conn, &expr)?;
            if v.get("error").and_then(Value::as_str) == Some("invalid_selector") {
                return Err(JxError::invalid_argument(format!(
                    "invalid CSS selector: {selector}"
                )));
            }
            let observed = v
                .get("state")
                .and_then(Value::as_str)
                .unwrap_or("absent")
                .to_string();
            let extra = json!({ "selector": selector, "tag": v.get("tag").cloned().unwrap_or(Value::Null) });
            Ok((state.matches(&observed), observed, extra))
        })
    }

    /// Wait for visible text to appear (substring; case-insensitive
    /// unless `case_sensitive`), optionally scoped to a selector.
    pub fn wait_for_text(
        &mut self,
        text: &str,
        selector: Option<&str>,
        case_sensitive: bool,
        timeout: Duration,
    ) -> JxResult<Value> {
        Self::bounded_input(text, "text", 4096)?;
        if let Some(sel) = selector {
            Self::bounded_input(sel, "selector", 2048)?;
        }
        // Never record the awaited text itself: it may be sensitive.
        let text_ph = self.placeholder("wait_text");
        self.record_step(json!({
            "action": "wait_for_text", "text": text_ph, "selector": selector,
            "case_sensitive": case_sensitive,
        }));
        self.record(
            "wait_for_text",
            json!({ "chars": text.chars().count(), "selector": selector }),
        );
        let expr = format!(
            "(() => {{ {DEEP_JS} let el = document.body; \
             if ({sel} !== null) {{ try {{ el = deepQuery({sel}); }} catch (e) {{ return {{ error: 'invalid_selector' }}; }} \
               if (!el) return {{ state: 'scope_absent' }}; }} \
             const hay = el ? deepText(el) : ''; \
             const found = {cs} ? hay.includes({needle}) \
               : hay.toLowerCase().includes({needle}.toLowerCase()); \
             return {{ state: found ? 'present' : 'absent', text_length: hay.length }}; }})()",
            sel = serde_json::to_string(&selector)?,
            needle = serde_json::to_string(text)?,
            cs = case_sensitive,
        );
        let awaited = match selector {
            Some(sel) => format!("text ({} chars) within {sel:?}", text.chars().count()),
            None => format!("text ({} chars) on the page", text.chars().count()),
        };
        self.wait_poll(&awaited, timeout, |page| {
            let v = jx_dom::dom::evaluate(&mut page.conn, &expr)?;
            if v.get("error").and_then(Value::as_str) == Some("invalid_selector") {
                return Err(JxError::invalid_argument(format!(
                    "invalid CSS selector: {}",
                    selector.unwrap_or_default()
                )));
            }
            let observed = v
                .get("state")
                .and_then(Value::as_str)
                .unwrap_or("absent")
                .to_string();
            let extra =
                json!({ "text_length": v.get("text_length").cloned().unwrap_or(Value::Null) });
            Ok((observed == "present", observed, extra))
        })
    }

    /// Wait for the URL to match `pattern`: substring, or `*`-glob
    /// over the whole URL when the pattern contains `*`.
    pub fn wait_for_url_timeout(&mut self, pattern: &str, timeout: Duration) -> JxResult<Value> {
        Self::bounded_input(pattern, "url pattern", 2048)?;
        // Patterns can carry tokens; record length only.
        let pattern_ph = self.placeholder("wait_url");
        self.record_step(json!({ "action": "wait_for_url", "pattern": pattern_ph }));
        self.record(
            "wait_for_url",
            json!({ "pattern_chars": pattern.chars().count() }),
        );
        let glob = pattern.contains('*');
        let awaited = format!(
            "url to match {} pattern ({} chars)",
            if glob { "glob" } else { "substring" },
            pattern.chars().count()
        );
        self.wait_poll(&awaited, timeout, |page| {
            let url = page.url()?;
            let matched = if glob {
                glob_match(pattern, &url)
            } else {
                url.contains(pattern)
            };
            let state = truncate_chars(&jx_network::redact::redact_url(&url), 300);
            Ok((
                matched,
                state,
                json!({ "url": jx_network::redact::redact_url(&url) }),
            ))
        })
    }

    /// Wait for a lifecycle state. `networkidle` means no in-flight
    /// requests observed by the network recorder for a continuous
    /// 500 ms (requests that started before the recorder saw them,
    /// and long-lived WebSockets, do not count).
    pub fn wait_for_load_state_timeout(
        &mut self,
        state: LoadState,
        timeout: Duration,
    ) -> JxResult<Value> {
        self.record("wait_for_load_state", json!({ "state": state.as_str() }));
        self.record_step(json!({
            "action": "wait_for_load_state", "state": state.as_str(),
        }));
        let awaited = format!("load state {}", state.as_str());
        let mut idle_since: Option<Instant> = None;
        self.wait_poll(&awaited, timeout, |page| {
            let ready = jx_dom::dom::evaluate(&mut page.conn, "document.readyState")?
                .as_str()
                .unwrap_or_default()
                .to_string();
            match state {
                LoadState::DomContentLoaded => Ok((
                    ready == "interactive" || ready == "complete",
                    ready.clone(),
                    json!({ "ready_state": ready }),
                )),
                LoadState::Load => Ok((
                    ready == "complete",
                    ready.clone(),
                    json!({ "ready_state": ready }),
                )),
                LoadState::NetworkIdle => {
                    // Events buffered during the evaluate above carry
                    // request starts/finishes; fold them in first.
                    for ev in page.conn.take_buffered_events() {
                        page.observe_event(&ev);
                    }
                    let inflight = page.recorder.inflight_count();
                    let now = Instant::now();
                    if inflight == 0 {
                        let since = *idle_since.get_or_insert(now);
                        let idle_ms = now.duration_since(since).as_millis() as u64;
                        Ok((
                            idle_ms >= 500,
                            format!("{ready}, 0 in-flight for {idle_ms}ms"),
                            json!({ "ready_state": ready, "inflight": 0, "idle_ms": idle_ms }),
                        ))
                    } else {
                        idle_since = None;
                        Ok((
                            false,
                            format!("{ready}, {inflight} in-flight"),
                            json!({ "ready_state": ready, "inflight": inflight }),
                        ))
                    }
                }
            }
        })
    }

    // ----- JavaScript dialogs -----

    /// Set how dialogs on this page are answered. `prompt_text`
    /// replaces any previous one (None clears it) and is used only
    /// when accepting a `prompt`. The text itself is never returned
    /// by [`Page::dialogs`] or recorded in the trace.
    pub fn set_dialog_policy(&mut self, policy: DialogPolicy, prompt_text: Option<String>) {
        let prompt_ph = prompt_text
            .as_ref()
            .map(|_| self.placeholder("prompt_text"));
        self.record_step(json!({
            "action": "set_dialog_policy", "policy": policy.as_str(),
            "prompt_text": prompt_ph,
        }));
        self.record(
            "set_dialog_policy",
            json!({ "policy": policy.as_str(), "prompt_text": prompt_text.is_some() }),
        );
        let mut state = self.dialog.lock().unwrap_or_else(|e| e.into_inner());
        state.policy = policy;
        state.prompt_text = prompt_text;
    }

    /// Inherit the session dialog policy on a new tab without
    /// recording a step (the agent didn't take this action here).
    pub(crate) fn inherit_dialog_policy(
        &mut self,
        policy: DialogPolicy,
        prompt_text: Option<String>,
    ) {
        let mut state = self.dialog.lock().unwrap_or_else(|e| e.into_inner());
        state.policy = policy;
        state.prompt_text = prompt_text;
    }

    pub fn dialog_policy(&self) -> DialogPolicy {
        self.dialog.lock().unwrap_or_else(|e| e.into_inner()).policy
    }

    /// Recent dialogs on this page (bounded ring), oldest first, with
    /// the current policy. Pumps the socket briefly first so a dialog
    /// that opened while no call was in flight is answered/recorded.
    pub fn dialogs(&mut self) -> Value {
        for ev in self.conn.take_buffered_events() {
            self.observe_event(&ev);
        }
        for _ in 0..20 {
            match self.conn.next_event(Duration::from_millis(10)) {
                Ok(Some(ev)) => {
                    self.observe_event(&ev);
                }
                _ => break,
            }
        }
        let state = self.dialog.lock().unwrap_or_else(|e| e.into_inner());
        json!({
            "policy": state.policy.as_str(),
            "prompt_text_set": state.prompt_text.is_some(),
            "dialogs": state.records,
            "dropped": state.dropped,
        })
    }

    // ----- Frames (iframes) -----

    /// Frame tree of the active tab, flattened: id, parent_id, name,
    /// redacted url, main flag, depth. Bounded; `truncated` counts
    /// frames past the cap. Frame ids are CDP frame ids, stable until
    /// the frame navigates/removes — re-list after navigation.
    pub fn frames(&mut self) -> JxResult<Value> {
        let tree = self.conn.call("Page.getFrameTree", json!({}))?;
        let mut out: Vec<Value> = Vec::new();
        let mut truncated = 0usize;
        fn walk(
            node: &Value,
            parent: Option<&str>,
            depth: usize,
            out: &mut Vec<Value>,
            truncated: &mut usize,
        ) {
            let frame = node.get("frame").cloned().unwrap_or(Value::Null);
            let id = frame
                .get("id")
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_string();
            if out.len() >= MAX_FRAMES {
                *truncated += 1;
            } else {
                out.push(json!({
                    "id": id,
                    "parent_id": parent,
                    "name": frame.get("name").and_then(Value::as_str).unwrap_or_default(),
                    "url": jx_network::redact::redact_url(
                        frame.get("url").and_then(Value::as_str).unwrap_or_default(),
                    ),
                    "main": parent.is_none(),
                    "depth": depth,
                }));
            }
            if let Some(children) = node.get("childFrames").and_then(Value::as_array) {
                for child in children {
                    walk(child, Some(&id), depth + 1, out, truncated);
                }
            }
        }
        if let Some(root) = tree.get("frameTree") {
            walk(root, None, 0, &mut out, &mut truncated);
        }
        Ok(json!({ "frames": out, "truncated": truncated }))
    }

    fn frame_entry(&mut self, frame_id: &str) -> JxResult<Value> {
        Self::bounded_input(frame_id, "frame_id", 256)?;
        let listing = self.frames()?;
        listing
            .get("frames")
            .and_then(Value::as_array)
            .and_then(|frames| {
                frames
                    .iter()
                    .find(|f| f.get("id").and_then(Value::as_str) == Some(frame_id))
                    .cloned()
            })
            .ok_or_else(|| {
                JxError::invalid_argument(format!(
                    "unknown frame_id {frame_id:?}; list frames again (ids change on navigation)"
                ))
            })
    }

    /// Isolated-world execution context for a frame. The isolated
    /// world shares the frame's DOM (snapshot/locator/focus work) but
    /// not its JS globals. Same-process frames and, where Chromium
    /// allows, cross-origin frames are reached this way; a frame
    /// Chromium refuses (detached, or an out-of-process frame without
    /// an attachable context) errors explicitly instead of silently
    /// acting on the main frame.
    fn frame_context(&mut self, frame_id: &str) -> JxResult<i64> {
        if let Some(id) = self.frame_contexts.get(frame_id) {
            return Ok(*id);
        }
        self.frame_entry(frame_id)?;
        let result = self.conn.call(
            "Page.createIsolatedWorld",
            json!({ "frameId": frame_id, "worldName": "jx-browser" }),
        )?;
        let context_id = result
            .get("executionContextId")
            .and_then(Value::as_i64)
            .ok_or_else(|| {
                JxError::new(
                    ErrorKind::Protocol,
                    format!("no execution context for frame {frame_id}"),
                )
            })?;
        if self.frame_contexts.len() >= MAX_FRAMES {
            self.frame_contexts.clear();
        }
        self.frame_contexts.insert(frame_id.to_string(), context_id);
        Ok(context_id)
    }

    /// Evaluate in a frame, recreating the isolated world once if the
    /// frame navigated and destroyed the cached context.
    fn evaluate_in_frame(&mut self, frame_id: &str, expression: &str) -> JxResult<Value> {
        let context_id = self.frame_context(frame_id)?;
        match jx_dom::dom::evaluate_in(&mut self.conn, expression, Some(context_id)) {
            Ok(v) => Ok(v),
            Err(e) => {
                self.frame_contexts.remove(frame_id);
                let context_id = self.frame_context(frame_id)?;
                let _ = e;
                jx_dom::dom::evaluate_in(&mut self.conn, expression, Some(context_id))
            }
        }
    }

    /// Offset of a frame's viewport origin in the main viewport:
    /// sum over ancestors of each frame element's border-box position
    /// plus its border widths. Scrolls each frame element into view
    /// first so coordinates are click-ready.
    fn frame_offset(&mut self, frame_id: &str) -> JxResult<(f64, f64)> {
        let listing = self.frames()?;
        let frames = listing
            .get("frames")
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default();
        let parent_of = |id: &str| -> Option<String> {
            frames
                .iter()
                .find(|f| f.get("id").and_then(Value::as_str) == Some(id))
                .and_then(|f| {
                    f.get("parent_id")
                        .and_then(Value::as_str)
                        .map(str::to_string)
                })
        };
        // Chain from the frame up to (excluding) the main frame.
        let mut chain: Vec<String> = Vec::new();
        let mut current = frame_id.to_string();
        while let Some(parent) = parent_of(&current) {
            chain.push(current.clone());
            current = parent;
            if chain.len() > 32 {
                return Err(JxError::new(
                    ErrorKind::Protocol,
                    "frame nesting deeper than 32",
                ));
            }
        }
        if chain.is_empty() {
            return Ok((0.0, 0.0)); // main frame
        }
        let (mut ox, mut oy) = (0.0, 0.0);
        // Outermost first so scrollIntoView settles before inner reads.
        for id in chain.iter().rev() {
            let owner = self
                .conn
                .call("DOM.getFrameOwner", json!({ "frameId": id }))?;
            let backend = owner
                .get("backendNodeId")
                .and_then(Value::as_i64)
                .ok_or_else(|| {
                    JxError::new(
                        ErrorKind::Protocol,
                        format!("no owner element for frame {id}"),
                    )
                })?;
            let parent = parent_of(id);
            let mut params = json!({ "backendNodeId": backend });
            if let Some(parent_id) = &parent {
                let parent_is_main = parent_of(parent_id).is_none();
                if !parent_is_main {
                    params["executionContextId"] = json!(self.frame_context(parent_id)?);
                }
            }
            let resolved = self.conn.call("DOM.resolveNode", params)?;
            let object_id = resolved
                .get("object")
                .and_then(|o| o.get("objectId"))
                .and_then(Value::as_str)
                .ok_or_else(|| {
                    JxError::new(
                        ErrorKind::Protocol,
                        format!("could not resolve owner element for frame {id}"),
                    )
                })?
                .to_string();
            let rect = self.conn.call(
                "Runtime.callFunctionOn",
                json!({
                    "objectId": object_id,
                    "functionDeclaration": "function() { this.scrollIntoView({block:'center', inline:'center'}); const r = this.getBoundingClientRect(); return [r.x + this.clientLeft, r.y + this.clientTop]; }",
                    "returnByValue": true,
                }),
            )?;
            let pair = rect
                .get("result")
                .and_then(|r| r.get("value"))
                .and_then(Value::as_array)
                .cloned()
                .unwrap_or_default();
            ox += pair.first().and_then(Value::as_f64).unwrap_or(0.0);
            oy += pair.get(1).and_then(Value::as_f64).unwrap_or(0.0);
        }
        Ok((ox, oy))
    }

    fn offset_snapshot(&mut self, frame_id: &str, snap: &mut ElementSnapshot) -> JxResult<()> {
        let (ox, oy) = self.frame_offset(frame_id)?;
        if ox != 0.0 || oy != 0.0 {
            for el in &mut snap.elements {
                if let Some(b) = &mut el.bounding_box {
                    b.x += ox;
                    b.y += oy;
                }
            }
        }
        Ok(())
    }

    /// Interactive-element snapshot inside a frame. Bounding boxes
    /// are main-viewport coordinates (frame offset applied).
    pub fn snapshot_frame(&mut self, frame_id: &str) -> JxResult<ElementSnapshot> {
        self.frame_entry(frame_id)?;
        let context_id = self.frame_context(frame_id)?;
        let mut snap = match build_snapshot_in(&mut self.conn, Some(context_id)) {
            Ok(s) => s,
            Err(_) => {
                self.frame_contexts.remove(frame_id);
                let context_id = self.frame_context(frame_id)?;
                build_snapshot_in(&mut self.conn, Some(context_id))?
            }
        };
        self.offset_snapshot(frame_id, &mut snap)?;
        Ok(snap)
    }

    pub fn get_interactive_elements_frame(
        &mut self,
        frame_id: &str,
        query: &InteractiveQuery,
    ) -> JxResult<Vec<ElementInfo>> {
        let snap = self.snapshot_frame(frame_id)?;
        Ok(filter_snapshot(&snap, query))
    }

    /// Compact page for a frame. Snapshot diffs (`since`) are a
    /// main-frame feature; frame snapshots carry `snapshot_id` 0.
    pub fn get_compact_page_frame(
        &mut self,
        frame_id: &str,
        opts: &jx_compress::CompressOptions,
    ) -> JxResult<jx_compress::CompactPage> {
        let snap = self.snapshot_frame(frame_id)?;
        let mut page = jx_compress::compress(&snap, opts);
        page.snapshot_id = 0;
        Ok(page)
    }

    /// Visible text inside a frame (optionally scoped to a selector).
    pub fn text_frame(&mut self, frame_id: &str, selector: Option<&str>) -> JxResult<String> {
        self.frame_entry(frame_id)?;
        let context_id = self.frame_context(frame_id)?;
        match jx_dom::dom::get_text_in(&mut self.conn, selector, Some(context_id)) {
            Ok(t) => Ok(t),
            Err(e) if e.kind == ErrorKind::ElementNotFound => Err(e),
            Err(_) => {
                self.frame_contexts.remove(frame_id);
                let context_id = self.frame_context(frame_id)?;
                jx_dom::dom::get_text_in(&mut self.conn, selector, Some(context_id))
            }
        }
    }

    /// Structured extraction inside a frame (see
    /// [`super::extract`]): declarative schema, per-field errors,
    /// shadow-piercing scoped locators.
    pub fn extract_frame(&mut self, frame_id: &str, fields: &Value) -> JxResult<Value> {
        self.frame_entry(frame_id)?;
        let context_id = self.frame_context(frame_id)?;
        match super::extract::extract(&mut self.conn, fields, Some(context_id)) {
            Ok(v) => Ok(v),
            Err(e) if e.kind == ErrorKind::InvalidArgument => Err(e),
            Err(_) => {
                self.frame_contexts.remove(frame_id);
                let context_id = self.frame_context(frame_id)?;
                super::extract::extract(&mut self.conn, fields, Some(context_id))
            }
        }
    }

    /// Click an element inside a frame with real mouse events at
    /// main-viewport coordinates.
    pub fn click_frame(&mut self, frame_id: &str, locator: &Locator) -> JxResult<LocatorOutcome> {
        self.record(
            "click_frame",
            json!({ "frame_id": frame_id, "locator": locator.describe() }),
        );
        self.frame_entry(frame_id)?;
        // Scroll the frame element into view before resolving, so the
        // element box and the offset read the same layout.
        let (ox, oy) = self.frame_offset(frame_id)?;
        let context_id = self.frame_context(frame_id)?;
        let mut out = match resolve_locator_wait_in(
            &mut self.conn,
            locator,
            self.action_timeout,
            true,
            Some(context_id),
        ) {
            Ok(out) => out,
            Err(e) if e.kind == ErrorKind::Timeout => return Err(e),
            Err(_) => {
                self.frame_contexts.remove(frame_id);
                let context_id = self.frame_context(frame_id)?;
                resolve_locator_wait_in(
                    &mut self.conn,
                    locator,
                    self.action_timeout,
                    true,
                    Some(context_id),
                )?
            }
        };
        let b = out.element.bounding_box.ok_or_else(|| {
            JxError::new(
                ErrorKind::ElementNotFound,
                "resolved frame element has no bounding box",
            )
        })?;
        if let Some(bb) = &mut out.element.bounding_box {
            bb.x += ox;
            bb.y += oy;
        }
        super::actions::click_at(
            &mut self.conn,
            ox + b.x + b.width / 2.0,
            oy + b.y + b.height / 2.0,
            "left",
            1,
        )?;
        Ok(out)
    }

    /// Fill an input inside a frame: focus in the frame context, then
    /// the usual select-all/delete/insert edit sequence (keyboard
    /// input goes to the focused frame).
    pub fn fill_frame(
        &mut self,
        frame_id: &str,
        locator: &Locator,
        text: &str,
    ) -> JxResult<LocatorOutcome> {
        self.record(
            "fill_frame",
            json!({ "frame_id": frame_id, "locator": locator.describe(), "chars": text.chars().count() }),
        );
        self.frame_entry(frame_id)?;
        let context_id = self.frame_context(frame_id)?;
        let out = resolve_locator_wait_in(
            &mut self.conn,
            locator,
            self.action_timeout,
            true,
            Some(context_id),
        )?;
        let sel = out.element.selector.clone().ok_or_else(|| {
            JxError::new(
                ErrorKind::ElementNotFound,
                "resolved element has no selector",
            )
        })?;
        jx_dom::snapshot::focus_element_in(&mut self.conn, &sel, Some(context_id))?;
        super::actions::fill_focused(&mut self.conn, text, true)?;
        Ok(out)
    }

    /// Wait for a frame to exist, finish loading
    /// (`readyState === 'complete'`) and, when `url_pattern` is given,
    /// match it (substring, or `*`-glob). With no `frame_id`, waits
    /// for any frame matching the pattern (pattern then required).
    /// Frame navigations/requests still pass the SSRF Fetch policy —
    /// waiting never navigates anything itself.
    pub fn wait_for_frame(
        &mut self,
        frame_id: Option<&str>,
        url_pattern: Option<&str>,
        timeout: Duration,
    ) -> JxResult<Value> {
        if frame_id.is_none() && url_pattern.is_none() {
            return Err(JxError::invalid_argument(
                "wait_for_frame needs frame_id and/or url_pattern",
            ));
        }
        if let Some(p) = url_pattern {
            Self::bounded_input(p, "url pattern", 2048)?;
        }
        self.record(
            "wait_for_frame",
            json!({ "frame_id": frame_id, "pattern_chars": url_pattern.map(|p| p.chars().count()) }),
        );
        let awaited = match (frame_id, url_pattern) {
            (Some(id), _) => format!("frame {id} to load"),
            (None, Some(p)) => {
                format!("a frame matching url pattern ({} chars)", p.chars().count())
            }
            _ => unreachable!(),
        };
        self.wait_poll(&awaited, timeout, |page| {
            let listing = page.frames()?;
            let frames = listing
                .get("frames")
                .and_then(Value::as_array)
                .cloned()
                .unwrap_or_default();
            let candidate = frames.iter().find(|f| {
                let id_ok = frame_id
                    .map(|want| f.get("id").and_then(Value::as_str) == Some(want))
                    .unwrap_or(true);
                let url = f.get("url").and_then(Value::as_str).unwrap_or_default();
                let url_ok = url_pattern
                    .map(|p| {
                        if p.contains('*') {
                            glob_match(p, url)
                        } else {
                            url.contains(p)
                        }
                    })
                    .unwrap_or(true);
                id_ok && url_ok
            });
            let Some(frame) = candidate else {
                return Ok((false, "frame not present".to_string(), json!({})));
            };
            let id = frame
                .get("id")
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_string();
            let ready = page
                .evaluate_in_frame(&id, "document.readyState")
                .ok()
                .and_then(|v| v.as_str().map(str::to_string))
                .unwrap_or_else(|| "unknown".to_string());
            let state = format!(
                "{} readyState={ready}",
                frame.get("url").and_then(Value::as_str).unwrap_or_default()
            );
            Ok((ready == "complete", state, json!({ "frame": frame })))
        })
    }

    // ----- Inspection -----

    pub fn url(&mut self) -> JxResult<String> {
        Ok(jx_dom::dom::evaluate(&mut self.conn, "location.href")?
            .as_str()
            .unwrap_or_default()
            .to_string())
    }

    pub fn title(&mut self) -> JxResult<String> {
        Ok(self.title_and_url()?.0)
    }

    /// Title and URL in one evaluate instead of two round trips.
    pub fn title_and_url(&mut self) -> JxResult<(String, String)> {
        let v = jx_dom::dom::evaluate(&mut self.conn, "[document.title, location.href]")?;
        let arr = v.as_array().cloned().unwrap_or_default();
        let get = |i: usize| {
            arr.get(i)
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_string()
        };
        Ok((get(0), get(1)))
    }

    pub fn content(&mut self) -> JxResult<String> {
        jx_dom::dom::get_html(&mut self.conn, None)
    }

    pub fn text(&mut self) -> JxResult<String> {
        jx_dom::dom::get_text(&mut self.conn, None)
    }

    /// Structured extraction with a declarative field schema
    /// (see [`super::extract`]). Returns `{data, errors}`; field
    /// problems are per-field errors, schema problems fail the call.
    pub fn extract(&mut self, fields: &Value) -> JxResult<Value> {
        super::extract::extract(&mut self.conn, fields, None)
    }

    /// Form schema discovery (see [`super::form`]): fields with
    /// label/name/type/required/options/constraints, shadow-piercing.
    /// Current values are never included.
    pub fn form_schema(&mut self) -> JxResult<Value> {
        super::form::form_schema(&mut self.conn, None)
    }

    /// Form schema inside a frame.
    pub fn form_schema_frame(&mut self, frame_id: &str) -> JxResult<Value> {
        self.frame_entry(frame_id)?;
        let context_id = self.frame_context(frame_id)?;
        match super::form::form_schema(&mut self.conn, Some(context_id)) {
            Ok(v) => Ok(v),
            Err(_) => {
                self.frame_contexts.remove(frame_id);
                let context_id = self.frame_context(frame_id)?;
                super::form::form_schema(&mut self.conn, Some(context_id))
            }
        }
    }

    /// Prevalidated multi-field form fill (see [`super::form`]).
    /// Trace records keys/counts only — values may be passwords and
    /// are never logged, traced, or recorded for replay.
    pub fn fill_form(
        &mut self,
        values: &Value,
        opts: &super::form::FillFormOptions,
    ) -> JxResult<Value> {
        let keys: Vec<String> = values
            .as_object()
            .map(|o| o.keys().cloned().collect())
            .unwrap_or_default();
        self.record(
            "fill_form",
            json!({ "keys": keys, "dry_run": opts.dry_run, "submit": opts.submit }),
        );
        super::form::fill_form(&mut self.conn, values, opts, None)
    }

    /// Form fill inside a frame. No context-stale retry: a fill may
    /// have partially applied before an error, and blindly retrying
    /// could double-apply (e.g. submit twice).
    pub fn fill_form_frame(
        &mut self,
        frame_id: &str,
        values: &Value,
        opts: &super::form::FillFormOptions,
    ) -> JxResult<Value> {
        let keys: Vec<String> = values
            .as_object()
            .map(|o| o.keys().cloned().collect())
            .unwrap_or_default();
        self.record(
            "fill_form_frame",
            json!({ "frame_id": frame_id, "keys": keys, "dry_run": opts.dry_run, "submit": opts.submit }),
        );
        self.frame_entry(frame_id)?;
        let context_id = self.frame_context(frame_id)?;
        super::form::fill_form(&mut self.conn, values, opts, Some(context_id))
    }

    pub fn get_dom(&mut self, selector: Option<&str>) -> JxResult<String> {
        jx_dom::dom::get_html(&mut self.conn, selector)
    }

    pub fn snapshot(&mut self) -> JxResult<ElementSnapshot> {
        build_snapshot(&mut self.conn)
    }

    pub fn get_interactive_elements(
        &mut self,
        query: &InteractiveQuery,
    ) -> JxResult<Vec<ElementInfo>> {
        let snap = self.snapshot()?;
        Ok(filter_snapshot(&snap, query))
    }

    /// A compact, agent-oriented view of the page's actionable elements.
    /// The result carries a `snapshot_id`; pass it to
    /// [`Page::get_compact_diff`] after acting to receive only changes.
    pub fn get_compact_page(
        &mut self,
        opts: &jx_compress::CompressOptions,
    ) -> JxResult<jx_compress::CompactPage> {
        let snap = self.snapshot()?;
        let mut page = jx_compress::compress(&snap, opts);
        page.snapshot_id = self.next_snapshot_id;
        self.next_snapshot_id += 1;
        self.last_compact = Some(page.clone());
        Ok(page)
    }

    /// Diff the current compact page against the snapshot with id
    /// `since`. Only the most recent snapshot is retained, so `since`
    /// must be that snapshot's id; anything else is an explicit error
    /// (take a fresh full snapshot) rather than a silently wrong diff.
    pub fn get_compact_diff(
        &mut self,
        opts: &jx_compress::CompressOptions,
        since: u64,
    ) -> JxResult<jx_compress::CompactDiff> {
        let previous = self.last_compact.clone().ok_or_else(|| {
            JxError::invalid_argument(
                "no previous snapshot on this page; take a full compact page first",
            )
        })?;
        if previous.snapshot_id != since {
            return Err(JxError::invalid_argument(format!(
                "snapshot {since} is no longer retained (latest is {}); take a full compact page",
                previous.snapshot_id
            )));
        }
        let current = self.get_compact_page(opts)?;
        Ok(jx_compress::diff(&previous, &current))
    }

    /// Start streaming frames of this page (JPEG by default). Frames arrive as
    /// events and must be acknowledged with [`Page::ack_screencast_frame`].
    pub fn start_screencast(
        &mut self,
        format: &str,
        quality: u8,
        max_width: u32,
        max_height: u32,
        every_nth_frame: u32,
    ) -> JxResult<()> {
        self.conn.call(
            "Page.startScreencast",
            json!({
                "format": format,
                "quality": quality,
                "maxWidth": max_width,
                "maxHeight": max_height,
                "everyNthFrame": every_nth_frame,
            }),
        )?;
        Ok(())
    }

    /// Stop the screencast.
    pub fn stop_screencast(&mut self) -> JxResult<()> {
        self.conn.call("Page.stopScreencast", json!({}))?;
        Ok(())
    }

    /// Wait up to `timeout` for the next screencast frame. Other CDP events seen
    /// meanwhile are put back in the connection's queue so nothing is lost.
    pub fn screencast_frame(&mut self, timeout: Duration) -> JxResult<Option<ScreencastFrame>> {
        let deadline = Instant::now() + timeout;
        let mut skipped = Vec::new();
        loop {
            let remaining = deadline.saturating_duration_since(Instant::now());
            if remaining.is_zero() {
                break;
            }
            match self.conn.next_event(remaining)? {
                Some(ev) if ev.method == "Page.screencastFrame" => {
                    self.conn.requeue_events(skipped);
                    let p = ev.params;
                    let meta = p.get("metadata").cloned().unwrap_or(Value::Null);
                    return Ok(Some(ScreencastFrame {
                        data: p
                            .get("data")
                            .and_then(Value::as_str)
                            .unwrap_or_default()
                            .to_string(),
                        session_id: p.get("sessionId").and_then(Value::as_i64).unwrap_or(-1),
                        timestamp: meta.get("timestamp").and_then(Value::as_f64).unwrap_or(0.0),
                        device_width: meta.get("deviceWidth").and_then(Value::as_u64).unwrap_or(0)
                            as u32,
                        device_height: meta
                            .get("deviceHeight")
                            .and_then(Value::as_u64)
                            .unwrap_or(0) as u32,
                    }));
                }
                Some(ev) => skipped.push(ev),
                None => break,
            }
        }
        self.conn.requeue_events(skipped);
        Ok(None)
    }

    /// Acknowledge a frame so Chromium sends the next one.
    pub fn ack_screencast_frame(&mut self, session_id: i64) -> JxResult<()> {
        self.conn.send_raw(
            "Page.screencastFrameAck",
            json!({ "sessionId": session_id }),
        )?;
        Ok(())
    }

    pub fn get_links(&mut self) -> JxResult<Vec<Value>> {
        let v = jx_dom::dom::evaluate(
            &mut self.conn,
            &format!("(() => {{ {DEEP_JS} return deepQueryAll('a[href]').map(a => ({{ text: deepText(a, 500).slice(0,200), href: a.href }})); }})()"),
        )?;
        Ok(v.as_array().cloned().unwrap_or_default())
    }

    pub fn get_forms(&mut self) -> JxResult<Vec<Value>> {
        let v = jx_dom::dom::evaluate(
            &mut self.conn,
            &format!("(() => {{ {DEEP_JS} return deepQueryAll('form').map(f => ({{ action: f.action, method: f.method, fields: Array.from(f.elements).map(e => ({{ tag: e.tagName.toLowerCase(), name: e.name, type: e.type || null, value: (e.type === 'password' ? null : e.value) }})) }})); }})()"),
        )?;
        Ok(v.as_array().cloned().unwrap_or_default())
    }

    /// The accessibility tree via CDP.
    pub fn get_accessibility_tree(&mut self) -> JxResult<Value> {
        let tree = self.conn.call("Accessibility.getFullAXTree", json!({}))?;
        // Strip implementation details; keep role, name, value, children.
        let nodes = tree
            .get("nodes")
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default();
        let simplified: Vec<Value> = nodes
            .iter()
            .filter(|n| !n.get("ignored").and_then(Value::as_bool).unwrap_or(false))
            .map(|n| {
                json!({
                    "role": n.pointer("/role/value"),
                    "name": n.pointer("/name/value"),
                    "value": n.pointer("/value/value"),
                    "child_ids": n.get("childIds"),
                })
            })
            .collect();
        Ok(json!({ "nodes": simplified }))
    }

    /// Compact ARIA snapshot: the accessibility tree rendered as
    /// indented text (`- button "Sign in" [disabled]`), bounded to
    /// `max_nodes` rendered nodes (clamped 1..=2000, default 500) and
    /// depth 20. Generic/none/presentation nodes without a name are
    /// flattened away. This is the agent-friendly view; the raw
    /// `get_accessibility_tree` JSON remains for programmatic use.
    pub fn aria_snapshot(&mut self, max_nodes: Option<usize>) -> JxResult<Value> {
        let max_nodes = max_nodes.unwrap_or(500).clamp(1, 2000);
        let tree = self.conn.call("Accessibility.getFullAXTree", json!({}))?;
        let nodes = tree
            .get("nodes")
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default();
        Ok(render_aria_snapshot(&nodes, max_nodes))
    }

    /// Accessibility audit (see [`super::a11y`]): AX-tree unnamed
    /// interactive controls plus composed-DOM checks (alt text,
    /// labels, headings, contrast where computable, ...). A
    /// labelled subset, not a WCAG verdict.
    pub fn a11y_audit(&mut self, max_findings: Option<usize>) -> JxResult<Value> {
        let tree = self.conn.call("Accessibility.getFullAXTree", json!({}))?;
        let nodes = tree
            .get("nodes")
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default();
        super::a11y::audit(&mut self.conn, max_findings, Some(&nodes), None)
    }

    /// Audit inside a frame: DOM checks run in the frame context;
    /// the AX tree covers the whole page, so it is not attributed
    /// to one frame (`accessibility_tree` is null in the result).
    pub fn a11y_audit_frame(
        &mut self,
        frame_id: &str,
        max_findings: Option<usize>,
    ) -> JxResult<Value> {
        self.frame_entry(frame_id)?;
        let context_id = self.frame_context(frame_id)?;
        match super::a11y::audit(&mut self.conn, max_findings, None, Some(context_id)) {
            Ok(v) => Ok(v),
            Err(e) if e.kind == ErrorKind::InvalidArgument => Err(e),
            Err(_) => {
                self.frame_contexts.remove(frame_id);
                let context_id = self.frame_context(frame_id)?;
                super::a11y::audit(&mut self.conn, max_findings, None, Some(context_id))
            }
        }
    }

    pub fn evaluate(&mut self, expression: &str) -> JxResult<Value> {
        jx_dom::dom::evaluate(&mut self.conn, expression)
    }

    /// Agent-facing evaluate (ADMIN-gated at the API layer): bounded
    /// expression and result, trace records length only — the
    /// expression may embed secrets and must never be logged.
    pub fn evaluate_agent(&mut self, expression: &str) -> JxResult<Value> {
        const MAX_EXPRESSION_BYTES: usize = 64 * 1024;
        const MAX_RESULT_BYTES: usize = 1024 * 1024;
        if expression.len() > MAX_EXPRESSION_BYTES {
            return Err(JxError::invalid_argument(format!(
                "expression is {} bytes, cap is {MAX_EXPRESSION_BYTES}",
                expression.len()
            )));
        }
        self.record("evaluate", json!({ "expression_bytes": expression.len() }));
        let value = self.evaluate(expression)?;
        let size = serde_json::to_string(&value).map(|v| v.len()).unwrap_or(0);
        if size > MAX_RESULT_BYTES {
            return Err(JxError::new(
                ErrorKind::ResourceExhausted,
                format!(
                    "evaluate result is {size} bytes serialized, cap is {MAX_RESULT_BYTES}; return a smaller value"
                ),
            ));
        }
        Ok(value)
    }

    // ----- Actions -----

    pub fn resolve(&mut self, locator: &Locator) -> JxResult<LocatorOutcome> {
        resolve_locator(&mut self.conn, locator)
    }

    /// Auto-waiting resolution for actions: visible + enabled + stable
    /// bounding box, bounded by the action timeout.
    fn resolve_for_action(&mut self, locator: &Locator) -> JxResult<LocatorOutcome> {
        resolve_locator_wait(&mut self.conn, locator, self.action_timeout, true)
    }

    /// Click using any locator strategy.
    pub fn click(&mut self, locator: &Locator) -> JxResult<LocatorOutcome> {
        self.click_count(locator, 1)
    }

    pub fn double_click(&mut self, locator: &Locator) -> JxResult<LocatorOutcome> {
        self.click_count(locator, 2)
    }

    fn click_count(&mut self, locator: &Locator, count: u32) -> JxResult<LocatorOutcome> {
        self.record_step(json!({
            "action": if count > 1 { "double_click" } else { "click" },
            "locator": locator,
        }));
        self.record(
            "click",
            json!({ "locator": locator.describe(), "count": count }),
        );
        // resolve() already scrolled the element into view, so its bounding
        // box centre is the click point; no second scroll evaluate needed.
        let out = self.resolve_for_action(locator)?;
        match out.element.bounding_box {
            Some(b) => {
                super::actions::click_at(
                    &mut self.conn,
                    b.x + b.width / 2.0,
                    b.y + b.height / 2.0,
                    "left",
                    count,
                )?;
            }
            None => {
                let sel = out.element.selector.clone().ok_or_else(|| {
                    JxError::new(
                        ErrorKind::ElementNotFound,
                        "resolved element has no selector",
                    )
                })?;
                super::actions::click(&mut self.conn, &sel, "left", count)?;
            }
        }
        Ok(out)
    }

    pub fn hover(&mut self, locator: &Locator) -> JxResult<LocatorOutcome> {
        self.record_step(json!({ "action": "hover", "locator": locator }));
        self.record("hover", json!({ "locator": locator.describe() }));
        let out = self.resolve_for_action(locator)?;
        match out.element.bounding_box {
            Some(b) => {
                self.conn.call(
                    "Input.dispatchMouseEvent",
                    json!({ "type": "mouseMoved", "x": b.x + b.width / 2.0, "y": b.y + b.height / 2.0 }),
                )?;
            }
            None => {
                let sel = out.element.selector.clone().ok_or_else(|| {
                    JxError::new(
                        ErrorKind::ElementNotFound,
                        "resolved element has no selector",
                    )
                })?;
                super::actions::hover(&mut self.conn, &sel)?;
            }
        }
        Ok(out)
    }

    /// Fill an input: clears and types. Returns the resolved element.
    pub fn fill(&mut self, locator: &Locator, text: &str) -> JxResult<LocatorOutcome> {
        // Never record typed text: it may be a password or token.
        let text_ph = self.placeholder("fill");
        self.record_step(json!({ "action": "fill", "locator": locator, "text": text_ph }));
        self.record(
            "fill",
            json!({ "locator": locator.describe(), "chars": text.chars().count() }),
        );
        let out = self.resolve_for_action(locator)?;
        let sel = out.element.selector.clone().ok_or_else(|| {
            JxError::new(
                ErrorKind::ElementNotFound,
                "resolved element has no selector",
            )
        })?;
        super::actions::fill(&mut self.conn, &sel, text, true)?;
        Ok(out)
    }

    /// Type text without clearing.
    pub fn type_text(&mut self, locator: &Locator, text: &str) -> JxResult<LocatorOutcome> {
        let text_ph = self.placeholder("type");
        self.record_step(json!({ "action": "type", "locator": locator, "text": text_ph }));
        self.record(
            "type",
            json!({ "locator": locator.describe(), "chars": text.chars().count() }),
        );
        let out = self.resolve_for_action(locator)?;
        let sel = out.element.selector.clone().ok_or_else(|| {
            JxError::new(
                ErrorKind::ElementNotFound,
                "resolved element has no selector",
            )
        })?;
        super::actions::fill(&mut self.conn, &sel, text, false)?;
        Ok(out)
    }

    pub fn press(&mut self, key: &str) -> JxResult<()> {
        // A single-character key is typed text; named keys (Enter,
        // Tab, Control+A) are safe to record literally.
        let step_key = if key.chars().count() == 1 {
            self.placeholder("key")
        } else {
            key.to_string()
        };
        self.record_step(json!({ "action": "press", "key": step_key }));
        super::actions::press_key(&mut self.conn, key)
    }

    pub fn scroll(&mut self, selector: Option<&str>, dx: f64, dy: f64) -> JxResult<()> {
        self.record_step(json!({
            "action": "scroll", "selector": selector, "dx": dx, "dy": dy,
        }));
        super::actions::scroll(&mut self.conn, selector, dx, dy)
    }

    pub fn select_option(&mut self, locator: &Locator, value: &str) -> JxResult<LocatorOutcome> {
        let value_ph = self.placeholder("select_value");
        self.record_step(json!({
            "action": "select_option", "locator": locator, "value": value_ph,
        }));
        self.record("select", json!({ "locator": locator.describe() }));
        let out = self.resolve_for_action(locator)?;
        let sel = out.element.selector.clone().ok_or_else(|| {
            JxError::new(
                ErrorKind::ElementNotFound,
                "resolved element has no selector",
            )
        })?;
        super::actions::select_option(&mut self.conn, &sel, value)?;
        Ok(out)
    }

    pub fn check(&mut self, locator: &Locator) -> JxResult<LocatorOutcome> {
        self.record_step(json!({ "action": "check", "locator": locator }));
        self.record("check", json!({ "locator": locator.describe() }));
        let out = self.resolve_for_action(locator)?;
        let sel = out.element.selector.clone().ok_or_else(|| {
            JxError::new(
                ErrorKind::ElementNotFound,
                "resolved element has no selector",
            )
        })?;
        super::actions::set_checked(&mut self.conn, &sel, true)?;
        Ok(out)
    }

    pub fn uncheck(&mut self, locator: &Locator) -> JxResult<LocatorOutcome> {
        self.record_step(json!({ "action": "uncheck", "locator": locator }));
        self.record("uncheck", json!({ "locator": locator.describe() }));
        let out = self.resolve_for_action(locator)?;
        let sel = out.element.selector.clone().ok_or_else(|| {
            JxError::new(
                ErrorKind::ElementNotFound,
                "resolved element has no selector",
            )
        })?;
        super::actions::set_checked(&mut self.conn, &sel, false)?;
        Ok(out)
    }

    /// Set local files on an `<input type=file>`. The input may be hidden
    /// (the common styled-label pattern), so resolution does not require
    /// visibility, but it does auto-wait for the element to appear.
    /// Paths are validated (exist, regular files, bounded count/size)
    /// before any CDP call; the trace records only the file count, never
    /// paths or contents.
    pub fn upload_files(
        &mut self,
        locator: &Locator,
        paths: &[String],
    ) -> JxResult<LocatorOutcome> {
        let files = super::actions::validate_upload_files(paths)?;
        let files_ph = self.placeholder("upload_files");
        self.record_step(json!({
            "action": "upload_files", "locator": locator, "files": files_ph,
        }));
        self.record(
            "upload_files",
            json!({ "locator": locator.describe(), "files": files.len() }),
        );
        let deadline = Instant::now() + self.action_timeout;
        let out = loop {
            match resolve_locator_any(&mut self.conn, locator) {
                Ok(out) => break out,
                Err(e) if Instant::now() < deadline => {
                    let _ = e;
                    std::thread::sleep(Duration::from_millis(50));
                }
                Err(e) => return Err(e),
            }
        };
        let sel = out.element.selector.clone().ok_or_else(|| {
            JxError::new(
                ErrorKind::ElementNotFound,
                "resolved element has no selector",
            )
        })?;
        super::actions::set_file_input_files(&mut self.conn, &sel, &files)?;
        Ok(out)
    }

    /// Drag from one element to another with real mouse events (press,
    /// stepped moves, release). Both elements are auto-waited; they must
    /// be visible in the viewport together.
    pub fn drag_and_drop(
        &mut self,
        source: &Locator,
        target: &Locator,
    ) -> JxResult<(LocatorOutcome, LocatorOutcome)> {
        self.record_step(json!({
            "action": "drag_and_drop", "source": source, "target": target,
        }));
        self.record(
            "drag_and_drop",
            json!({ "source": source.describe(), "target": target.describe() }),
        );
        let from = self.resolve_for_action(source)?;
        let to = self.resolve_for_action(target)?;
        match (&from.element.selector, &to.element.selector) {
            (Some(a), Some(b)) => {
                let (a, b) = (a.clone(), b.clone());
                super::actions::drag_between(&mut self.conn, &a, &b)?;
            }
            _ => {
                let centre = |o: &LocatorOutcome| -> JxResult<(f64, f64)> {
                    o.element
                        .bounding_box
                        .map(|b| (b.x + b.width / 2.0, b.y + b.height / 2.0))
                        .ok_or_else(|| {
                            JxError::new(
                                ErrorKind::ElementNotFound,
                                "drag endpoint has no bounding box or selector",
                            )
                        })
                };
                super::actions::drag_at(&mut self.conn, centre(&from)?, centre(&to)?)?;
            }
        }
        Ok((from, to))
    }

    // ----- Visual -----

    /// Capture a screenshot; returns (bytes, mime type).
    pub fn screenshot(&mut self, opts: &ScreenshotOptions) -> JxResult<(Vec<u8>, &'static str)> {
        let (data, mime) = self.screenshot_base64(opts)?;
        Ok((base64_decode(&data)?, mime))
    }

    /// Capture a screenshot as the base64 string CDP returns, without a
    /// decode/re-encode round trip for callers that forward it as-is
    /// (MCP image blocks, REST JSON).
    pub fn screenshot_base64(
        &mut self,
        opts: &ScreenshotOptions,
    ) -> JxResult<(String, &'static str)> {
        let mut params = json!({ "format": match opts.format { ScreenshotFormat::Png => "png", ScreenshotFormat::Jpeg => "jpeg" } });
        if opts.format == ScreenshotFormat::Jpeg {
            params["quality"] = json!(opts.quality.min(100));
        }
        if opts.full_page && opts.locator.is_some() {
            return Err(JxError::invalid_argument(
                "screenshot locator and full_page are mutually exclusive",
            ));
        }
        if let Some(clip) = opts.clip {
            validate_clip(&clip)?;
            params["clip"] = json!({ "x": clip.x, "y": clip.y, "width": clip.width, "height": clip.height, "scale": 1 });
            params["captureBeyondViewport"] = json!(true);
        }
        if opts.full_page {
            let metrics = self.conn.call("Page.getLayoutMetrics", json!({}))?;
            let cs = metrics
                .get("cssContentSize")
                .cloned()
                .unwrap_or(Value::Null);
            let (w, h) = (
                cs.get("width").and_then(Value::as_f64).unwrap_or(800.0),
                cs.get("height").and_then(Value::as_f64).unwrap_or(600.0),
            );
            // Payload bound: an effectively infinite page (virtualized
            // feed) must not produce an unbounded capture.
            const MAX_FULL_PAGE_PX: f64 = 16384.0;
            let clip = BoundingBox {
                x: 0.0,
                y: 0.0,
                width: w.min(MAX_FULL_PAGE_PX),
                height: h.min(MAX_FULL_PAGE_PX),
            };
            params["clip"] = json!({ "x": clip.x, "y": clip.y, "width": clip.width, "height": clip.height, "scale": 1 });
            params["captureBeyondViewport"] = json!(true);
        } else if let Some(locator) = &opts.locator {
            // Auto-wait visible+stable (not enabled: a disabled
            // element still renders). Resolution scrolls it into
            // view, so the box is viewport-relative.
            let out = resolve_locator_wait(&mut self.conn, locator, self.action_timeout, false)?;
            let b = out.element.bounding_box.ok_or_else(|| {
                JxError::new(
                    ErrorKind::ElementNotFound,
                    "screenshot locator resolved without a bounding box",
                )
            })?;
            validate_clip(&b)?;
            params["clip"] =
                json!({ "x": b.x, "y": b.y, "width": b.width, "height": b.height, "scale": 1 });
        } else if let Some(sel) = &opts.element {
            let box_json = jx_dom::dom::evaluate(
                &mut self.conn,
                &format!("(() => {{ {DEEP_JS} const el = deepQuery({sel}); if (!el) return null; const r = el.getBoundingClientRect(); return {{ x: r.x, y: r.y, width: r.width, height: r.height }}; }})()", sel = serde_json::to_string(sel)?),
            )?;
            if box_json.is_null() {
                return Err(JxError::new(
                    ErrorKind::ElementNotFound,
                    format!("screenshot element not found: {sel}"),
                ));
            }
            params["clip"] = json!({
                "x": box_json["x"], "y": box_json["y"], "width": box_json["width"], "height": box_json["height"], "scale": 1
            });
        }
        let result = self.conn.call("Page.captureScreenshot", params)?;
        let data = result
            .get("data")
            .and_then(Value::as_str)
            .ok_or_else(|| JxError::new(ErrorKind::Protocol, "screenshot returned no data"))?;
        const MAX_SCREENSHOT_B64: usize = 48 * 1024 * 1024;
        if data.len() > MAX_SCREENSHOT_B64 {
            return Err(JxError::new(
                ErrorKind::ResourceExhausted,
                format!(
                    "screenshot payload {} bytes exceeds cap {MAX_SCREENSHOT_B64}; use jpeg, a clip, or element capture",
                    data.len()
                ),
            ));
        }
        Ok((data.to_string(), opts.format.mime()))
    }

    /// Render the page to PDF; returns base64 (CDP
    /// `transferMode: ReturnAsBase64`). Headless modes (headless
    /// shell and full Chromium headless) support printToPDF; a
    /// headed browser rejects it, mapped to an explicit error.
    pub fn pdf_base64(&mut self, opts: &PdfOptions) -> JxResult<String> {
        opts.validate()?;
        self.record(
            "pdf",
            json!({
                "landscape": opts.landscape,
                "paper_width": opts.paper_width,
                "paper_height": opts.paper_height,
                "scale": opts.scale,
            }),
        );
        let result = self
            .conn
            .call(
                "Page.printToPDF",
                json!({
                    "landscape": opts.landscape,
                    "printBackground": opts.print_background,
                    "scale": opts.scale,
                    "paperWidth": opts.paper_width,
                    "paperHeight": opts.paper_height,
                    "marginTop": opts.margin_top,
                    "marginBottom": opts.margin_bottom,
                    "marginLeft": opts.margin_left,
                    "marginRight": opts.margin_right,
                    "transferMode": "ReturnAsBase64",
                }),
            )
            .map_err(|e| {
                let msg = e.message.to_lowercase();
                if msg.contains("printtopdf") || msg.contains("not supported") || msg.contains("headless") {
                    JxError::new(
                        ErrorKind::Unsupported,
                        format!(
                            "PDF generation is not supported in this browser mode (headless only): {}",
                            e.message
                        ),
                    )
                } else {
                    e
                }
            })?;
        let data = result
            .get("data")
            .and_then(Value::as_str)
            .ok_or_else(|| JxError::new(ErrorKind::Protocol, "printToPDF returned no data"))?;
        const MAX_PDF_B64: usize = 64 * 1024 * 1024;
        if data.len() > MAX_PDF_B64 {
            return Err(JxError::new(
                ErrorKind::ResourceExhausted,
                format!(
                    "PDF payload {} bytes exceeds cap {MAX_PDF_B64}; reduce scale/paper or split the page",
                    data.len()
                ),
            ));
        }
        Ok(data.to_string())
    }

    // ----- Network -----

    /// Route one CDP event to its store: console messages and page
    /// errors are captured, everything else goes to the network
    /// recorder. Every drain path funnels through here so reading
    /// network logs cannot discard page errors (or vice versa).
    /// Drain tab lifecycle events observed on this page.
    pub fn take_tab_events(&mut self) -> Vec<Value> {
        self.drain_buffered();
        std::mem::take(&mut self.pending_tab_events)
    }

    fn push_tab_event(&mut self, event: Value) {
        if self.pending_tab_events.len() >= 100 {
            self.pending_tab_events.remove(0);
        }
        self.pending_tab_events.push(event);
    }

    fn observe_event(&mut self, ev: &jx_cdp::CdpEvent) {
        match ev.method.as_str() {
            "Page.frameNavigated" => {
                // Main frame only (no parentId): subframe
                // navigations are not tab navigations.
                if let Some(frame) = ev.params.get("frame") {
                    if frame.get("parentId").is_none() {
                        let url = frame.get("url").and_then(Value::as_str).unwrap_or("");
                        self.push_tab_event(json!({
                            "type": "tab_navigated",
                            "url": jx_network::redact::redact_url(url),
                        }));
                    }
                }
                self.recorder.handle(ev);
            }
            "Inspector.targetCrashed" => {
                self.push_tab_event(json!({ "type": "tab_crashed" }));
            }
            "Runtime.consoleAPICalled" => {
                if self.console_ring.len() >= MAX_CONSOLE_RING {
                    self.console_ring.remove(0);
                    self.console_dropped += 1;
                }
                let seq = self.console_next_seq;
                self.console_next_seq += 1;
                self.console_ring
                    .push(console_entry_from_event(seq, &ev.params));
            }
            "Runtime.exceptionThrown" | "Log.entryAdded" => {
                if let Some(err) = page_error_from_event(&ev.method, &ev.params) {
                    if self.page_errors.len() >= MAX_PAGE_ERRORS {
                        self.page_errors.remove(0);
                        self.page_errors_dropped += 1;
                    }
                    self.page_errors.push(err);
                }
            }
            _ => {
                self.recorder.handle(ev);
            }
        }
    }

    fn drain_buffered(&mut self) {
        for ev in self.conn.take_buffered_events() {
            self.observe_event(&ev);
        }
        self.fetch_pending_bodies();
    }

    /// Drain buffered events and briefly pump the socket: a request
    /// paused in Fetch interception (or a just-finished response
    /// whose body is pending) only progresses while some call reads
    /// the socket, so a pure buffered drain can report a request as
    /// forever in-flight. Bounded: stop after `quiet` with no event,
    /// or `max` total.
    fn drain_pumped(&mut self) {
        let deadline = Instant::now() + Duration::from_millis(250);
        loop {
            self.drain_buffered();
            if Instant::now() >= deadline {
                break;
            }
            match self.conn.next_event(Duration::from_millis(25)) {
                Ok(Some(ev)) => self.observe_event(&ev),
                _ => break,
            }
        }
        self.drain_buffered();
    }

    /// Fetch captured response bodies for finished requests. Runs on
    /// drain paths (network logs / HAR / trace reads), not in the
    /// event interceptor: `Network.getResponseBody` is a request/
    /// response call and must not block paused-request handling.
    /// Failures (redirects, no-body responses, evicted buffers) leave
    /// the event bodyless.
    fn fetch_pending_bodies(&mut self) {
        for pending in self.recorder.take_pending_bodies() {
            // Child-session bodies must be fetched on that session;
            // page bodies on the page session (None = own session,
            // which also covers flat-mode context pages).
            let sid = pending.session_id.as_deref().filter(|sid| {
                self.children
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .armed
                    .contains(*sid)
            });
            if let Ok(result) = self.conn.call_to(
                sid,
                "Network.getResponseBody",
                json!({ "requestId": pending.request_id }),
            ) {
                if let Some(body) = result.get("body").and_then(Value::as_str) {
                    let base64_encoded = result
                        .get("base64Encoded")
                        .and_then(Value::as_bool)
                        .unwrap_or(false);
                    self.recorder.attach_body(
                        &pending.request_id,
                        body,
                        base64_encoded,
                        pending.encoded_bytes,
                    );
                }
            }
            // Events that arrived during the fetch are observed now so
            // a body read cannot discard console/page errors.
            for ev in self.conn.take_buffered_events() {
                self.observe_event(&ev);
            }
        }
    }

    /// Drain recorded CDP events into the recorder and return all events so far.
    pub fn network_events(&mut self) -> Vec<NetworkEvent> {
        self.drain_pumped();
        self.recorder.events().to_vec()
    }

    /// Cumulative network totals for accounting. Drains buffered
    /// events first so just-finished loads are counted; does not
    /// pump the socket (usage reads stay cheap).
    pub fn network_totals(&mut self) -> jx_network::recorder::NetworkTotals {
        self.drain_buffered();
        self.recorder.totals()
    }

    /// Clear the recorded network log.
    pub fn clear_network_log(&mut self) {
        self.recorder.clear();
    }

    /// Console messages in the ring, drained (trace-bundle path).
    pub fn console_logs(&mut self) -> Vec<Value> {
        self.drain_buffered();
        std::mem::take(&mut self.console_ring)
    }

    /// Query the console ring without draining it: filter by
    /// normalized level (`log|info|warning|error|debug`), page
    /// forward with `since_seq`, cap with `limit` (clamped
    /// 1..=500, default 100; most recent matches win), and
    /// optionally `clear` after reading. Entries carry seq, level,
    /// original type, bounded scrubbed text, and a redacted source
    /// location. Returns `{logs, dropped, total, next_seq}`.
    pub fn console_query(
        &mut self,
        level: Option<&str>,
        limit: Option<usize>,
        since_seq: Option<u64>,
        clear: bool,
    ) -> JxResult<Value> {
        if let Some(level) = level {
            if !matches!(level, "log" | "info" | "warning" | "error" | "debug") {
                return Err(JxError::invalid_argument(
                    "level must be log, info, warning, error, or debug",
                ));
            }
        }
        self.drain_buffered();
        let limit = limit.unwrap_or(100).clamp(1, MAX_CONSOLE_RING);
        let mut logs: Vec<Value> = self
            .console_ring
            .iter()
            .filter(|e| {
                level.is_none_or(|l| e.get("level").and_then(Value::as_str) == Some(l))
                    && since_seq.is_none_or(|since| {
                        e.get("seq").and_then(Value::as_u64).unwrap_or(0) > since
                    })
            })
            .cloned()
            .collect();
        if logs.len() > limit {
            logs = logs.split_off(logs.len() - limit);
        }
        let out = json!({
            "logs": logs,
            "dropped": self.console_dropped,
            "total": self.console_ring.len(),
            "next_seq": self.console_next_seq,
        });
        if clear {
            self.console_ring.clear();
            self.console_dropped = 0;
        }
        Ok(out)
    }

    /// Page errors captured so far (bounded ring, oldest first):
    /// uncaught exceptions (`Runtime.exceptionThrown`) and Log-domain
    /// errors. Messages are truncated and credential-bearing URLs in
    /// them redacted, like other logs. Does not clear; see
    /// [`Page::clear_page_errors`].
    pub fn page_errors(&mut self) -> Vec<Value> {
        self.drain_buffered();
        self.page_errors.clone()
    }

    /// Page errors dropped because the ring was full.
    pub fn page_errors_dropped(&self) -> u64 {
        self.page_errors_dropped
    }

    pub fn clear_page_errors(&mut self) {
        self.drain_buffered();
        self.page_errors.clear();
        self.page_errors_dropped = 0;
    }
}

/// Truncate to at most `max` bytes on a char boundary.
fn truncate_str(v: &str, max: usize) -> String {
    if v.len() <= max {
        return v.to_string();
    }
    let mut end = max;
    while end > 0 && !v.is_char_boundary(end) {
        end -= 1;
    }
    format!("{}…", &v[..end])
}

/// Redact credential-bearing URLs embedded in free text (exception
/// messages routinely contain the failing URL with its query string).
fn scrub_urls(text: &str) -> String {
    text.split_whitespace()
        .map(|tok| {
            if tok.contains("://") {
                jx_network::redact::redact_url(tok)
            } else {
                tok.to_string()
            }
        })
        .collect::<Vec<_>>()
        .join(" ")
}

/// One console-ring entry from `Runtime.consoleAPICalled`:
/// `{seq, level, type, text, source, line, column, timestamp}`.
/// Argument values are formatted bounded (<=10 args, text <=2048
/// bytes) with credential-bearing URLs scrubbed; objects render as
/// their CDP description/type, never a deep dump.
fn console_entry_from_event(seq: u64, params: &Value) -> Value {
    let raw_type = params.get("type").and_then(Value::as_str).unwrap_or("log");
    let level = match raw_type {
        "error" | "assert" => "error",
        "warning" => "warning",
        "info" => "info",
        "debug" => "debug",
        _ => "log",
    };
    let mut parts: Vec<String> = Vec::new();
    if let Some(args) = params.get("args").and_then(Value::as_array) {
        for arg in args.iter().take(10) {
            let part = match arg.get("value") {
                Some(Value::String(s)) => truncate_str(s, 512),
                Some(Value::Number(n)) => n.to_string(),
                Some(Value::Bool(b)) => b.to_string(),
                Some(Value::Null) => "null".to_string(),
                _ => {
                    let desc = arg
                        .get("description")
                        .and_then(Value::as_str)
                        .map(|d| truncate_str(d.lines().next().unwrap_or(d), 200));
                    match desc {
                        Some(d) if !d.is_empty() => d,
                        _ => format!(
                            "[{}]",
                            arg.get("type").and_then(Value::as_str).unwrap_or("object")
                        ),
                    }
                }
            };
            parts.push(part);
        }
        if args.len() > 10 {
            parts.push(format!("[+{} more args]", args.len() - 10));
        }
    }
    let frame = params.pointer("/stackTrace/callFrames/0");
    json!({
        "seq": seq,
        "level": level,
        "type": raw_type,
        "text": truncate_str(&scrub_urls(&parts.join(" ")), 2048),
        "source": frame.and_then(|f| f.get("url")).and_then(Value::as_str)
            .filter(|u| !u.is_empty())
            .map(|u| truncate_str(&jx_network::redact::redact_url(u), 512)),
        "line": frame.and_then(|f| f.get("lineNumber")),
        "column": frame.and_then(|f| f.get("columnNumber")),
        "timestamp": params.get("timestamp"),
    })
}

/// Extract one page-error record from a CDP event, or `None` when the
/// event is not an error (Log warnings/info are not page errors).
/// Shape: `{level, message, source, line, column, timestamp}` with
/// message truncated to 2048 bytes and URLs redacted.
fn page_error_from_event(method: &str, params: &Value) -> Option<Value> {
    match method {
        "Runtime.exceptionThrown" => {
            let d = params.get("exceptionDetails")?;
            let message = d
                .pointer("/exception/description")
                .and_then(Value::as_str)
                .or_else(|| d.get("text").and_then(Value::as_str))
                .unwrap_or("uncaught exception");
            // description is "Error: msg\n    at fn (url:line:col)…";
            // the first line is the message, the stack stays out.
            let first = message.lines().next().unwrap_or(message);
            Some(json!({
                "level": "error",
                "message": truncate_str(&scrub_urls(first), 2048),
                "source": d.get("url").and_then(Value::as_str)
                    .map(|u| truncate_str(&jx_network::redact::redact_url(u), 512)),
                "line": d.get("lineNumber"),
                "column": d.get("columnNumber"),
                "timestamp": params.get("timestamp"),
            }))
        }
        "Log.entryAdded" => {
            let e = params.get("entry")?;
            if e.get("level").and_then(Value::as_str) != Some("error") {
                return None;
            }
            Some(json!({
                "level": "error",
                "message": truncate_str(
                    &scrub_urls(e.get("text").and_then(Value::as_str).unwrap_or("")),
                    2048,
                ),
                "source": e.get("url").and_then(Value::as_str)
                    .map(|u| truncate_str(&jx_network::redact::redact_url(u), 512)),
                "line": e.get("lineNumber"),
                "column": Value::Null,
                "timestamp": e.get("timestamp"),
            }))
        }
        _ => None,
    }
}

/// Standard base64 decoder (no data URL prefix).
pub fn base64_decode(s: &str) -> JxResult<Vec<u8>> {
    fn val(c: u8) -> Option<u8> {
        match c {
            b'A'..=b'Z' => Some(c - b'A'),
            b'a'..=b'z' => Some(c - b'a' + 26),
            b'0'..=b'9' => Some(c - b'0' + 52),
            b'+' => Some(62),
            b'/' => Some(63),
            _ => None,
        }
    }
    let mut out = Vec::with_capacity(s.len() * 3 / 4);
    let mut acc: u32 = 0;
    let mut bits = 0;
    for c in s.bytes() {
        if c == b'=' || c == b'\n' || c == b'\r' {
            continue;
        }
        let v = val(c).ok_or_else(|| {
            JxError::new(ErrorKind::Protocol, "invalid base64 in screenshot data")
        })?;
        acc = (acc << 6) | v as u32;
        bits += 6;
        if bits >= 8 {
            bits -= 8;
            out.push((acc >> bits) as u8);
        }
    }
    Ok(out)
}

/// Render CDP AX nodes as a bounded indented text snapshot.
/// Pure function (unit-tested without a browser).
pub fn render_aria_snapshot(nodes: &[Value], max_nodes: usize) -> Value {
    use std::collections::{HashMap, HashSet};
    let by_id: HashMap<&str, &Value> = nodes
        .iter()
        .filter_map(|n| Some((n.get("nodeId")?.as_str()?, n)))
        .collect();
    let child_ids: HashSet<&str> = nodes
        .iter()
        .flat_map(|n| {
            n.get("childIds")
                .and_then(Value::as_array)
                .into_iter()
                .flatten()
                .filter_map(Value::as_str)
        })
        .collect();
    let roots: Vec<&Value> = nodes
        .iter()
        .filter(|n| {
            n.get("nodeId")
                .and_then(Value::as_str)
                .is_some_and(|id| !child_ids.contains(id))
        })
        .collect();
    let mut lines: Vec<String> = Vec::new();
    let mut truncated = 0usize;
    fn walk(
        node: &Value,
        depth: usize,
        by_id: &std::collections::HashMap<&str, &Value>,
        max_nodes: usize,
        lines: &mut Vec<String>,
        truncated: &mut usize,
    ) {
        if depth > 20 {
            *truncated += 1;
            return;
        }
        let ignored = node
            .get("ignored")
            .and_then(Value::as_bool)
            .unwrap_or(false);
        let role = node
            .pointer("/role/value")
            .and_then(Value::as_str)
            .unwrap_or("");
        let name = node
            .pointer("/name/value")
            .and_then(Value::as_str)
            .unwrap_or("")
            .split_whitespace()
            .collect::<Vec<_>>()
            .join(" ");
        let flatten = ignored
            || role.is_empty()
            || matches!(role, "StaticText" | "InlineTextBox" | "LabelText")
            || (matches!(role, "generic" | "none" | "presentation") && name.is_empty());
        let child_depth = if flatten { depth } else { depth + 1 };
        if !flatten {
            if lines.len() >= max_nodes {
                *truncated += 1;
            } else {
                let mut line = format!("{}- {role}", "  ".repeat(depth));
                if !name.is_empty() {
                    let shown: String = name.chars().take(120).collect();
                    line.push_str(&format!(" \"{shown}\""));
                }
                if let Some(value) = node.pointer("/value/value") {
                    let v = match value {
                        Value::String(s) if !s.is_empty() => Some(s.clone()),
                        Value::Number(n) => Some(n.to_string()),
                        _ => None,
                    };
                    if let Some(v) = v {
                        let shown: String = v.chars().take(80).collect();
                        line.push_str(&format!(": {shown}"));
                    }
                }
                if let Some(props) = node.get("properties").and_then(Value::as_array) {
                    for prop in props {
                        let pname = prop.get("name").and_then(Value::as_str).unwrap_or("");
                        let pval = prop.pointer("/value/value");
                        // CDP AX property values are bool or "true"/"false"/
                        // "mixed" strings depending on the property.
                        let truthy = match pval {
                            Some(Value::Bool(b)) => *b,
                            Some(Value::String(v)) => v == "true" || v == "mixed",
                            _ => false,
                        };
                        let state = match pname {
                            "checked" | "pressed" | "selected" | "expanded" | "disabled"
                            | "required" | "readonly" | "focused" | "modal" | "multiline" => {
                                truthy.then(|| pname.to_string())
                            }
                            "level" => pval.and_then(Value::as_u64).map(|l| format!("level={l}")),
                            _ => None,
                        };
                        if let Some(state) = state {
                            line.push_str(&format!(" [{state}]"));
                        }
                    }
                }
                lines.push(line);
            }
        }
        if let Some(children) = node.get("childIds").and_then(Value::as_array) {
            for child in children.iter().filter_map(Value::as_str) {
                if let Some(child_node) = by_id.get(child) {
                    walk(child_node, child_depth, by_id, max_nodes, lines, truncated);
                }
            }
        }
    }
    for root in roots {
        walk(root, 0, &by_id, max_nodes, &mut lines, &mut truncated);
    }
    json!({
        "snapshot": lines.join("\n"),
        "nodes": lines.len(),
        "truncated": truncated,
    })
}

#[cfg(test)]
mod tests {
    use super::{
        base64_decode, console_entry_from_event, page_error_from_event, render_aria_snapshot,
    };
    use serde_json::json;

    #[test]
    fn console_entry_levels_bounds_and_redaction() {
        let entry = console_entry_from_event(
            7,
            &json!({
                "type": "warning",
                "args": [
                    {"type": "string", "value": "fetch https://api.example.com/x?token=secret123 failed"},
                    {"type": "number", "value": 503},
                    {"type": "object", "description": "Object"},
                ],
                "timestamp": 1.5,
                "stackTrace": {"callFrames": [{
                    "url": "https://api.example.com/app.js?token=secret123",
                    "lineNumber": 3, "columnNumber": 9,
                }]},
            }),
        );
        assert_eq!(entry["seq"], 7);
        assert_eq!(entry["level"], "warning");
        assert_eq!(entry["type"], "warning");
        let text = entry["text"].as_str().unwrap();
        assert!(text.contains("503"), "{text}");
        assert!(!text.contains("secret123"), "{text}");
        assert!(!entry["source"].as_str().unwrap().contains("secret123"));
        assert_eq!(entry["line"], 3);
        // assert -> error, unknown types -> log.
        let e = console_entry_from_event(8, &json!({"type": "assert", "args": []}));
        assert_eq!(e["level"], "error");
        let e = console_entry_from_event(9, &json!({"type": "table", "args": []}));
        assert_eq!(e["level"], "log");
    }

    #[test]
    fn aria_snapshot_renders_bounded_role_name_state() {
        let nodes = vec![
            json!({"nodeId":"1","role":{"value":"RootWebArea"},"name":{"value":"Page"},"childIds":["2","3"]}),
            json!({"nodeId":"2","role":{"value":"generic"},"name":{"value":""},"childIds":["4"]}),
            json!({"nodeId":"4","role":{"value":"button"},"name":{"value":"Save"},"properties":[{"name":"disabled","value":{"value":true}}],"childIds":["5"]}),
            json!({"nodeId":"5","role":{"value":"StaticText"},"name":{"value":"Save"}}),
            json!({"nodeId":"3","role":{"value":"checkbox"},"name":{"value":"Agree"},"properties":[{"name":"checked","value":{"value":"true"}}]}),
        ];
        let out = render_aria_snapshot(&nodes, 500);
        assert_eq!(
            out["snapshot"],
            "- RootWebArea \"Page\"\n  - button \"Save\" [disabled]\n  - checkbox \"Agree\" [checked]"
        );
        assert_eq!(out["nodes"], 3);
        let bounded = render_aria_snapshot(&nodes, 1);
        assert_eq!(bounded["nodes"], 1);
        assert!(bounded["truncated"].as_u64().unwrap() > 0);
    }

    #[test]
    fn exception_becomes_redacted_page_error() {
        let err = page_error_from_event(
            "Runtime.exceptionThrown",
            &json!({
                "timestamp": 123.0,
                "exceptionDetails": {
                    "text": "Uncaught",
                    "url": "https://app.example.com/main.js?token=secret",
                    "lineNumber": 41,
                    "columnNumber": 7,
                    "exception": { "description": "Error: fetch failed for https://api.example.com/x?api_key=zzz\n    at run (main.js:41:7)" }
                }
            }),
        )
        .unwrap();
        assert_eq!(err["level"], "error");
        assert_eq!(err["line"], 41);
        assert_eq!(err["column"], 7);
        let msg = err["message"].as_str().unwrap();
        assert!(msg.contains("api_key=[REDACTED]"), "{msg}");
        assert!(!msg.contains("zzz"));
        assert!(!msg.contains("at run"), "stack stays out: {msg}");
        assert_eq!(
            err["source"],
            "https://app.example.com/main.js?token=[REDACTED]"
        );
    }

    #[test]
    fn log_errors_only() {
        let warn = page_error_from_event(
            "Log.entryAdded",
            &json!({ "entry": { "level": "warning", "text": "slow" } }),
        );
        assert!(warn.is_none());
        let err = page_error_from_event(
            "Log.entryAdded",
            &json!({ "entry": { "level": "error", "text": "Failed to load resource", "url": "https://x.test/a?sig=1", "lineNumber": 0, "timestamp": 5.0 } }),
        )
        .unwrap();
        assert_eq!(err["message"], "Failed to load resource");
        assert_eq!(err["source"], "https://x.test/a?sig=[REDACTED]");
    }

    #[test]
    fn glob_patterns() {
        assert!(super::glob_match("https://*/done", "https://x.test/done"));
        assert!(super::glob_match("*/a/*/c", "http://h/a/b/c"));
        assert!(super::glob_match("*", "anything"));
        assert!(!super::glob_match("https://*/done", "https://x.test/other"));
        assert!(!super::glob_match("/done", "http://h/done"));
    }

    #[test]
    fn wait_timeout_is_bounded() {
        use std::time::Duration;
        assert_eq!(
            super::wait_timeout(None, Duration::from_secs(10)).unwrap(),
            Duration::from_secs(10)
        );
        assert!(super::wait_timeout(Some(0), Duration::from_secs(10)).is_err());
        assert!(super::wait_timeout(Some(120_001), Duration::from_secs(10)).is_err());
        assert_eq!(
            super::wait_timeout(Some(250), Duration::from_secs(10)).unwrap(),
            Duration::from_millis(250)
        );
    }

    #[test]
    fn base64_roundtrip_known_vector() {
        // "hello world" encodes to aGVsbG8gd29ybGQ=
        assert_eq!(base64_decode("aGVsbG8gd29ybGQ=").unwrap(), b"hello world");
        // PNG magic: iVBORw0KGgo=
        assert_eq!(base64_decode("iVBORw0KGgo=").unwrap(), b"\x89PNG\r\n\x1a\n");
        assert!(base64_decode("!!invalid!!").is_err());
    }
}
