//! One CDP page: navigation, inspection, actions, screenshot, network.

use jx_cdp::CdpConnection;
use jx_core::{
    BoundingBox, ElementInfo, ErrorKind, InteractiveQuery, JxError, JxResult, Locator,
    NetworkEvent, ScreenshotFormat, ScreenshotOptions, TabId,
};
use jx_dom::snapshot::{
    build_snapshot, filter_snapshot, resolve_locator, resolve_locator_any, resolve_locator_wait,
    ElementSnapshot, LocatorOutcome,
};
use jx_network::{policy::NavigationPolicy, recorder::NetworkRecorder};
use serde_json::{json, Value};
use std::time::{Duration, Instant};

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
    next_dialog_handler: bool,
    /// Last compact snapshot and its id, for `since` diffs. Bounded:
    /// only the most recent snapshot is retained.
    last_compact: Option<jx_compress::CompactPage>,
    next_snapshot_id: u64,
    /// Bounded action trace for debugging agent runs (see `trace_bundle`).
    trace: Vec<Value>,
}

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
    ) -> Self {
        let mut conn = conn;
        // SSRF enforcement on *every* request, not just the initial goto:
        // redirects, subresources, form posts and page fetch() all pause in
        // the Fetch domain and are checked against the same policy before
        // Chromium connects. A request that arrives while no agent call is
        // pumping the socket simply stays paused (fail-closed) until the
        // next call processes it.
        let intercept_policy = policy.clone();
        conn.set_interceptor(Box::new(move |ev| {
            if ev.method != "Fetch.requestPaused" {
                return None;
            }
            let request_id = ev.params.get("requestId")?.as_str()?.to_string();
            let url = ev
                .params
                .get("request")
                .and_then(|r| r.get("url"))
                .and_then(Value::as_str)
                .unwrap_or("");
            match intercept_policy.check(url) {
                jx_network::CheckOutcome::Allow => Some((
                    "Fetch.continueRequest".to_string(),
                    json!({ "requestId": request_id }),
                )),
                jx_network::CheckOutcome::Block(reason) => {
                    jx_core::log::warn(
                        "jx-session",
                        &format!("blocked request to {url}: {reason}"),
                    );
                    Some((
                        "Fetch.failRequest".to_string(),
                        json!({
                            "requestId": request_id,
                            "errorReason": "BlockedByClient",
                        }),
                    ))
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
            next_dialog_handler: false,
            last_compact: None,
            next_snapshot_id: 1,
            trace: Vec::new(),
        }
    }

    /// Enable the CDP domains the page uses. Idempotent per domain.
    pub fn enable_domains(&mut self) -> JxResult<()> {
        // Independent enables: pipeline them into one round trip of waiting.
        self.conn.call_many(&[
            ("Page.enable", json!({})),
            ("Runtime.enable", json!({})),
            ("Network.enable", json!({})),
            (
                "Fetch.enable",
                json!({ "patterns": [{ "urlPattern": "*" }] }),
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
        if enabled {
            self.conn.call(
                "Fetch.enable",
                json!({ "patterns": [{ "urlPattern": "*" }] }),
            )?;
        } else {
            self.conn.call("Fetch.disable", json!({}))?;
        }
        Ok(())
    }

    /// Append to the bounded action trace (oldest entries drop past 1000).
    fn record(&mut self, action: &str, detail: Value) {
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
        self.recorder.drain_connection(&mut self.conn);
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
            "screenshot": { "mime": mime, "base64": shot },
        }))
    }

    // ----- Navigation -----

    /// Navigate and wait for the load event. Rejects URLs the policy blocks.
    pub fn goto(&mut self, url: &str) -> JxResult<()> {
        match self.policy.check(url) {
            jx_network::CheckOutcome::Allow => {}
            jx_network::CheckOutcome::Block(reason) => {
                return Err(JxError::new(
                    ErrorKind::PermissionDenied,
                    format!("navigation blocked: {reason}"),
                )
                .with_details(json!({ "url": url })));
            }
        }
        let result = self.conn.call("Page.navigate", json!({ "url": url }))?;
        if let Some(err) = result.get("errorText").and_then(Value::as_str) {
            return Err(JxError::new(
                ErrorKind::NavigationFailed,
                format!("navigation to {url} failed: {err}"),
            ));
        }
        self.record(
            "goto",
            json!({ "url": jx_network::redact::redact_url(url) }),
        );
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
                    self.recorder.handle(&ev);
                    match ev.method.as_str() {
                        "Page.loadEventFired" => ready = true,
                        "Page.javascriptDialogOpening" => {
                            // Auto-dismiss unless the caller opted into handling.
                            if !self.next_dialog_handler {
                                let kind = ev
                                    .params
                                    .get("type")
                                    .and_then(Value::as_str)
                                    .unwrap_or("alert");
                                let _ = self.conn.call(
                                    "Page.handleJavaScriptDialog",
                                    json!({ "accept": kind != "beforeunload" }),
                                );
                            }
                        }
                        _ => {}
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
        self.history(-1)
    }

    pub fn forward(&mut self) -> JxResult<()> {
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
                    self.recorder.handle(&ev);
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

    /// Wait until the URL matches `pattern` (substring or prefix).
    pub fn wait_for_url(&mut self, pattern: &str) -> JxResult<()> {
        let pat = serde_json::to_string(pattern)?;
        self.wait_for_function(&format!("location.href.includes({pat})"))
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
            "Array.from(document.querySelectorAll('a[href]')).map(a => ({ text: (a.innerText||'').trim().slice(0,200), href: a.href }))",
        )?;
        Ok(v.as_array().cloned().unwrap_or_default())
    }

    pub fn get_forms(&mut self) -> JxResult<Vec<Value>> {
        let v = jx_dom::dom::evaluate(
            &mut self.conn,
            "Array.from(document.forms).map(f => ({ action: f.action, method: f.method, fields: Array.from(f.elements).map(e => ({ tag: e.tagName.toLowerCase(), name: e.name, type: e.type || null, value: (e.type === 'password' ? null : e.value) })) }))",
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

    pub fn evaluate(&mut self, expression: &str) -> JxResult<Value> {
        jx_dom::dom::evaluate(&mut self.conn, expression)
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
        super::actions::press_key(&mut self.conn, key)
    }

    pub fn scroll(&mut self, selector: Option<&str>, dx: f64, dy: f64) -> JxResult<()> {
        super::actions::scroll(&mut self.conn, selector, dx, dy)
    }

    pub fn select_option(&mut self, locator: &Locator, value: &str) -> JxResult<LocatorOutcome> {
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
        if let Some(clip) = opts.clip {
            params["clip"] = json!({ "x": clip.x, "y": clip.y, "width": clip.width, "height": clip.height, "scale": 1 });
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
        } else if let Some(sel) = &opts.element {
            let box_json = jx_dom::dom::evaluate(
                &mut self.conn,
                &format!("(() => {{ const el = document.querySelector({sel}); if (!el) return null; const r = el.getBoundingClientRect(); return {{ x: r.x, y: r.y, width: r.width, height: r.height }}; }})()", sel = serde_json::to_string(sel)?),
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

    // ----- Network -----

    /// Drain recorded CDP events into the recorder and return all events so far.
    pub fn network_events(&mut self) -> Vec<NetworkEvent> {
        self.recorder.drain_connection(&mut self.conn);
        self.recorder.events().to_vec()
    }

    /// Clear the recorded network log.
    pub fn clear_network_log(&mut self) {
        self.recorder.clear();
    }

    /// Console messages captured since the last call.
    pub fn console_logs(&mut self) -> Vec<Value> {
        let mut out = Vec::new();
        for ev in self.conn.take_buffered_events() {
            if ev.method == "Runtime.consoleAPICalled" {
                out.push(json!({
                    "type": ev.params.get("type"),
                    "text": ev.params.get("args").and_then(Value::as_array).map(|args| args.iter().map(|a| a.get("value").cloned().unwrap_or(Value::Null)).collect::<Vec<_>>()),
                    "timestamp": ev.params.get("timestamp"),
                }));
            } else if ev.method == "Runtime.exceptionThrown" {
                out.push(json!({
                    "type": "error",
                    "text": ev.params.pointer("/exceptionDetails/text"),
                }));
            } else {
                self.recorder.handle(&ev);
            }
        }
        out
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

#[cfg(test)]
mod tests {
    use super::base64_decode;

    #[test]
    fn base64_roundtrip_known_vector() {
        // "hello world" encodes to aGVsbG8gd29ybGQ=
        assert_eq!(base64_decode("aGVsbG8gd29ybGQ=").unwrap(), b"hello world");
        // PNG magic: iVBORw0KGgo=
        assert_eq!(base64_decode("iVBORw0KGgo=").unwrap(), b"\x89PNG\r\n\x1a\n");
        assert!(base64_decode("!!invalid!!").is_err());
    }
}
