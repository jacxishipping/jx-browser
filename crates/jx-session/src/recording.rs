//! Session recording export, replay, and timed frame bundles.
//!
//! While an agent drives a page, replayable actions are also captured
//! as structured steps (see `Page::record_step`, called from the
//! action methods in `page.rs`). The export is a JSON step list plus
//! generated TypeScript/Python SDK code. Anything sensitive is a
//! placeholder, never a value: typed/filled text, select values,
//! upload file paths, dialog prompt text, wait-for-text/URL patterns,
//! single-character key presses, and URLs whose redacted form differs
//! from the original (credential-bearing query strings). Cookie
//! values and evaluate expressions are never recorded at all — there
//! is no evaluate step, and replay rejects one outright rather than
//! becoming an arbitrary-code path. Replay executes only the
//! validated step vocabulary below, through the same Page methods
//! (and therefore the same SSRF policy, auto-wait and strict-locator
//! semantics) as live agent calls.

use super::page::{LoadState, Page, SelectorState};
use jx_core::{ErrorKind, JxError, JxResult, Locator};
use serde_json::{json, Map, Value};
use std::time::{Duration, Instant};

/// Recorded steps retained per page (oldest drop past this).
pub const MAX_RECORDED_STEPS: usize = 1000;
/// Steps accepted in one replay.
pub const MAX_REPLAY_STEPS: usize = 500;
/// Frame-bundle caps: duration, frames, and total base64 bytes.
pub const MAX_BUNDLE_DURATION_MS: u64 = 30_000;
pub const MAX_BUNDLE_FRAMES: usize = 300;
pub const MAX_BUNDLE_BASE64_BYTES: usize = 32 * 1024 * 1024;

/// The only actions replay will execute. Anything else — notably
/// `evaluate` — is rejected during validation, before any step runs.
const REPLAYABLE: &[&str] = &[
    "goto",
    "back",
    "forward",
    "reload",
    "click",
    "double_click",
    "hover",
    "fill",
    "type",
    "press",
    "scroll",
    "select_option",
    "check",
    "uncheck",
    "drag_and_drop",
    "upload_files",
    "wait_for_selector",
    "wait_for_text",
    "wait_for_url",
    "wait_for_load_state",
    "set_dialog_policy",
];

impl Page {
    /// Capture one replayable step. No-op while replaying, so a
    /// replay does not append itself to the recording.
    pub(crate) fn record_step(&mut self, step: Value) {
        if self.replaying {
            return;
        }
        if self.steps.len() >= MAX_RECORDED_STEPS {
            self.steps.remove(0);
        }
        self.steps.push(step);
    }

    /// Register a redaction placeholder (`{{fill_1}}`) and return its
    /// token for embedding in a step. The real value is never stored.
    pub(crate) fn placeholder(&mut self, kind: &str) -> String {
        let n = self.placeholders.len() + 1;
        let name = format!("{kind}_{n}");
        self.placeholders
            .push(json!({ "name": name, "kind": kind }));
        format!("{{{{{name}}}}}")
    }

    /// The recording export: JSON steps, the placeholder list the
    /// caller must supply at replay time, and generated SDK code for
    /// both SDKs (placeholders read from environment variables).
    pub fn recording_export(&self) -> Value {
        json!({
            "version": 1,
            "steps": self.steps,
            "placeholders": self.placeholders,
            "typescript": codegen_typescript(&self.steps, &self.placeholders),
            "python": codegen_python(&self.steps, &self.placeholders),
            "notes": "Typed text, select values, upload paths, dialog prompt text, \
                      wait patterns and credential-bearing URLs are placeholders, \
                      never values. Supply them as replay substitutions (or the \
                      environment variables in the generated code). Frame-scoped, \
                      emulation, cookie, routing and evaluate actions are not recorded.",
        })
    }

    /// Execute a validated step list against this page. Validation of
    /// the whole list (vocabulary, field bounds, placeholder
    /// substitutions present) happens before the first step runs, so
    /// a malformed recording never half-executes. Each step runs
    /// under `step_timeout` (applied to the page's action/navigation
    /// timeouts for the duration); with `stop_on_error` the first
    /// failure ends the replay and is reported with its step index.
    pub fn replay(
        &mut self,
        steps: &Value,
        substitutions: &Value,
        step_timeout: Duration,
        stop_on_error: bool,
    ) -> JxResult<Value> {
        let steps = validate_steps(steps, substitutions)?;
        let saved_action = self.action_timeout;
        let saved_nav = self.navigation_timeout;
        self.action_timeout = step_timeout;
        self.navigation_timeout = step_timeout;
        self.replaying = true;
        let mut results = Vec::new();
        let mut failed_at: Option<usize> = None;
        for (i, step) in steps.iter().enumerate() {
            let started = Instant::now();
            let action = step["action"].as_str().unwrap_or_default().to_string();
            match self.run_step(step, step_timeout) {
                Ok(()) => results.push(json!({
                    "index": i, "action": action, "ok": true,
                    "duration_ms": started.elapsed().as_millis() as u64,
                })),
                Err(e) => {
                    results.push(json!({
                        "index": i, "action": action, "ok": false,
                        "duration_ms": started.elapsed().as_millis() as u64,
                        "error": e.message, "kind": format!("{:?}", e.kind),
                    }));
                    failed_at = Some(i);
                    if stop_on_error {
                        break;
                    }
                }
            }
        }
        self.replaying = false;
        self.action_timeout = saved_action;
        self.navigation_timeout = saved_nav;
        Ok(json!({
            "steps_total": steps.len(),
            "steps_run": results.len(),
            "failed_at": failed_at,
            "results": results,
        }))
    }

    fn run_step(&mut self, step: &Value, timeout: Duration) -> JxResult<()> {
        let action = step["action"].as_str().unwrap_or_default();
        let locator = |key: &str| -> JxResult<Locator> {
            serde_json::from_value(step[key].clone())
                .map_err(|e| JxError::invalid_argument(format!("invalid locator: {e}")))
        };
        let text = |key: &str| step[key].as_str().unwrap_or_default().to_string();
        match action {
            "goto" => self.goto(&text("url")),
            "back" => self.back(),
            "forward" => self.forward(),
            "reload" => self.reload(),
            "click" => self.click(&locator("locator")?).map(|_| ()),
            "double_click" => self.double_click(&locator("locator")?).map(|_| ()),
            "hover" => self.hover(&locator("locator")?).map(|_| ()),
            "fill" => self.fill(&locator("locator")?, &text("text")).map(|_| ()),
            "type" => self
                .type_text(&locator("locator")?, &text("text"))
                .map(|_| ()),
            "press" => self.press(&text("key")),
            "scroll" => self.scroll(
                step.get("selector").and_then(Value::as_str),
                step.get("dx").and_then(Value::as_f64).unwrap_or(0.0),
                step.get("dy").and_then(Value::as_f64).unwrap_or(0.0),
            ),
            "select_option" => self
                .select_option(&locator("locator")?, &text("value"))
                .map(|_| ()),
            "check" => self.check(&locator("locator")?).map(|_| ()),
            "uncheck" => self.uncheck(&locator("locator")?).map(|_| ()),
            "drag_and_drop" => self
                .drag_and_drop(&locator("source")?, &locator("target")?)
                .map(|_| ()),
            "upload_files" => {
                let files: Vec<String> = step["files"]
                    .as_array()
                    .map(|a| {
                        a.iter()
                            .filter_map(|v| v.as_str().map(str::to_string))
                            .collect()
                    })
                    .unwrap_or_default();
                self.upload_files(&locator("locator")?, &files).map(|_| ())
            }
            "wait_for_selector" => {
                let state = step
                    .get("state")
                    .and_then(Value::as_str)
                    .and_then(SelectorState::parse)
                    .unwrap_or(SelectorState::Visible);
                self.wait_for_selector(&text("selector"), state, timeout)
                    .map(|_| ())
            }
            "wait_for_text" => self
                .wait_for_text(
                    &text("text"),
                    step.get("selector").and_then(Value::as_str),
                    step.get("case_sensitive")
                        .and_then(Value::as_bool)
                        .unwrap_or(false),
                    timeout,
                )
                .map(|_| ()),
            "wait_for_url" => self
                .wait_for_url_timeout(&text("pattern"), timeout)
                .map(|_| ()),
            "wait_for_load_state" => {
                let state = step
                    .get("state")
                    .and_then(Value::as_str)
                    .and_then(LoadState::parse)
                    .unwrap_or(LoadState::Load);
                self.wait_for_load_state_timeout(state, timeout).map(|_| ())
            }
            "set_dialog_policy" => {
                let policy = match text("policy").as_str() {
                    "accept" => super::page::DialogPolicy::Accept,
                    _ => super::page::DialogPolicy::Dismiss,
                };
                let prompt = step
                    .get("prompt_text")
                    .and_then(Value::as_str)
                    .map(str::to_string);
                self.set_dialog_policy(policy, prompt);
                Ok(())
            }
            // validate_steps already rejected everything else.
            other => Err(JxError::invalid_argument(format!(
                "step action {other:?} is not replayable"
            ))),
        }
    }

    /// Timed JPEG frame bundle from the screencast: frames with
    /// relative timestamps and a manifest. This is deliberately not
    /// called video — there is no encoder without new dependencies,
    /// and a frame sequence with timestamps is the honest artifact
    /// (assemble with ffmpeg if a container is needed). Screencast
    /// frames arrive on visual change, so a static page yields few
    /// frames. Bounded by duration, frame count, and total size;
    /// hitting a cap ends the bundle with `truncated: true`.
    pub fn capture_frame_bundle(
        &mut self,
        duration_ms: u64,
        max_frames: usize,
        quality: u8,
        max_width: u32,
        max_height: u32,
    ) -> JxResult<Value> {
        if !(100..=MAX_BUNDLE_DURATION_MS).contains(&duration_ms) {
            return Err(JxError::invalid_argument(format!(
                "duration_ms must be 100..={MAX_BUNDLE_DURATION_MS}"
            )));
        }
        if max_frames == 0 || max_frames > MAX_BUNDLE_FRAMES {
            return Err(JxError::invalid_argument(format!(
                "max_frames must be 1..={MAX_BUNDLE_FRAMES}"
            )));
        }
        if quality == 0 || quality > 100 {
            return Err(JxError::invalid_argument("quality must be 1..=100"));
        }
        if max_width == 0 || max_width > 1920 || max_height == 0 || max_height > 1920 {
            return Err(JxError::invalid_argument(
                "max_width/max_height must be 1..=1920",
            ));
        }
        self.start_screencast("jpeg", quality, max_width, max_height, 1)?;
        let started = Instant::now();
        let deadline = started + Duration::from_millis(duration_ms);
        let mut frames = Vec::new();
        let mut total_bytes = 0usize;
        let mut truncated = false;
        let result = loop {
            if frames.len() >= max_frames {
                truncated = true;
                break Ok(());
            }
            let remaining = deadline.saturating_duration_since(Instant::now());
            if remaining.is_zero() {
                break Ok(());
            }
            match self.screencast_frame(remaining.min(Duration::from_millis(250))) {
                Ok(Some(frame)) => {
                    let _ = self.ack_screencast_frame(frame.session_id);
                    if total_bytes + frame.data.len() > MAX_BUNDLE_BASE64_BYTES {
                        truncated = true;
                        break Ok(());
                    }
                    total_bytes += frame.data.len();
                    frames.push(json!({
                        "index": frames.len(),
                        "at_ms": started.elapsed().as_millis() as u64,
                        "timestamp": frame.timestamp,
                        "width": frame.device_width,
                        "height": frame.device_height,
                        "mime_type": "image/jpeg",
                        "data": frame.data,
                    }));
                }
                Ok(None) => {}
                Err(e) => break Err(e),
            }
        };
        let _ = self.stop_screencast();
        result?;
        Ok(json!({
            "format": "jpeg-frame-bundle",
            "duration_ms": started.elapsed().as_millis() as u64,
            "frame_count": frames.len(),
            "total_base64_bytes": total_bytes,
            "truncated": truncated,
            "frames": frames,
            "notes": "Timed JPEG frames with relative at_ms timestamps, not an encoded \
                      video container. Screencast frames arrive on visual change; a \
                      static page yields few frames. Assemble with e.g. ffmpeg -framerate \
                      if a video file is needed.",
        }))
    }
}

/// Validate a replay step list and substitute placeholders. Returns
/// the resolved steps. Rejects unknown actions (including evaluate),
/// oversized fields, and missing substitutions — all before any
/// step executes.
pub fn validate_steps(steps: &Value, substitutions: &Value) -> JxResult<Vec<Value>> {
    let arr = steps
        .as_array()
        .ok_or_else(|| JxError::invalid_argument("steps must be an array"))?;
    if arr.is_empty() || arr.len() > MAX_REPLAY_STEPS {
        return Err(JxError::invalid_argument(format!(
            "steps must contain 1..={MAX_REPLAY_STEPS} steps"
        )));
    }
    let subs: &Map<String, Value> = match substitutions {
        Value::Object(m) => m,
        Value::Null => {
            return validate_steps(steps, &json!({}));
        }
        _ => return Err(JxError::invalid_argument("substitutions must be an object")),
    };
    if subs.len() > MAX_REPLAY_STEPS {
        return Err(JxError::invalid_argument("too many substitutions"));
    }
    let mut out = Vec::with_capacity(arr.len());
    for (i, step) in arr.iter().enumerate() {
        let obj = step
            .as_object()
            .ok_or_else(|| JxError::invalid_argument(format!("step {i} must be an object")))?;
        let action = obj
            .get("action")
            .and_then(Value::as_str)
            .ok_or_else(|| JxError::invalid_argument(format!("step {i} is missing \"action\"")))?;
        if action == "evaluate" {
            return Err(JxError::new(
                ErrorKind::PermissionDenied,
                format!(
                    "step {i}: evaluate steps are never replayable; replay is not an \
                     arbitrary-code path (use browser_evaluate with ADMIN directly)"
                ),
            ));
        }
        if !REPLAYABLE.contains(&action) {
            return Err(JxError::invalid_argument(format!(
                "step {i}: unknown or non-replayable action {action:?}"
            )));
        }
        // Bound every string field; locators are validated by
        // deserializing them here so a bad locator fails up front.
        let mut resolved = Map::new();
        for (k, v) in obj {
            resolved.insert(k.clone(), substitute(v, subs, i)?);
        }
        for key in ["locator", "source", "target"] {
            if let Some(loc) = resolved.get(key) {
                let parsed: Locator = serde_json::from_value(loc.clone()).map_err(|e| {
                    JxError::invalid_argument(format!("step {i}: invalid {key}: {e}"))
                })?;
                if parsed.field_count() == 0 {
                    return Err(JxError::invalid_argument(format!(
                        "step {i}: {key} sets no locator strategy"
                    )));
                }
            }
        }
        let needs_locator = matches!(
            action,
            "click"
                | "double_click"
                | "hover"
                | "fill"
                | "type"
                | "select_option"
                | "check"
                | "uncheck"
                | "upload_files"
        );
        if needs_locator && !resolved.contains_key("locator") {
            return Err(JxError::invalid_argument(format!(
                "step {i}: {action} needs a locator"
            )));
        }
        if action == "drag_and_drop"
            && (!resolved.contains_key("source") || !resolved.contains_key("target"))
        {
            return Err(JxError::invalid_argument(format!(
                "step {i}: drag_and_drop needs source and target"
            )));
        }
        if action == "goto" && resolved.get("url").and_then(Value::as_str).is_none() {
            return Err(JxError::invalid_argument(format!(
                "step {i}: goto needs a url string"
            )));
        }
        if action == "upload_files" {
            let files = resolved.get("files").and_then(Value::as_array);
            match files {
                Some(f) if !f.is_empty() && f.len() <= 32 && f.iter().all(Value::is_string) => {}
                _ => {
                    return Err(JxError::invalid_argument(format!(
                        "step {i}: upload_files needs files: 1..=32 path strings \
                         (supply the placeholder substitution as an array)"
                    )))
                }
            }
        }
        out.push(Value::Object(resolved));
    }
    Ok(out)
}

/// Replace a whole-string `{{name}}` placeholder with its
/// substitution (string, or array of strings for upload files).
/// Embedded placeholders inside a longer string are not expanded —
/// recordings only ever produce whole-string placeholders, and
/// partial expansion would make redaction boundaries fuzzy.
fn substitute(v: &Value, subs: &Map<String, Value>, step: usize) -> JxResult<Value> {
    match v {
        Value::String(s) => {
            if s.len() > 8192 {
                return Err(JxError::invalid_argument(format!(
                    "step {step}: string field exceeds 8192 bytes"
                )));
            }
            if let Some(name) = s
                .strip_prefix("{{")
                .and_then(|rest| rest.strip_suffix("}}"))
                .filter(|n| {
                    !n.is_empty() && n.chars().all(|c| c.is_ascii_alphanumeric() || c == '_')
                })
            {
                return subs.get(name).cloned().ok_or_else(|| {
                    JxError::invalid_argument(format!(
                        "step {step}: missing substitution for placeholder {name:?}"
                    ))
                });
            }
            Ok(v.clone())
        }
        Value::Array(a) => {
            if a.len() > 64 {
                return Err(JxError::invalid_argument(format!(
                    "step {step}: array field exceeds 64 entries"
                )));
            }
            a.iter()
                .map(|item| substitute(item, subs, step))
                .collect::<JxResult<Vec<_>>>()
                .map(Value::Array)
        }
        Value::Object(o) => {
            let mut out = Map::new();
            for (k, item) in o {
                out.insert(k.clone(), substitute(item, subs, step)?);
            }
            Ok(Value::Object(out))
        }
        _ => Ok(v.clone()),
    }
}

fn placeholder_names(placeholders: &[Value]) -> Vec<String> {
    placeholders
        .iter()
        .filter_map(|p| p["name"].as_str().map(str::to_string))
        .collect()
}

/// Render a step field as a code literal: placeholders become
/// variables, everything else a JSON literal (valid in both TS and
/// Python for the shapes steps carry, modulo true/false/null which
/// only appear inside locators as `exact`).
fn ts_literal(v: &Value) -> String {
    if let Some(s) = v.as_str() {
        if let Some(name) = s.strip_prefix("{{").and_then(|r| r.strip_suffix("}}")) {
            return name.to_string();
        }
    }
    serde_json::to_string(v).unwrap_or_else(|_| "null".to_string())
}

fn py_literal(v: &Value) -> String {
    if let Some(s) = v.as_str() {
        if let Some(name) = s.strip_prefix("{{").and_then(|r| r.strip_suffix("}}")) {
            return name.to_string();
        }
    }
    match v {
        Value::Bool(b) => if *b { "True" } else { "False" }.to_string(),
        Value::Null => "None".to_string(),
        Value::Array(a) => format!(
            "[{}]",
            a.iter().map(py_literal).collect::<Vec<_>>().join(", ")
        ),
        Value::Object(o) => format!(
            "{{{}}}",
            o.iter()
                .map(|(k, item)| format!(
                    "{}: {}",
                    serde_json::to_string(k).unwrap(),
                    py_literal(item)
                ))
                .collect::<Vec<_>>()
                .join(", ")
        ),
        _ => serde_json::to_string(v).unwrap_or_else(|_| "None".to_string()),
    }
}

fn codegen_typescript(steps: &[Value], placeholders: &[Value]) -> String {
    let mut out = String::from(
        "// Generated by jx-browser recording export. Placeholders (typed text,\n\
         // file paths, credential-bearing URLs) come from the environment.\n",
    );
    for name in placeholder_names(placeholders) {
        out.push_str(&format!(
            "const {name} = process.env.{} ?? \"\";\n",
            name.to_uppercase()
        ));
    }
    out.push_str("\nasync function replay(session: any) {\n");
    for step in steps {
        out.push_str(&format!("  {}\n", ts_step(step)));
    }
    out.push_str("}\n");
    out
}

fn ts_step(step: &Value) -> String {
    let action = step["action"].as_str().unwrap_or_default();
    let loc = |k: &str| ts_literal(&step[k]);
    let s = |k: &str| ts_literal(&step[k]);
    match action {
        "goto" => format!("await session.goto({});", s("url")),
        "back" => "await session.back();".into(),
        "forward" => "await session.forward();".into(),
        "reload" => "await session.reload();".into(),
        "click" => format!("await session.click({});", loc("locator")),
        "double_click" => format!("await session.doubleClick({});", loc("locator")),
        "hover" => format!("await session.hover({});", loc("locator")),
        "fill" => format!("await session.fill({}, {});", loc("locator"), s("text")),
        "type" => format!("await session.type({}, {});", loc("locator"), s("text")),
        "press" => format!("await session.press({});", s("key")),
        "scroll" => format!(
            "await session.scroll({{ selector: {}, dx: {}, dy: {} }});",
            ts_literal(step.get("selector").unwrap_or(&Value::Null)),
            ts_literal(step.get("dx").unwrap_or(&json!(0))),
            ts_literal(step.get("dy").unwrap_or(&json!(0)))
        ),
        "select_option" => {
            format!(
                "await session.selectOption({}, {});",
                loc("locator"),
                s("value")
            )
        }
        "check" => format!("await session.check({});", loc("locator")),
        "uncheck" => format!("await session.uncheck({});", loc("locator")),
        "drag_and_drop" => {
            format!(
                "await session.dragAndDrop({}, {});",
                loc("source"),
                loc("target")
            )
        }
        "upload_files" => {
            format!(
                "await session.uploadFiles({}, {});",
                loc("locator"),
                s("files")
            )
        }
        "wait_for_selector" => format!(
            "await session.waitForSelector({}, {{ state: {} }});",
            s("selector"),
            ts_literal(step.get("state").unwrap_or(&json!("visible")))
        ),
        "wait_for_text" => format!("await session.waitForText({});", s("text")),
        "wait_for_url" => format!("await session.waitForUrl({});", s("pattern")),
        "wait_for_load_state" => format!(
            "await session.waitForLoadState({});",
            ts_literal(step.get("state").unwrap_or(&json!("load")))
        ),
        "set_dialog_policy" => format!("await session.setDialogPolicy({});", s("policy")),
        other => format!("// not recorded for replay: {other}"),
    }
}

fn codegen_python(steps: &[Value], placeholders: &[Value]) -> String {
    let mut out = String::from(
        "# Generated by jx-browser recording export. Placeholders (typed text,\n\
         # file paths, credential-bearing URLs) come from the environment.\n\
         import os\n\n",
    );
    for name in placeholder_names(placeholders) {
        out.push_str(&format!(
            "{name} = os.environ.get({:?}, \"\")\n",
            name.to_uppercase()
        ));
    }
    out.push_str("\n\ndef replay(session):\n");
    if steps.is_empty() {
        out.push_str("    pass\n");
    }
    for step in steps {
        out.push_str(&format!("    {}\n", py_step(step)));
    }
    out
}

fn py_step(step: &Value) -> String {
    let action = step["action"].as_str().unwrap_or_default();
    let loc = |k: &str| py_literal(&step[k]);
    let s = |k: &str| py_literal(&step[k]);
    match action {
        "goto" => format!("session.goto({})", s("url")),
        "back" => "session.back()".into(),
        "forward" => "session.forward()".into(),
        "reload" => "session.reload()".into(),
        "click" => format!("session.click({})", loc("locator")),
        "double_click" => format!("session.double_click({})", loc("locator")),
        "hover" => format!("session.hover({})", loc("locator")),
        "fill" => format!("session.fill({}, {})", loc("locator"), s("text")),
        "type" => format!("session.type({}, {})", loc("locator"), s("text")),
        "press" => format!("session.press({})", s("key")),
        "scroll" => format!(
            "session.scroll(selector={}, dx={}, dy={})",
            py_literal(step.get("selector").unwrap_or(&Value::Null)),
            py_literal(step.get("dx").unwrap_or(&json!(0))),
            py_literal(step.get("dy").unwrap_or(&json!(0)))
        ),
        "select_option" => {
            format!("session.select_option({}, {})", loc("locator"), s("value"))
        }
        "check" => format!("session.check({})", loc("locator")),
        "uncheck" => format!("session.uncheck({})", loc("locator")),
        "drag_and_drop" => {
            format!(
                "session.drag_and_drop({}, {})",
                loc("source"),
                loc("target")
            )
        }
        "upload_files" => {
            format!("session.upload_files({}, {})", loc("locator"), s("files"))
        }
        "wait_for_selector" => format!(
            "session.wait_for_selector({}, state={})",
            s("selector"),
            py_literal(step.get("state").unwrap_or(&json!("visible")))
        ),
        "wait_for_text" => format!("session.wait_for_text({})", s("text")),
        "wait_for_url" => format!("session.wait_for_url({})", s("pattern")),
        "wait_for_load_state" => format!(
            "session.wait_for_load_state({})",
            py_literal(step.get("state").unwrap_or(&json!("load")))
        ),
        "set_dialog_policy" => format!("session.set_dialog_policy({})", s("policy")),
        other => format!("# not recorded for replay: {other}"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn validate_rejects_evaluate_and_unknown_actions() {
        let err = validate_steps(
            &json!([{ "action": "evaluate", "expression": "1" }]),
            &json!({}),
        )
        .unwrap_err();
        assert_eq!(err.kind, ErrorKind::PermissionDenied);
        assert!(validate_steps(&json!([{ "action": "set_cookie" }]), &json!({})).is_err());
        assert!(validate_steps(&json!([]), &json!({})).is_err());
        let many = Value::Array(vec![json!({ "action": "reload" }); MAX_REPLAY_STEPS + 1]);
        assert!(validate_steps(&many, &json!({})).is_err());
    }

    #[test]
    fn validate_substitutes_placeholders_and_requires_them() {
        let steps = json!([
            { "action": "goto", "url": "http://127.0.0.1/" },
            { "action": "fill", "locator": { "css": "#name" }, "text": "{{fill_1}}" },
            { "action": "upload_files", "locator": { "css": "#f" }, "files": "{{upload_2}}" },
        ]);
        // Missing substitution fails validation, before anything runs.
        assert!(validate_steps(&steps, &json!({ "fill_1": "ada" })).is_err());
        let resolved = validate_steps(
            &steps,
            &json!({ "fill_1": "ada", "upload_2": ["/tmp/a.txt"] }),
        )
        .unwrap();
        assert_eq!(resolved[1]["text"], "ada");
        assert_eq!(resolved[2]["files"][0], "/tmp/a.txt");
        // Embedded placeholders are not expanded.
        let embedded = json!([{ "action": "goto", "url": "http://x/?t={{fill_1}}" }]);
        let resolved = validate_steps(&embedded, &json!({})).unwrap();
        assert_eq!(resolved[0]["url"], "http://x/?t={{fill_1}}");
        // Bad locator fails up front.
        let bad = json!([{ "action": "click", "locator": {} }]);
        assert!(validate_steps(&bad, &json!({})).is_err());
    }

    #[test]
    fn codegen_uses_env_placeholders_not_values() {
        let steps = vec![
            json!({ "action": "goto", "url": "http://127.0.0.1/app" }),
            json!({ "action": "fill", "locator": { "css": "#pw" }, "text": "{{fill_1}}" }),
            json!({ "action": "click", "locator": { "role": "button", "accessible_name": "Save", "exact": true } }),
        ];
        let placeholders = vec![json!({ "name": "fill_1", "kind": "fill" })];
        let ts = codegen_typescript(&steps, &placeholders);
        assert!(ts.contains("process.env.FILL_1"), "{ts}");
        assert!(
            ts.contains("session.fill({\"css\":\"#pw\"}, fill_1)"),
            "{ts}"
        );
        let py = codegen_python(&steps, &placeholders);
        assert!(py.contains("os.environ.get(\"FILL_1\""), "{py}");
        assert!(
            py.contains("session.fill({\"css\": \"#pw\"}, fill_1)"),
            "{py}"
        );
        assert!(py.contains("\"exact\": True"), "{py}");
    }
}
