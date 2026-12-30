//! Popup capture, tab lifecycle events, and browser permissions.
//!
//! Popups (`target=_blank`, `window.open`) create new page targets
//! that no page-level connection sees: `Target.setAutoAttach` on a
//! page session attaches workers/iframes, not popups (verified
//! Chrome 159), so a popup used to navigate with no Fetch SSRF
//! interception at all. The fix is a per-session browser-level
//! watcher connection: `Target.setAutoAttach` with
//! `waitForDebuggerOnStart` pauses every new page target before it
//! navigates, the watcher arms Fetch interception (same policy +
//! route rules as the opener) and only then releases it. A pump
//! thread owns the watcher socket so popups are armed even while no
//! agent call is in flight; adoption into the session's tab list
//! happens on the next sync (`list_popups`/`wait_for_popup`/tab
//! listing), at which point the watcher's Fetch session for that
//! target is disarmed and the adopted page's own connection takes
//! over interception.
//!
//! Context mode: the browser-level watcher sees targets from every
//! context in the shared process. It only touches targets whose
//! `browserContextId` matches its own session; other contexts'
//! targets are left entirely alone (their own session's watcher
//! arms/releases them). A popup in a context with no live session
//! watcher stays paused — fail-closed, never unintercepted.

use crate::page::DialogPolicy;
use crate::session::{Session, MAX_TABS};
use jx_cdp::{CdpConnection, InterceptorCommand};
use jx_core::{ErrorKind, JxError, JxResult};
use jx_network::policy::NavigationPolicy;
use jx_network::routing::{RouteDecision, RouteRuleSet};
use serde_json::{json, Value};
use std::collections::{BTreeMap, HashSet};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

/// What to do with a page-opened popup tab.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum PopupPolicy {
    /// Adopt it as a session tab (bounded by MAX_TABS; excess
    /// popups are closed). Default: popups are how login/payment
    /// flows work, and they are SSRF-intercepted either way.
    #[default]
    Allow,
    /// Close popups immediately (before release, after arming
    /// Fetch so even a failed close cannot navigate unchecked).
    /// Session-created tabs (no opener) are never auto-closed.
    AutoClose,
}

impl PopupPolicy {
    pub fn parse(s: &str) -> Option<Self> {
        match s {
            "allow" => Some(Self::Allow),
            "auto_close" => Some(Self::AutoClose),
            _ => None,
        }
    }
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Allow => "allow",
            Self::AutoClose => "auto_close",
        }
    }
}

/// Popup records retained per session (oldest drop past this).
const MAX_POPUP_RECORDS: usize = 100;
/// Tab lifecycle events retained per session.
pub const MAX_TAB_EVENTS: usize = 200;

#[derive(Debug, Clone)]
struct PopupRecord {
    seq: u64,
    target_id: String,
    opener_target_id: Option<String>,
    url: String,
    child_session_id: Option<String>,
    /// pending | adopted | auto_closed | closed_limit | closed
    state: &'static str,
    tab_id: Option<String>,
}

impl PopupRecord {
    fn to_json(&self, opener_tab_id: Option<String>) -> Value {
        json!({
            "seq": self.seq,
            "target_id": self.target_id,
            "opener_target_id": self.opener_target_id,
            "opener_tab_id": opener_tab_id,
            "url": jx_network::redact::redact_url(&self.url),
            "state": self.state,
            "tab_id": self.tab_id,
        })
    }
}

enum WatcherCommand {
    DisableFetch(String),
    CloseTarget(String),
}

#[derive(Default)]
struct WatcherState {
    policy: PopupPolicy,
    interception: bool,
    dialog_policy: DialogPolicy,
    dialog_prompt_text: Option<String>,
    /// Target ids the session already owns as tabs.
    known: HashSet<String>,
    popups: Vec<PopupRecord>,
    events: Vec<Value>,
    commands: Vec<WatcherCommand>,
    next_seq: u64,
    stop: bool,
}

impl WatcherState {
    fn push_event(&mut self, event: Value) {
        if self.events.len() >= MAX_TAB_EVENTS {
            self.events.remove(0);
        }
        self.events.push(event);
    }
}

/// The browser-level popup watcher: a pump thread owning one
/// browser-level CDP connection.
pub struct TabWatcher {
    state: Arc<Mutex<WatcherState>>,
    thread: Option<std::thread::JoinHandle<()>>,
}

impl std::fmt::Debug for TabWatcher {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("TabWatcher").finish_non_exhaustive()
    }
}

impl TabWatcher {
    fn start(
        mut conn: CdpConnection,
        policy: NavigationPolicy,
        routes: RouteRuleSet,
        context_id: Option<String>,
        known: HashSet<String>,
        started: Instant,
    ) -> JxResult<Self> {
        let state = Arc::new(Mutex::new(WatcherState {
            interception: true,
            known,
            next_seq: 1,
            ..Default::default()
        }));
        let intercept_state = Arc::clone(&state);
        conn.set_interceptor(Box::new(move |ev| {
            let mut cmds: Vec<InterceptorCommand> = Vec::new();
            match ev.method.as_str() {
                "Target.attachedToTarget" => {
                    let info = ev.params.get("targetInfo");
                    let target_type = info
                        .and_then(|i| i.get("type"))
                        .and_then(Value::as_str)
                        .unwrap_or("");
                    if target_type != "page" {
                        // Workers/iframes: the owning page's own
                        // auto-attach arms and releases them.
                        return cmds;
                    }
                    if let Some(ctx) = &context_id {
                        let target_ctx = info
                            .and_then(|i| i.get("browserContextId"))
                            .and_then(Value::as_str);
                        if target_ctx != Some(ctx.as_str()) {
                            // Another tenant's target: never arm it.
                            // A page-opened popup (openerId present)
                            // is left paused for its own session's
                            // watcher to arm+release. A session-created
                            // tab (no opener, about:blank) must be
                            // released or the creating session hangs —
                            // its owner arms Fetch on the page
                            // connection before any navigation.
                            let has_opener = info
                                .and_then(|i| i.get("openerId"))
                                .and_then(Value::as_str)
                                .is_some();
                            let waiting = ev
                                .params
                                .get("waitingForDebugger")
                                .and_then(Value::as_bool)
                                .unwrap_or(false);
                            if !has_opener && waiting {
                                if let Some(sid) = ev
                                    .params
                                    .get("sessionId")
                                    .and_then(Value::as_str)
                                {
                                    cmds.push(InterceptorCommand::to_session(
                                        "Runtime.runIfWaitingForDebugger",
                                        json!({}),
                                        Some(sid.to_string()),
                                    ));
                                }
                            }
                            return cmds;
                        }
                    }
                    let child_sid = ev
                        .params
                        .get("sessionId")
                        .and_then(Value::as_str)
                        .map(str::to_string);
                    let target_id = info
                        .and_then(|i| i.get("targetId"))
                        .and_then(Value::as_str)
                        .unwrap_or("")
                        .to_string();
                    let opener = info
                        .and_then(|i| i.get("openerId"))
                        .and_then(Value::as_str)
                        .map(str::to_string);
                    let url = info
                        .and_then(|i| i.get("url"))
                        .and_then(Value::as_str)
                        .unwrap_or("")
                        .to_string();
                    let waiting = ev
                        .params
                        .get("waitingForDebugger")
                        .and_then(Value::as_bool)
                        .unwrap_or(false);
                    let mut st = intercept_state.lock().unwrap_or_else(|e| e.into_inner());
                    if st.known.contains(&target_id) {
                        if waiting {
                            if let Some(sid) = &child_sid {
                                cmds.push(InterceptorCommand::to_session(
                                    "Runtime.runIfWaitingForDebugger",
                                    json!({}),
                                    Some(sid.clone()),
                                ));
                            }
                        }
                        return cmds;
                    }
                    if st.popups.iter().any(|p| p.target_id == target_id) {
                        return cmds;
                    }
                    // Arm Fetch BEFORE release: the popup's first
                    // navigation request must pause for the same
                    // SSRF policy + route rules as any page request.
                    if st.interception {
                        if let Some(sid) = &child_sid {
                            cmds.push(InterceptorCommand::to_session(
                                "Fetch.enable",
                                json!({ "patterns": [{ "urlPattern": "*" }] }),
                                Some(sid.clone()),
                            ));
                            // Dialogs in a not-yet-adopted popup must
                            // not freeze it either.
                            cmds.push(InterceptorCommand::to_session(
                                "Page.enable",
                                json!({}),
                                Some(sid.clone()),
                            ));
                        }
                    }
                    let auto_close =
                        st.policy == PopupPolicy::AutoClose && opener.is_some();
                    let seq = st.next_seq;
                    st.next_seq += 1;
                    if st.popups.len() >= MAX_POPUP_RECORDS {
                        st.popups.remove(0);
                    }
                    st.popups.push(PopupRecord {
                        seq,
                        target_id: target_id.clone(),
                        opener_target_id: opener.clone(),
                        url: url.clone(),
                        child_session_id: child_sid.clone(),
                        state: if auto_close { "auto_closed" } else { "pending" },
                        tab_id: None,
                    });
                    st.push_event(json!({
                        "type": if auto_close { "popup_auto_closed" } else { "popup_opened" },
                        "seq": seq,
                        "target_id": target_id,
                        "opener_target_id": opener,
                        "url": jx_network::redact::redact_url(&url),
                        "at_ms": started.elapsed().as_millis() as u64,
                    }));
                    if auto_close {
                        // Release first, then close: closing a
                        // target still paused waitingForDebugger
                        // wedges the opener's click (verified Chrome
                        // 159). Fetch is already armed, so the brief
                        // release cannot navigate unchecked.
                        if waiting {
                            if let Some(sid) = &child_sid {
                                cmds.push(InterceptorCommand::to_session(
                                    "Runtime.runIfWaitingForDebugger",
                                    json!({}),
                                    Some(sid.clone()),
                                ));
                            }
                        }
                        cmds.push(InterceptorCommand::new(
                            "Target.closeTarget",
                            json!({ "targetId": target_id }),
                        ));
                    } else if waiting {
                        if let Some(sid) = &child_sid {
                            cmds.push(InterceptorCommand::to_session(
                                "Runtime.runIfWaitingForDebugger",
                                json!({}),
                                Some(sid.clone()),
                            ));
                        }
                    }
                    cmds
                }
                "Target.detachedFromTarget" => {
                    if let Some(target_id) =
                        ev.params.get("targetId").and_then(Value::as_str)
                    {
                        let mut st =
                            intercept_state.lock().unwrap_or_else(|e| e.into_inner());
                        for popup in &mut st.popups {
                            if popup.target_id == target_id && popup.state == "pending" {
                                popup.state = "closed";
                            }
                        }
                    }
                    cmds
                }
                "Page.javascriptDialogOpening" => {
                    // Only dialogs on watcher-armed popup sessions
                    // arrive here; answer per the session policy.
                    let st = intercept_state.lock().unwrap_or_else(|e| e.into_inner());
                    let accept = st.dialog_policy == DialogPolicy::Accept;
                    let mut params = json!({ "accept": accept });
                    if accept
                        && ev.params.get("type").and_then(Value::as_str) == Some("prompt")
                    {
                        if let Some(text) = &st.dialog_prompt_text {
                            params["promptText"] = json!(text);
                        }
                    }
                    vec![InterceptorCommand::to_session(
                        "Page.handleJavaScriptDialog",
                        params,
                        ev.session_id.clone(),
                    )]
                }
                "Fetch.requestPaused" => {
                    let Some(request_id) =
                        ev.params.get("requestId").and_then(Value::as_str)
                    else {
                        return cmds;
                    };
                    let request_id = request_id.to_string();
                    let url = ev
                        .params
                        .pointer("/request/url")
                        .and_then(Value::as_str)
                        .unwrap_or("");
                    // Record the popup's first requested URL (its
                    // targetInfo.url was empty at attach, and a
                    // blocked navigation lands on an error page).
                    if let Some(sid) = &ev.session_id {
                        let mut st =
                            intercept_state.lock().unwrap_or_else(|e| e.into_inner());
                        for popup in &mut st.popups {
                            if popup.child_session_id.as_deref() == Some(sid.as_str())
                                && popup.url.is_empty()
                            {
                                popup.url = url.to_string();
                            }
                        }
                    }
                    // Same composition as page requests: fulfill/
                    // abort locally, continue only past SSRF policy.
                    match routes.decide(url, &policy) {
                        RouteDecision::Continue => {
                            vec![InterceptorCommand::to_session(
                                "Fetch.continueRequest",
                                json!({ "requestId": request_id }),
                                ev.session_id.clone(),
                            )]
                        }
                        RouteDecision::Blocked(reason) => {
                            jx_core::log::warn(
                                "jx-session",
                                &format!(
                                    "blocked popup request to {}: {reason}",
                                    jx_network::redact::redact_url(url)
                                ),
                            );
                            vec![InterceptorCommand::to_session(
                                "Fetch.failRequest",
                                json!({ "requestId": request_id, "errorReason": "BlockedByClient" }),
                                ev.session_id.clone(),
                            )]
                        }
                        RouteDecision::Abort { error_reason } => {
                            vec![InterceptorCommand::to_session(
                                "Fetch.failRequest",
                                json!({ "requestId": request_id, "errorReason": error_reason }),
                                ev.session_id.clone(),
                            )]
                        }
                        RouteDecision::Fulfill { status, headers, body } => {
                            let mut hdrs: Vec<Value> = headers
                                .iter()
                                .map(|(n, v)| json!({ "name": n, "value": v }))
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
                                ev.session_id.clone(),
                            )]
                        }
                    }
                }
                _ => cmds,
            }
        }));
        conn.call(
            "Target.setAutoAttach",
            json!({ "autoAttach": true, "waitForDebuggerOnStart": true, "flatten": true }),
        )?;
        let thread_state = Arc::clone(&state);
        let thread = std::thread::spawn(move || loop {
            let (stop, commands) = {
                let mut st = thread_state.lock().unwrap_or_else(|e| e.into_inner());
                (st.stop, std::mem::take(&mut st.commands))
            };
            if stop {
                conn.close();
                break;
            }
            for cmd in commands {
                match cmd {
                    WatcherCommand::DisableFetch(sid) => {
                        let _ = conn.send_raw_to(Some(&sid), "Fetch.disable", json!({}));
                    }
                    WatcherCommand::CloseTarget(target_id) => {
                        let _ =
                            conn.send_raw("Target.closeTarget", json!({ "targetId": target_id }));
                    }
                }
            }
            match conn.next_event(Duration::from_millis(100)) {
                Ok(_) => {}
                Err(_) => break,
            }
        });
        Ok(Self {
            state,
            thread: Some(thread),
        })
    }

    fn stop(&mut self) {
        self.state.lock().unwrap_or_else(|e| e.into_inner()).stop = true;
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

/// Friendly permission name -> `Browser.setPermission` descriptor
/// name. Verified Chrome 159: setPermission takes PermissionDescriptor
/// names (`clipboard-read`, `camera`, ...), NOT the
/// `Browser.grantPermissions` PermissionType enum (`clipboardReadWrite`,
/// `videoCapture`, ...), which it rejects as invalid. The enum names
/// are accepted as aliases and mapped to the descriptor name.
fn cdp_permission_name(name: &str) -> Option<&'static str> {
    Some(match name {
        "geolocation" => "geolocation",
        "notifications" => "notifications",
        "camera" | "videoCapture" => "camera",
        "microphone" | "audioCapture" => "microphone",
        "clipboard-read" | "clipboardReadWrite" => "clipboard-read",
        "clipboard-write" | "clipboardSanitizedWrite" => "clipboard-write",
        "background-sync" | "backgroundSync" => "background-sync",
        "background-fetch" | "backgroundFetch" => "background-fetch",
        "durable-storage" | "durableStorage" => "persistent-storage",
        "idle-detection" | "idleDetection" => "idle-detection",
        "local-fonts" | "localFonts" => "local-fonts",
        "midi" => "midi",
        "midi-sysex" | "midiSysex" => "midi",
        "nfc" => "nfc",
        "payment-handler" | "paymentHandler" => "payment-handler",
        "periodic-background-sync" | "periodicBackgroundSync" => "periodic-background-sync",
        "sensors" => "accelerometer",
        "storage-access" | "storageAccess" => "storage-access",
        "top-level-storage-access" | "topLevelStorageAccess" => "top-level-storage-access",
        "display-capture" | "displayCapture" => "display-capture",
        "wake-lock-screen" | "wakeLockScreen" => "screen-wake-lock",
        "window-management" | "windowManagement" => "window-management",
        _ => return None,
    })
}

/// Validate an origin: `http(s)://host[:port]`, nothing else.
fn validate_origin(origin: &str) -> JxResult<String> {
    let invalid = || {
        JxError::invalid_argument(format!(
            "origin must be http(s)://host[:port] with no path, got {origin:?}"
        ))
    };
    if origin.len() > 512 {
        return Err(invalid());
    }
    let rest = origin
        .strip_prefix("http://")
        .or_else(|| origin.strip_prefix("https://"))
        .ok_or_else(invalid)?;
    if rest.is_empty() || rest.contains(['/', '?', '#', '@', ' ', '\t']) || rest.starts_with('.') {
        return Err(invalid());
    }
    Ok(origin.trim_end_matches('/').to_string())
}

impl Session {
    /// Start the popup watcher (called once at session open, after
    /// the initial tab exists so it can be seeded as known).
    pub(crate) fn start_tab_watcher(&mut self) {
        let known: HashSet<String> = self.pages.iter().map(|p| p.target_id.clone()).collect();
        match self.browser_conn().and_then(|conn| {
            TabWatcher::start(
                conn,
                self.policy.clone(),
                self.routes.clone(),
                self.process.context_id().map(str::to_string),
                known,
                self.created_at,
            )
        }) {
            Ok(watcher) => self.watcher = Some(watcher),
            Err(e) => {
                // Fail loud in logs, not silent: without the watcher
                // popups are not captured (sync still adopts them
                // via target listing, but pre-navigation arming is
                // lost). Session creation itself must not fail on a
                // browser that rejects auto-attach.
                jx_core::log::warn(
                    "jx-session",
                    &format!("popup watcher failed to start: {}", e.message),
                );
            }
        }
        self.record_tab_event(json!({
            "type": "tab_opened",
            "tab_id": self.pages.first().map(|p| p.id.to_string()),
            "source": "initial",
        }));
    }

    pub(crate) fn stop_tab_watcher(&mut self) {
        if let Some(watcher) = &mut self.watcher {
            watcher.stop();
        }
        self.watcher = None;
    }

    pub(crate) fn record_tab_event(&mut self, mut event: Value) {
        event["at_ms"] = json!(self.created_at.elapsed().as_millis() as u64);
        if self.tab_events.len() >= MAX_TAB_EVENTS {
            self.tab_events.remove(0);
            self.tab_events_dropped += 1;
        }
        self.tab_events.push(event);
    }

    /// Mirror session state the watcher interceptor needs.
    pub(crate) fn sync_watcher_state(&self) {
        if let Some(watcher) = &self.watcher {
            let mut st = watcher.state.lock().unwrap_or_else(|e| e.into_inner());
            st.policy = self.popup_policy;
            st.dialog_policy = self.dialog_policy;
            st.dialog_prompt_text = self.dialog_prompt_text.clone();
            st.known = self.pages.iter().map(|p| p.target_id.clone()).collect();
        }
    }

    pub(crate) fn watcher_set_interception(&self, enabled: bool) {
        if let Some(watcher) = &self.watcher {
            let mut st = watcher.state.lock().unwrap_or_else(|e| e.into_inner());
            st.interception = enabled;
            if !enabled {
                // Raw-CDP trusted mode: disarm watcher Fetch on
                // not-yet-adopted popups too.
                let sids: Vec<String> = st
                    .popups
                    .iter()
                    .filter(|p| p.state == "pending")
                    .filter_map(|p| p.child_session_id.clone())
                    .collect();
                for sid in sids {
                    st.commands.push(WatcherCommand::DisableFetch(sid));
                }
            }
        }
    }

    /// Adopt pending popups as tabs (bounded), close excess, detect
    /// tabs the page closed itself, and drain watcher/page events
    /// into the session tab-event ring. Called by every tab/popup
    /// surface; cheap when nothing changed.
    pub fn sync_tabs(&mut self) {
        // Drain page-level events (navigated/crashed).
        let mut page_events: Vec<Value> = Vec::new();
        for page in &mut self.pages {
            for mut ev in page.take_tab_events() {
                ev["tab_id"] = json!(page.id.to_string());
                page_events.push(ev);
            }
        }
        for ev in page_events {
            self.record_tab_event(ev);
        }
        // Drain watcher events + collect pending popups.
        let (watcher_events, pending): (Vec<Value>, Vec<PopupRecord>) = match &self.watcher {
            Some(watcher) => {
                let mut st = watcher.state.lock().unwrap_or_else(|e| e.into_inner());
                let events = std::mem::take(&mut st.events);
                let pending = st
                    .popups
                    .iter()
                    .filter(|p| p.state == "pending")
                    .cloned()
                    .collect();
                (events, pending)
            }
            None => (Vec::new(), Vec::new()),
        };
        for ev in watcher_events {
            // record_tab_event re-stamps at_ms; preserve the
            // watcher's by re-applying after.
            let at = ev.get("at_ms").cloned();
            self.record_tab_event(ev);
            if let (Some(at), Some(last)) = (at, self.tab_events.last_mut()) {
                last["at_ms"] = at;
            }
        }
        for popup in pending {
            if let Some(page) = self.pages.iter().find(|p| p.target_id == popup.target_id) {
                let tab_id = page.id.to_string();
                self.mark_popup(&popup.target_id, "adopted", Some(tab_id));
                continue;
            }
            if self.pages.len() >= MAX_TABS {
                if let Some(watcher) = &self.watcher {
                    watcher
                        .state
                        .lock()
                        .unwrap_or_else(|e| e.into_inner())
                        .commands
                        .push(WatcherCommand::CloseTarget(popup.target_id.clone()));
                }
                self.mark_popup(&popup.target_id, "closed_limit", None);
                self.record_tab_event(json!({
                    "type": "popup_closed_limit",
                    "target_id": popup.target_id,
                    "url": jx_network::redact::redact_url(&popup.url),
                }));
                continue;
            }
            match self.adopt_target(&popup.target_id) {
                Ok(tab_id) => {
                    if let (Some(watcher), Some(sid)) = (&self.watcher, &popup.child_session_id) {
                        watcher
                            .state
                            .lock()
                            .unwrap_or_else(|e| e.into_inner())
                            .commands
                            .push(WatcherCommand::DisableFetch(sid.clone()));
                    }
                    self.mark_popup(&popup.target_id, "adopted", Some(tab_id.clone()));
                    let opener_tab_id = popup.opener_target_id.as_ref().and_then(|oid| {
                        self.pages
                            .iter()
                            .find(|p| &p.target_id == oid)
                            .map(|p| p.id.to_string())
                    });
                    self.record_tab_event(json!({
                        "type": "tab_opened",
                        "tab_id": tab_id,
                        "source": "popup",
                        "opener_tab_id": opener_tab_id,
                        "url": jx_network::redact::redact_url(&popup.url),
                    }));
                }
                Err(e) => {
                    // Adoption can race target listing (the target
                    // exists but /json/list has not caught up).
                    // Leave it pending for the next sync; a target
                    // that truly vanished is marked closed by the
                    // detach event, and wait_for_popup times out
                    // bounded either way.
                    jx_core::log::warn(
                        "jx-session",
                        &format!("popup adoption deferred: {}", e.message),
                    );
                }
            }
        }
        self.detect_closed_tabs();
        self.refresh_popup_urls();
        self.sync_watcher_state();
    }

    /// Popup targetInfo.url is empty at attach time (the navigation
    /// has not happened yet); fill it from the adopted tab once it
    /// has a URL, so listings and wait patterns see the real target.
    fn refresh_popup_urls(&mut self) {
        let urls: Vec<(String, String)> = self
            .pages
            .iter_mut()
            .filter_map(|page| {
                page.title_and_url()
                    .ok()
                    .map(|(_, url)| (page.target_id.clone(), url))
            })
            .collect();
        if let Some(watcher) = &self.watcher {
            let mut st = watcher.state.lock().unwrap_or_else(|e| e.into_inner());
            for popup in &mut st.popups {
                if let Some((_, url)) = urls.iter().find(|(id, _)| id == &popup.target_id) {
                    if popup.url.is_empty()
                        && !url.is_empty()
                        && url != "about:blank"
                        && !url.starts_with("chrome-error://")
                    {
                        popup.url = url.clone();
                    }
                }
            }
        }
    }

    fn mark_popup(&self, target_id: &str, state: &'static str, tab_id: Option<String>) {
        if let Some(watcher) = &self.watcher {
            let mut st = watcher.state.lock().unwrap_or_else(|e| e.into_inner());
            for popup in &mut st.popups {
                if popup.target_id == target_id {
                    popup.state = state;
                    if tab_id.is_some() {
                        popup.tab_id = tab_id.clone();
                    }
                }
            }
        }
    }

    /// Tabs whose target no longer exists were closed by the page
    /// (`window.close()`) or crashed; drop them and record it.
    fn detect_closed_tabs(&mut self) {
        if self.pages.is_empty() {
            return;
        }
        let Ok(mut conn) = self.browser_conn() else {
            return;
        };
        let Ok(result) = conn.call("Target.getTargets", json!({})) else {
            return;
        };
        let live: HashSet<String> = result
            .get("targetInfos")
            .and_then(Value::as_array)
            .map(|infos| {
                infos
                    .iter()
                    .filter_map(|i| i.get("targetId").and_then(Value::as_str))
                    .map(str::to_string)
                    .collect()
            })
            .unwrap_or_default();
        let mut i = 0;
        while i < self.pages.len() {
            if live.contains(&self.pages[i].target_id) {
                i += 1;
                continue;
            }
            let mut page = self.pages.remove(i);
            self.retire_page_totals(&mut page);
            self.record_tab_event(json!({
                "type": "tab_closed",
                "tab_id": page.id.to_string(),
                "source": "page",
            }));
            if self.active_page >= self.pages.len() && !self.pages.is_empty() {
                self.active_page = self.pages.len() - 1;
            }
        }
    }

    /// Connect to an existing target (popup) and add it as a tab
    /// without focusing it. Returns the new tab id.
    fn adopt_target(&mut self, target_id: &str) -> JxResult<String> {
        // Shared (context) sessions and pipe transport have no
        // per-target DevTools socket to dial: attach flat over a
        // browser-level connection (the pipe hub in pipe mode).
        let conn = if self.process.is_shared()
            || self.process.transport() == jx_core::CdpTransport::Pipe
        {
            let mut conn = self.browser_conn()?;
            conn.attach_flat(target_id)?;
            conn
        } else {
            let addr = self.process.addr().ok_or_else(|| {
                JxError::new(
                    ErrorKind::BrowserUnavailable,
                    "browser has no DevTools address",
                )
            })?;
            let targets = jx_cdp::http::list(addr, Duration::from_secs(5))?;
            let target = targets.iter().find(|t| t.id == target_id).ok_or_else(|| {
                JxError::new(ErrorKind::NotFound, "popup target no longer exists")
            })?;
            let cdp_target = jx_cdp::CdpTarget {
                id: target.id.clone(),
                target_type: target.target_type.clone(),
                url: target.url.clone(),
                title: target.title.clone(),
                web_socket_debugger_url: target.web_socket_debugger_url.clone(),
            };
            CdpConnection::connect_to_target(&cdp_target, addr, Duration::from_secs(5))?
        };
        let mut page = crate::page::Page::new(
            target_id.to_string(),
            conn,
            self.policy.clone(),
            self.navigation_timeout,
            self.action_timeout,
            self.routes.clone(),
        );
        page.enable_domains()?;
        page.set_dialog_policy(self.dialog_policy, self.dialog_prompt_text.clone());
        // Imported storage-state localStorage, like a created tab;
        // best-effort for the same half-adoption reason as below.
        if let Err(e) = self.inherit_imported_local_storage(&mut page) {
            jx_core::log::warn(
                "jx-session",
                &format!("popup storage-state inheritance failed: {}", e.message),
            );
        }
        let tab_id = page.id.to_string();
        // Inherit session state like a session-created tab, but do
        // not steal focus: the agent chooses when to switch.
        // Inheritance is best-effort: a popup that cannot take the
        // emulation overrides is still a usable tab, and failing
        // adoption after connecting would strand it half-adopted.
        if !self.emulation.is_empty() {
            let stored = self.emulation.clone();
            if let Err(e) = page.apply_emulation(&stored) {
                jx_core::log::warn(
                    "jx-session",
                    &format!("popup emulation inheritance failed: {}", e.message),
                );
            }
        }
        let (enabled, max) = self.body_capture;
        if enabled {
            let _ = page.set_body_capture(true, max);
        }
        self.pages.push(page);
        Ok(tab_id)
    }

    /// Set the popup policy for the session.
    pub fn set_popup_policy(&mut self, policy: PopupPolicy) -> Value {
        self.popup_policy = policy;
        self.sync_watcher_state();
        self.touch();
        json!({ "policy": policy.as_str() })
    }

    pub fn popup_policy(&self) -> PopupPolicy {
        self.popup_policy
    }

    /// Popup records (syncs first, so pending popups are adopted).
    pub fn popups(&mut self) -> Value {
        self.sync_tabs();
        let records = match &self.watcher {
            Some(watcher) => watcher
                .state
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .popups
                .clone(),
            None => Vec::new(),
        };
        let popups: Vec<Value> = records
            .iter()
            .map(|p| {
                let opener_tab_id = p.opener_target_id.as_ref().and_then(|oid| {
                    self.pages
                        .iter()
                        .find(|page| &page.target_id == oid)
                        .map(|page| page.id.to_string())
                });
                p.to_json(opener_tab_id)
            })
            .collect();
        json!({ "policy": self.popup_policy.as_str(), "popups": popups })
    }

    /// Wait for the next popup (seq greater than `since_seq`, or any
    /// popup not yet adopted when omitted) and adopt it. Bounded
    /// timeout; the error names what was awaited.
    pub fn wait_for_popup(
        &mut self,
        timeout: Duration,
        since_seq: Option<u64>,
        url_pattern: Option<&str>,
    ) -> JxResult<Value> {
        if let Some(pattern) = url_pattern {
            if pattern.len() > 512 {
                return Err(JxError::invalid_argument(
                    "url_pattern must be at most 512 chars",
                ));
            }
        }
        let baseline = since_seq.unwrap_or_else(|| {
            self.watcher
                .as_ref()
                .map(|w| {
                    w.state
                        .lock()
                        .unwrap_or_else(|e| e.into_inner())
                        .popups
                        .iter()
                        .filter(|p| p.state == "adopted" || p.state == "auto_closed")
                        .map(|p| p.seq)
                        .max()
                        .unwrap_or(0)
                })
                .unwrap_or(0)
        });
        let deadline = Instant::now() + timeout;
        loop {
            self.sync_tabs();
            let records = match &self.watcher {
                Some(watcher) => watcher
                    .state
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .popups
                    .clone(),
                None => Vec::new(),
            };
            for popup in &records {
                if popup.seq <= baseline {
                    continue;
                }
                let redacted = jx_network::redact::redact_url(&popup.url);
                if let Some(pattern) = url_pattern {
                    let matched = if pattern.contains('*') {
                        crate::page::glob_match(pattern, &redacted)
                    } else {
                        redacted.contains(pattern)
                    };
                    if !matched {
                        continue;
                    }
                }
                let opener_tab_id = popup.opener_target_id.as_ref().and_then(|oid| {
                    self.pages
                        .iter()
                        .find(|page| &page.target_id == oid)
                        .map(|page| page.id.to_string())
                });
                return Ok(popup.to_json(opener_tab_id));
            }
            if Instant::now() >= deadline {
                return Err(JxError::new(
                    ErrorKind::Timeout,
                    format!(
                        "timed out waiting for a popup{} ({} popup(s) seen so far)",
                        url_pattern
                            .map(|p| format!(" matching {p:?}"))
                            .unwrap_or_default(),
                        records.len()
                    ),
                ));
            }
            std::thread::sleep(Duration::from_millis(50));
        }
    }

    /// Bounded tab lifecycle event log (syncs first).
    pub fn tab_events(&mut self) -> Value {
        self.sync_tabs();
        json!({
            "events": self.tab_events,
            "dropped": self.tab_events_dropped,
        })
    }

    // ----- Browser permissions -----

    fn permission_conn(&mut self) -> JxResult<&mut CdpConnection> {
        if self.permission_conn.is_none() {
            self.permission_conn = Some(self.browser_conn()?);
        }
        Ok(self.permission_conn.as_mut().expect("just set"))
    }

    /// Grant/deny/prompt one browser permission for an origin
    /// (default: the active page's origin). Held on the persistent
    /// permission connection: Chromium resets DevTools-granted
    /// permissions when the granting session disconnects.
    pub fn set_permission(
        &mut self,
        name: &str,
        setting: &str,
        origin: Option<&str>,
    ) -> JxResult<Value> {
        let cdp_name = cdp_permission_name(name).ok_or_else(|| {
            JxError::invalid_argument(format!(
                "unknown permission {name:?}; use geolocation, notifications, camera, \
                 microphone, clipboard-read, clipboard-write, or a CDP PermissionType name"
            ))
        })?;
        if !matches!(setting, "granted" | "denied" | "prompt") {
            return Err(JxError::invalid_argument(
                "setting must be granted, denied, or prompt",
            ));
        }
        let origin = match origin {
            Some(o) => validate_origin(o)?,
            None => {
                let page = self.active()?;
                let origin = page
                    .evaluate("location.origin")?
                    .as_str()
                    .unwrap_or_default()
                    .to_string();
                validate_origin(&origin).map_err(|_| {
                    JxError::invalid_argument(
                        "set_permission needs an origin (active page is not on an http(s) origin)",
                    )
                })?
            }
        };
        if self.permissions.len() >= 256
            && !self
                .permissions
                .contains_key(&(origin.clone(), cdp_name.to_string()))
        {
            return Err(JxError::new(
                ErrorKind::ResourceExhausted,
                "permission grant limit reached (256 per session)",
            ));
        }
        let mut params = json!({
            "permission": { "name": cdp_name },
            "setting": setting,
            "origin": origin,
        });
        if let Some(ctx) = self.process.context_id() {
            params["browserContextId"] = json!(ctx);
        }
        self.permission_conn()?
            .call("Browser.setPermission", params)?;
        self.permissions
            .insert((origin.clone(), cdp_name.to_string()), setting.to_string());
        self.touch();
        Ok(json!({
            "permission": cdp_name,
            "setting": setting,
            "origin": origin,
        }))
    }

    /// Permissions this session has set (CDP has no query API for
    /// DevTools-set permissions, so this is the session's own
    /// record, including the emulation geolocation grant).
    pub fn list_permissions(&self) -> Value {
        let permissions: Vec<Value> = self
            .permissions
            .iter()
            .map(|((origin, name), setting)| {
                json!({ "origin": origin, "permission": name, "setting": setting })
            })
            .collect();
        json!({ "permissions": permissions })
    }

    /// Reset every DevTools-set permission in the session. If
    /// geolocation emulation is active its grant is re-applied
    /// (the emulation state still asks for it) and reported.
    pub fn reset_permissions(&mut self) -> JxResult<Value> {
        let mut params = json!({});
        if let Some(ctx) = self.process.context_id() {
            params["browserContextId"] = json!(ctx);
        }
        if self.permission_conn.is_some() {
            self.permission_conn()?
                .call("Browser.resetPermissions", params)?;
        }
        self.permissions.clear();
        let regranted = if self.emulation.geolocation.is_some() {
            self.grant_geolocation_permission()?;
            true
        } else {
            false
        };
        self.touch();
        Ok(json!({
            "reset": true,
            "emulation_geolocation_regranted": regranted,
        }))
    }

    // ----- Clipboard -----

    /// Clipboard APIs require a focused document; headless pages
    /// report no focus until focus emulation is on (verified
    /// Chrome 159: granted permission alone still yields
    /// NotAllowedError). Best-effort: failures surface as the
    /// clipboard call's own error.
    /// Grant a clipboard permission for the active origin via
    /// `Browser.grantPermissions` (PermissionType enum) on the
    /// persistent permission connection. Verified Chrome 159:
    /// `Browser.setPermission` with the `clipboard-write`
    /// descriptor is accepted but `writeText` still throws
    /// NotAllowedError; the grantPermissions path works. Recorded
    /// in `list_permissions` under the descriptor name.
    fn grant_clipboard(&mut self, enum_name: &str, descriptor: &str) -> JxResult<()> {
        let origin = {
            let page = self.active()?;
            let origin = page
                .evaluate("location.origin")?
                .as_str()
                .unwrap_or_default()
                .to_string();
            validate_origin(&origin).map_err(|_| {
                JxError::invalid_argument(
                    "clipboard needs an http(s) origin (active page is not on one)",
                )
            })?
        };
        let mut params = json!({
            "permissions": [enum_name],
            "origin": origin,
        });
        if let Some(ctx) = self.process.context_id() {
            params["browserContextId"] = json!(ctx);
        }
        self.permission_conn()?
            .call("Browser.grantPermissions", params)?;
        self.permissions
            .insert((origin, descriptor.to_string()), "granted".to_string());
        Ok(())
    }

    fn focus_for_clipboard(&mut self) {
        if let Ok(page) = self.active() {
            let _ = page.conn.call("Page.bringToFront", json!({}));
            let _ = page.conn.call(
                "Emulation.setFocusEmulationEnabled",
                json!({ "enabled": true }),
            );
        }
    }

    /// Write text to the page clipboard (INTERACT at the API
    /// layer). Grants the sanitized-write permission for the
    /// active origin first (recorded in `list_permissions`), then
    /// `navigator.clipboard.writeText`. The text is never logged,
    /// traced (length only), or recorded as a replay step.
    /// Bounded to 256 KiB.
    pub fn clipboard_write(&mut self, text: &str) -> JxResult<Value> {
        const MAX_CLIPBOARD_BYTES: usize = 256 * 1024;
        if text.len() > MAX_CLIPBOARD_BYTES {
            return Err(JxError::invalid_argument(format!(
                "clipboard text is {} bytes, cap is {MAX_CLIPBOARD_BYTES}",
                text.len()
            )));
        }
        self.grant_clipboard("clipboardSanitizedWrite", "clipboard-write")?;
        self.focus_for_clipboard();
        let page = self.active()?;
        page.record("clipboard_write", json!({ "chars": text.chars().count() }));
        let expr = format!(
            "(async () => {{ try {{ window.focus(); await navigator.clipboard.writeText({}); return {{ ok: true }}; }} catch (e) {{ return {{ ok: false, error: String(e && e.name || 'Error') }}; }} }})()",
            serde_json::to_string(text)?
        );
        let result = page.evaluate(&expr)?;
        // Always run the fallback copy too: on macOS headless,
        // writeText can report success without landing anything
        // (verified CI), and the fallback is idempotent.
        let method = if result.get("ok").and_then(Value::as_bool) == Some(true) {
            "async+fallback"
        } else {
            "fallback"
        };
        {
            // Headless Chromium throws NotAllowedError from
            // writeText even with the permission granted and the
            // document focused (verified Chrome 159): it wants
            // transient activation. A real Ctrl+C key event over a
            // selected scratch textarea is the honest fallback —
            // same clipboard, browser-mediated.
            let setup = format!(
                "(() => {{ const ta = document.createElement('textarea'); ta.value = {}; ta.style.position = 'fixed'; ta.style.opacity = '0'; document.body.appendChild(ta); ta.focus(); ta.select(); window.__jxClipTa = ta; try {{ document.execCommand('copy'); }} catch (e) {{}} return ta.value.length; }})()",
                serde_json::to_string(text)?
            );
            page.evaluate(&setup)?;
            let copied = super::actions::press_key(&mut page.conn, copy_chord());
            // Let the renderer apply the shortcut before removing the
            // scratch element (macOS clipboard sync lags the key event).
            std::thread::sleep(std::time::Duration::from_millis(200));
            let _ = page.evaluate(
                "(() => { if (window.__jxClipTa) { window.__jxClipTa.remove(); delete window.__jxClipTa; } })()",
            );
            copied.map_err(|e| {
                JxError::new(
                    ErrorKind::Protocol,
                    format!(
                        "clipboard write failed ({}; Ctrl+C fallback: {e})",
                        result
                            .get("error")
                            .and_then(Value::as_str)
                            .unwrap_or("unknown")
                    ),
                )
            })?;
        }
        // Verify by pasting back into a scratch textarea: macOS
        // headless reports write success without landing anything,
        // and claiming written=true there would be a lie.
        page.evaluate(
            "(() => { const ta = document.createElement('textarea'); ta.style.position = 'fixed'; ta.style.opacity = '0'; document.body.appendChild(ta); ta.focus(); window.__jxClipTa = ta; try { document.execCommand('paste'); } catch (e) {} })()",
        )?;
        let _ = super::actions::press_key(&mut page.conn, paste_chord());
        std::thread::sleep(std::time::Duration::from_millis(200));
        let read_back = page.evaluate(
            "(() => { const ta = window.__jxClipTa; const t = ta ? ta.value : ''; if (ta) { ta.remove(); delete window.__jxClipTa; } return t; })()",
        )?;
        if read_back.as_str() != Some(text) {
            return Err(JxError::new(
                ErrorKind::Protocol,
                "clipboard write did not land (paste-back mismatch; \
                 platform headless clipboard may be unavailable)",
            ));
        }
        self.touch();
        Ok(json!({ "written": true, "chars": text.chars().count(), "method": method }))
    }

    /// Read the page clipboard (ADMIN at the API layer: it may
    /// hold passwords/tokens copied outside the browser). Grants
    /// clipboard-read for the active origin first. Returns at most
    /// 256 KiB of text with a `truncated` flag; the content is
    /// never logged or traced (length only).
    pub fn clipboard_read(&mut self) -> JxResult<Value> {
        const MAX_CLIPBOARD_CHARS: usize = 256 * 1024;
        self.grant_clipboard("clipboardReadWrite", "clipboard-read")?;
        self.focus_for_clipboard();
        let page = self.active()?;
        let expr = format!(
            "(async () => {{ try {{ window.focus(); const t = await navigator.clipboard.readText(); return {{ ok: true, text: t.slice(0, {MAX_CLIPBOARD_CHARS}), chars: t.length }}; }} catch (e) {{ return {{ ok: false, error: String(e && e.name || 'Error') }}; }} }})()"
        );
        let mut result = page.evaluate(&expr)?;
        // macOS headless: readText can succeed with empty text even
        // after a successful write; treat empty as "try fallback"
        // and keep whichever returns content.
        let async_empty = result.get("ok").and_then(Value::as_bool) == Some(true)
            && result.get("chars").and_then(Value::as_u64) == Some(0);
        if result.get("ok").and_then(Value::as_bool) != Some(true) || async_empty {
            // Same headless NotAllowedError as write: paste into a
            // scratch textarea with a real Ctrl+V and read it back.
            page.evaluate(
                "(() => { const ta = document.createElement('textarea'); ta.style.position = 'fixed'; ta.style.opacity = '0'; document.body.appendChild(ta); ta.focus(); window.__jxClipTa = ta; try { document.execCommand('paste'); } catch (e) {} })()",
            )?;
            let pasted = super::actions::press_key(&mut page.conn, paste_chord());
            std::thread::sleep(std::time::Duration::from_millis(200));
            let read_back = page.evaluate(&format!(
                "(() => {{ const ta = window.__jxClipTa; const t = ta ? ta.value : ''; if (ta) {{ ta.remove(); delete window.__jxClipTa; }} return {{ ok: true, text: t.slice(0, {MAX_CLIPBOARD_CHARS}), chars: t.length }}; }})()"
            ));
            pasted.map_err(|e| {
                JxError::new(
                    ErrorKind::Protocol,
                    format!(
                        "clipboard read failed ({}; Ctrl+V fallback: {e})",
                        result
                            .get("error")
                            .and_then(Value::as_str)
                            .unwrap_or("unknown")
                    ),
                )
            })?;
            result = read_back?;
            if let Some(obj) = result.as_object_mut() {
                obj.insert("method".into(), json!("fallback"));
            }
        }
        let text = result
            .get("text")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_string();
        let chars = result.get("chars").and_then(Value::as_u64).unwrap_or(0);
        let page = self.active()?;
        page.record("clipboard_read", json!({ "chars": chars }));
        self.touch();
        Ok(json!({
            "text": text,
            "chars": chars,
            "truncated": chars as usize > MAX_CLIPBOARD_CHARS,
            "method": result.get("method").and_then(Value::as_str).unwrap_or("async"),
        }))
    }
}

/// Copy/paste shortcut for the host Chromium runs on: macOS uses
/// Cmd, other platforms Ctrl. The fallback key event must match the
/// browser's own shortcut or it silently does nothing.
fn copy_chord() -> &'static str {
    if cfg!(target_os = "macos") {
        "Meta+C"
    } else {
        "Control+C"
    }
}

fn paste_chord() -> &'static str {
    if cfg!(target_os = "macos") {
        "Meta+V"
    } else {
        "Control+V"
    }
}

/// Session permission record: (origin, CDP permission name) ->
/// setting. Origin may be empty for a session-wide emulation grant
/// made before first navigation.
pub type PermissionRecord = BTreeMap<(String, String), String>;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn permission_names_and_origin_validation() {
        assert_eq!(cdp_permission_name("camera"), Some("camera"));
        assert_eq!(cdp_permission_name("videoCapture"), Some("camera"));
        assert_eq!(cdp_permission_name("microphone"), Some("microphone"));
        assert_eq!(
            cdp_permission_name("clipboardReadWrite"),
            Some("clipboard-read")
        );
        assert_eq!(cdp_permission_name("geolocation"), Some("geolocation"));
        assert_eq!(cdp_permission_name("root-access"), None);
        assert_eq!(
            validate_origin("http://127.0.0.1:8080").unwrap(),
            "http://127.0.0.1:8080"
        );
        assert!(validate_origin("http://example.com/path").is_err());
        assert!(validate_origin("example.com").is_err());
        assert!(validate_origin("http://user@example.com").is_err());
        assert!(validate_origin("file:///etc").is_err());
    }
}
