//! Session recording export, replay, and timed frame bundles.
//!
//! While an agent drives a page, replayable actions are also captured
//! as structured steps (see `Page::record_step`, called from the
//! action methods in `page.rs`). The export is a JSON step list plus
//! generated TypeScript/Python SDK code and Playwright tests
//! (TypeScript `@playwright/test`, Python sync API, and
//! pytest-playwright). Anything sensitive is a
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
    /// caller must supply at replay time, generated SDK code for both
    /// SDKs, and generated Playwright tests (placeholders read from
    /// environment variables in all generated code).
    pub fn recording_export(&self) -> Value {
        json!({
            "version": 1,
            "steps": self.steps,
            "placeholders": self.placeholders,
            "typescript": codegen_typescript(&self.steps, &self.placeholders),
            "python": codegen_python(&self.steps, &self.placeholders),
            "playwright_typescript": codegen_playwright_typescript(&self.steps, &self.placeholders),
            "playwright_python": codegen_playwright_python(&self.steps, &self.placeholders),
            "pytest": codegen_pytest(&self.steps, &self.placeholders),
            "notes": "Typed text, select values, upload paths, dialog prompt text, \
                      wait patterns and credential-bearing URLs are placeholders, \
                      never values. Supply them as replay substitutions (or the \
                      environment variables in the generated code). Frame-scoped, \
                      emulation, cookie, routing and evaluate actions are not recorded. \
                      Playwright codegen maps the first mappable locator strategy in \
                      jx fallback order (fallback chains are not preserved), turns wait \
                      steps into expect assertions, and emits a loud throw/raise for \
                      snapshot-reference locators, which have no Playwright equivalent; \
                      see the header comments in the generated tests for the full gap list.",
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

// ----- Playwright test codegen -----
//
// The same recorded steps rendered as Playwright tests: TypeScript
// for `@playwright/test`, a Python sync-API script, and a
// pytest-playwright test. Wait steps become `expect` assertions.
// Placeholders stay placeholders: every generated file reads them
// from environment variables, never values.
//
// Mapping gaps (also stated in each generated file's header):
// - A jx locator may carry several strategies tried in fallback
//   order; Playwright has no fallback chain, so only the first
//   mappable strategy (jx order: css, test_id, label, placeholder,
//   role, accessible_name, xpath, text) is emitted, with a comment
//   naming the dropped fields.
// - Snapshot `reference` locators have no Playwright equivalent; the
//   generated test throws/raises at that step instead of silently
//   acting on the wrong element. Coordinate locators map to mouse
//   actions for click/double-click/hover only.
// - `accessible_name` without a role maps to getByLabel, which
//   covers aria-label/labelledby/label but not names computed from
//   element text, alt, or value.
// - A placeholder wait-for-URL pattern is matched as a substring;
//   a `*`-glob in the original pattern is not preserved (the value
//   is redacted, so codegen cannot see it). Literal patterns keep
//   substring/glob semantics via a generated regex.
// - Dialog handlers accumulate in Playwright: a later
//   set_dialog_policy step does not remove an earlier handler.
// - Upload placeholders are a single env-var path in generated code
//   (replay substitutions take an array).

#[derive(Clone, Copy, PartialEq)]
enum PwLang {
    TypeScript,
    Python,
}

impl PwLang {
    fn comment(self, text: &str) -> String {
        match self {
            PwLang::TypeScript => format!("// {text}"),
            PwLang::Python => format!("# {text}"),
        }
    }
    /// String literal; JSON escaping is valid in both languages for
    /// the shapes recorded steps carry.
    fn string(self, s: &str) -> String {
        serde_json::to_string(s).unwrap_or_else(|_| "\"\"".to_string())
    }
    /// A step field as an expression: placeholder variable or literal.
    fn value(self, v: &Value) -> String {
        if let Some(name) = placeholder_token(v) {
            return name.to_string();
        }
        match v {
            Value::String(s) => self.string(s),
            Value::Bool(b) => match (self, b) {
                (PwLang::TypeScript, true) => "true".into(),
                (PwLang::TypeScript, false) => "false".into(),
                (PwLang::Python, true) => "True".into(),
                (PwLang::Python, false) => "False".into(),
            },
            Value::Null => match self {
                PwLang::TypeScript => "null".into(),
                PwLang::Python => "None".into(),
            },
            _ => serde_json::to_string(v).unwrap_or_else(|_| "null".to_string()),
        }
    }
    fn fail(self, message: &str) -> String {
        match self {
            PwLang::TypeScript => format!("throw new Error({});", self.string(message)),
            PwLang::Python => format!("raise RuntimeError({})", self.string(message)),
        }
    }
}

/// Whole-string `{{name}}` placeholder token, if the value is one.
fn placeholder_token(v: &Value) -> Option<&str> {
    v.as_str()?
        .strip_prefix("{{")?
        .strip_suffix("}}")
        .filter(|n| !n.is_empty() && n.chars().all(|c| c.is_ascii_alphanumeric() || c == '_'))
}

const PW_GAPS: &[&str] = &[
    "Generated by jx-browser recording export. Placeholders (typed text,",
    "file paths, credential-bearing URLs) come from the environment.",
    "Mapping gaps vs the recording: only the first mappable locator",
    "strategy is emitted (jx fallback chains are not preserved);",
    "snapshot-reference locators throw/raise (no Playwright equivalent);",
    "accessible_name without role maps to getByLabel (aria-label/label",
    "only, not text/alt/value names); placeholder URL patterns match as",
    "substrings (glob not preserved); dialog handlers accumulate;",
    "upload placeholders are a single env-var path.",
];

fn pw_header(lang: PwLang, extra: &[&str]) -> String {
    let mut out = String::new();
    for line in PW_GAPS.iter().chain(extra.iter()) {
        out.push_str(&lang.comment(line));
        out.push('\n');
    }
    out
}

fn pw_env(lang: PwLang, placeholders: &[Value]) -> String {
    let mut out = String::new();
    for name in placeholder_names(placeholders) {
        match lang {
            PwLang::TypeScript => out.push_str(&format!(
                "const {name} = process.env.{} ?? \"\";\n",
                name.to_uppercase()
            )),
            PwLang::Python => out.push_str(&format!(
                "{name} = os.environ.get({:?}, \"\")\n",
                name.to_uppercase()
            )),
        }
    }
    out
}

/// Playwright locator expression for a recorded locator, plus notes
/// about dropped/approximated strategies. `None` expression means
/// unmappable (snapshot reference, or coordinates for a non-mouse
/// action — coordinates are handled by the caller).
fn pw_locator(lang: PwLang, loc: &Value) -> (Option<String>, Vec<String>) {
    let field = |k: &str| loc.get(k).and_then(Value::as_str);
    let exact = loc.get("exact").and_then(Value::as_bool).unwrap_or(false);
    let nth = loc.get("nth").and_then(Value::as_u64);
    // jx fallback order (reference first, but unmappable here).
    let order = [
        "css",
        "test_id",
        "label",
        "placeholder",
        "role",
        "accessible_name",
        "xpath",
        "text",
    ];
    let present: Vec<&str> = order
        .iter()
        .copied()
        .filter(|k| field(k).is_some())
        .collect();
    let mut notes = Vec::new();
    if field("reference").is_some() {
        notes.push(
            "snapshot reference locator has no Playwright equivalent; \
             using the next recorded strategy if any"
                .to_string(),
        );
    }
    let Some(&strategy) = present.first() else {
        return (None, notes);
    };
    if present.len() > 1 {
        notes.push(format!(
            "locator fallback chain not preserved: using {strategy}, dropping {}",
            present[1..].join(", ")
        ));
    }
    let value = field(strategy).unwrap_or_default();
    let s = lang.string(value);
    // exact option in each language's spelling.
    let exact_opt = |lang: PwLang| -> Option<String> {
        if !exact {
            return None;
        }
        Some(match lang {
            PwLang::TypeScript => "{ exact: true }".to_string(),
            PwLang::Python => "exact=True".to_string(),
        })
    };
    let with_opts = |base: String, opts: Vec<String>| -> String {
        if opts.is_empty() {
            format!("{base})")
        } else {
            format!("{base}, {})", opts.join(", "))
        }
    };
    let expr = match (lang, strategy) {
        (_, "css") => format!("page.locator({s})"),
        (_, "xpath") => format!("page.locator({})", lang.string(&format!("xpath={value}"))),
        (PwLang::TypeScript, "test_id") => format!("page.getByTestId({s})"),
        (PwLang::Python, "test_id") => format!("page.get_by_test_id({s})"),
        (PwLang::TypeScript, "label") => with_opts(
            format!("page.getByLabel({s}"),
            exact_opt(lang).into_iter().collect(),
        ),
        (PwLang::Python, "label") => with_opts(
            format!("page.get_by_label({s}"),
            exact_opt(lang).into_iter().collect(),
        ),
        (PwLang::TypeScript, "placeholder") => with_opts(
            format!("page.getByPlaceholder({s}"),
            exact_opt(lang).into_iter().collect(),
        ),
        (PwLang::Python, "placeholder") => with_opts(
            format!("page.get_by_placeholder({s}"),
            exact_opt(lang).into_iter().collect(),
        ),
        (PwLang::TypeScript, "text") => with_opts(
            format!("page.getByText({s}"),
            exact_opt(lang).into_iter().collect(),
        ),
        (PwLang::Python, "text") => with_opts(
            format!("page.get_by_text({s}"),
            exact_opt(lang).into_iter().collect(),
        ),
        (PwLang::TypeScript, "accessible_name") => {
            notes.push(
                "accessible_name mapped to getByLabel: covers aria-label/label, \
                 not names from text/alt/value"
                    .to_string(),
            );
            with_opts(
                format!("page.getByLabel({s}"),
                exact_opt(lang).into_iter().collect(),
            )
        }
        (PwLang::Python, "accessible_name") => {
            notes.push(
                "accessible_name mapped to get_by_label: covers aria-label/label, \
                 not names from text/alt/value"
                    .to_string(),
            );
            with_opts(
                format!("page.get_by_label({s}"),
                exact_opt(lang).into_iter().collect(),
            )
        }
        (_, "role") => {
            // Role name comes from accessible_name, else text (jx rule).
            let name = field("accessible_name").or_else(|| field("text"));
            let mut opts = Vec::new();
            if let Some(name) = name {
                opts.push(match lang {
                    PwLang::TypeScript => format!("name: {}", lang.string(name)),
                    PwLang::Python => format!("name={}", lang.string(name)),
                });
            }
            if exact {
                opts.push(match lang {
                    PwLang::TypeScript => "exact: true".to_string(),
                    PwLang::Python => "exact=True".to_string(),
                });
            }
            let base = match lang {
                PwLang::TypeScript => format!("page.getByRole({s}"),
                PwLang::Python => format!("page.get_by_role({s}"),
            };
            if opts.is_empty() {
                format!("{base})")
            } else {
                match lang {
                    PwLang::TypeScript => format!("{base}, {{ {} }})", opts.join(", ")),
                    PwLang::Python => format!("{base}, {})", opts.join(", ")),
                }
            }
        }
        _ => unreachable!("strategy from fixed order list"),
    };
    let expr = match nth {
        Some(n) => format!("{expr}.nth({n})"),
        None => expr,
    };
    (Some(expr), notes)
}

/// Coordinates from a locator, if it carries only coordinates (or
/// coordinates plus an unmappable reference).
fn pw_coordinates(loc: &Value) -> Option<(f64, f64)> {
    let arr = loc.get("coordinates")?.as_array()?;
    Some((arr.first()?.as_f64()?, arr.get(1)?.as_f64()?))
}

fn regex_escape(s: &str) -> String {
    let mut out = String::new();
    for c in s.chars() {
        if "\\^$.|?*+()[]{}".contains(c) {
            out.push('\\');
        }
        out.push(c);
    }
    out
}

/// jx wait-for-URL pattern (substring, or `*`-glob over the whole
/// URL) as a regex source with the same semantics.
fn url_pattern_regex(pattern: &str) -> String {
    if pattern.contains('*') {
        let body: Vec<String> = pattern.split('*').map(regex_escape).collect();
        format!("^{}$", body.join(".*"))
    } else {
        regex_escape(pattern)
    }
}

/// One recorded step as Playwright lines (unindented; caller adds
/// indentation). Wait steps become expect assertions.
fn pw_step(lang: PwLang, step: &Value) -> Vec<String> {
    let ts = lang == PwLang::TypeScript;
    let action = step["action"].as_str().unwrap_or_default();
    let semi = if ts { ";" } else { "" };
    let await_ = if ts { "await " } else { "" };
    let v = |k: &str| lang.value(&step[k]);
    // Locator expression or a loud failure line.
    let loc_lines = |key: &str| -> Result<(String, Vec<String>), Vec<String>> {
        let (expr, notes) = pw_locator(lang, &step[key]);
        let mut lines: Vec<String> = notes.iter().map(|n| lang.comment(n)).collect();
        match expr {
            Some(e) => Ok((e, lines)),
            None => {
                lines.push(lang.fail(
                    "jx-browser codegen: recorded locator (snapshot reference or \
                     coordinates) has no Playwright equivalent; replace it with a \
                     role/label/test-id locator",
                ));
                Err(lines)
            }
        }
    };
    // Mouse actions can use bare coordinates.
    let mouse = |verb_ts: &str, verb_py: &str| -> Option<Vec<String>> {
        let (x, y) = pw_coordinates(&step["locator"])?;
        if pw_locator(lang, &step["locator"]).0.is_some() {
            return None;
        }
        let verb = if ts { verb_ts } else { verb_py };
        Some(vec![format!("{await_}page.mouse.{verb}({x}, {y}){semi}")])
    };
    let simple = |key: &str, method_ts: &str, method_py: &str, args: &str| -> Vec<String> {
        match loc_lines(key) {
            Ok((expr, mut lines)) => {
                let method = if ts { method_ts } else { method_py };
                lines.push(format!("{await_}{expr}.{method}({args}){semi}"));
                lines
            }
            Err(lines) => lines,
        }
    };
    match action {
        "goto" => vec![format!("{await_}page.goto({}){semi}", v("url"))],
        "back" => vec![format!(
            "{await_}page.{}(){semi}",
            if ts { "goBack" } else { "go_back" }
        )],
        "forward" => vec![format!(
            "{await_}page.{}(){semi}",
            if ts { "goForward" } else { "go_forward" }
        )],
        "reload" => vec![format!("{await_}page.reload(){semi}")],
        "click" => {
            mouse("click", "click").unwrap_or_else(|| simple("locator", "click", "click", ""))
        }
        "double_click" => mouse("dblclick", "dblclick")
            .unwrap_or_else(|| simple("locator", "dblclick", "dblclick", "")),
        "hover" => mouse("move", "move").unwrap_or_else(|| simple("locator", "hover", "hover", "")),
        "fill" => simple("locator", "fill", "fill", &v("text")),
        "type" => simple(
            "locator",
            "pressSequentially",
            "press_sequentially",
            &v("text"),
        ),
        "press" => vec![format!("{await_}page.keyboard.press({}){semi}", v("key"))],
        "scroll" => match step.get("selector").and_then(Value::as_str) {
            Some(sel) => vec![format!(
                "{await_}page.locator({}).{}(){semi}",
                lang.string(sel),
                if ts {
                    "scrollIntoViewIfNeeded"
                } else {
                    "scroll_into_view_if_needed"
                }
            )],
            None => vec![format!(
                "{await_}page.mouse.wheel({}, {}){semi}",
                lang.value(step.get("dx").unwrap_or(&json!(0))),
                lang.value(step.get("dy").unwrap_or(&json!(0)))
            )],
        },
        "select_option" => simple("locator", "selectOption", "select_option", &v("value")),
        "check" => simple("locator", "check", "check", ""),
        "uncheck" => simple("locator", "uncheck", "uncheck", ""),
        "drag_and_drop" => match (loc_lines("source"), loc_lines("target")) {
            (Ok((src, mut lines)), Ok((dst, dst_notes))) => {
                lines.extend(dst_notes);
                lines.push(format!(
                    "{await_}{src}.{}({dst}){semi}",
                    if ts { "dragTo" } else { "drag_to" }
                ));
                lines
            }
            (Err(lines), _) | (_, Err(lines)) => lines,
        },
        "upload_files" => simple("locator", "setInputFiles", "set_input_files", &v("files")),
        "wait_for_selector" => {
            let sel = lang.string(step["selector"].as_str().unwrap_or_default());
            let state = step
                .get("state")
                .and_then(Value::as_str)
                .unwrap_or("visible");
            let (neg, method_ts, method_py) = match state {
                "hidden" => (false, "toBeHidden", "to_be_hidden"),
                "attached" => (false, "toBeAttached", "to_be_attached"),
                "detached" => (true, "toBeAttached", "to_be_attached"),
                _ => (false, "toBeVisible", "to_be_visible"),
            };
            let method = if ts { method_ts } else { method_py };
            let not = if neg {
                if ts {
                    ".not"
                } else {
                    ".not_"
                }
            } else {
                ""
            };
            vec![format!(
                "{await_}expect(page.locator({sel})){not}.{method}(){semi}"
            )]
        }
        "wait_for_text" => {
            let scope = match step.get("selector").and_then(Value::as_str) {
                Some(sel) => format!("page.locator({})", lang.string(sel)),
                None => format!("page.locator({})", lang.string("body")),
            };
            let case_sensitive = step
                .get("case_sensitive")
                .and_then(Value::as_bool)
                .unwrap_or(false);
            let opts = if case_sensitive {
                String::new()
            } else if ts {
                ", { ignoreCase: true }".to_string()
            } else {
                ", ignore_case=True".to_string()
            };
            vec![format!(
                "{await_}expect({scope}).{}({}{opts}){semi}",
                if ts {
                    "toContainText"
                } else {
                    "to_contain_text"
                },
                v("text")
            )]
        }
        "wait_for_url" => {
            if let Some(name) = placeholder_token(&step["pattern"]) {
                let mut lines = vec![lang
                    .comment("placeholder URL pattern matched as substring; glob not preserved")];
                lines.push(match lang {
                    PwLang::TypeScript => {
                        format!("await expect(page).toHaveURL(new RegExp(escapeRegExp({name})));")
                    }
                    PwLang::Python => {
                        format!("expect(page).to_have_url(re.compile(re.escape({name})))")
                    }
                });
                lines
            } else {
                let pattern = step["pattern"].as_str().unwrap_or_default();
                let regex = url_pattern_regex(pattern);
                vec![match lang {
                    PwLang::TypeScript => format!(
                        "await expect(page).toHaveURL(new RegExp({}));",
                        lang.string(&regex)
                    ),
                    PwLang::Python => format!(
                        "expect(page).to_have_url(re.compile({}))",
                        lang.string(&regex)
                    ),
                }]
            }
        }
        "wait_for_load_state" => vec![format!(
            "{await_}page.{}({}){semi}",
            if ts {
                "waitForLoadState"
            } else {
                "wait_for_load_state"
            },
            lang.value(step.get("state").unwrap_or(&json!("load")))
        )],
        "set_dialog_policy" => {
            let accept = step["policy"].as_str() == Some("accept");
            let prompt = step.get("prompt_text").cloned().unwrap_or(Value::Null);
            let mut lines = vec![lang.comment(
                "dialog handlers accumulate in Playwright; this does not remove earlier ones",
            )];
            match (lang, accept) {
                (PwLang::TypeScript, true) => {
                    let arg = if prompt.is_null() {
                        String::new()
                    } else {
                        lang.value(&prompt)
                    };
                    lines.push(format!(
                        "page.on('dialog', async (dialog) => {{ await dialog.accept({arg}); }});"
                    ));
                }
                (PwLang::TypeScript, false) => lines.push(
                    "page.on('dialog', async (dialog) => { await dialog.dismiss(); });".to_string(),
                ),
                (PwLang::Python, true) => {
                    let arg = if prompt.is_null() {
                        String::new()
                    } else {
                        lang.value(&prompt)
                    };
                    lines.push(format!(
                        "page.on(\"dialog\", lambda dialog: dialog.accept({arg}))"
                    ));
                }
                (PwLang::Python, false) => {
                    lines.push("page.on(\"dialog\", lambda dialog: dialog.dismiss())".to_string())
                }
            }
            lines
        }
        other => vec![lang.comment(&format!("not recorded for replay: {other}"))],
    }
}

fn pw_steps(lang: PwLang, steps: &[Value], indent: &str) -> String {
    let mut out = String::new();
    if steps.is_empty() {
        out.push_str(&format!("{indent}{}\n", lang.comment("no recorded steps")));
        if lang == PwLang::Python {
            out.push_str(&format!("{indent}pass\n"));
        }
    }
    for step in steps {
        for line in pw_step(lang, step) {
            out.push_str(indent);
            out.push_str(&line);
            out.push('\n');
        }
    }
    out
}

fn codegen_playwright_typescript(steps: &[Value], placeholders: &[Value]) -> String {
    let lang = PwLang::TypeScript;
    let mut out = pw_header(lang, &["Requires: npm i -D @playwright/test"]);
    out.push_str("import { test, expect } from '@playwright/test';\n\n");
    out.push_str(&pw_env(lang, placeholders));
    // escapeRegExp helper only when a placeholder URL pattern needs it.
    let needs_escape = steps.iter().any(|s| {
        s["action"].as_str() == Some("wait_for_url") && placeholder_token(&s["pattern"]).is_some()
    });
    if needs_escape {
        out.push_str(
            "\nfunction escapeRegExp(s) {\n  \
             return s.replace(/[.*+?^${}()|[\\]\\\\]/g, '\\\\$&');\n}\n",
        );
    }
    out.push_str("\ntest('recorded flow', async ({ page }) => {\n");
    out.push_str(&pw_steps(lang, steps, "  "));
    out.push_str("});\n");
    out
}

fn codegen_playwright_python(steps: &[Value], placeholders: &[Value]) -> String {
    let lang = PwLang::Python;
    let mut out = pw_header(lang, &["Requires: pip install playwright"]);
    out.push_str(
        "import os\nimport re\n\nfrom playwright.sync_api import expect, sync_playwright\n\n",
    );
    out.push_str(&pw_env(lang, placeholders));
    out.push_str(
        "\n\ndef main() -> None:\n    \
         with sync_playwright() as playwright:\n        \
         browser = playwright.chromium.launch()\n        \
         page = browser.new_page()\n",
    );
    out.push_str(&pw_steps(lang, steps, "        "));
    out.push_str("        browser.close()\n\n\nif __name__ == \"__main__\":\n    main()\n");
    out
}

fn codegen_pytest(steps: &[Value], placeholders: &[Value]) -> String {
    let lang = PwLang::Python;
    let mut out = pw_header(
        lang,
        &["Requires: pip install pytest-playwright (provides the page fixture)"],
    );
    out.push_str("import os\nimport re\n\nfrom playwright.sync_api import Page, expect\n\n");
    out.push_str(&pw_env(lang, placeholders));
    out.push_str("\n\ndef test_recorded_flow(page: Page) -> None:\n");
    out.push_str(&pw_steps(lang, steps, "    "));
    out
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
    #[test]
    fn playwright_codegen_maps_locators_waits_and_placeholders() {
        // One step per action/locator strategy, with quoting hazards
        // (quotes, backslash, unicode) in literal names.
        let steps = vec![
            json!({ "action": "goto", "url": "{{url_1}}" }),
            json!({ "action": "fill", "locator": { "label": "User \"name\" \\ é" }, "text": "{{fill_2}}" }),
            json!({ "action": "type", "locator": { "placeholder": "Search…" }, "text": "{{type_3}}" }),
            json!({ "action": "click", "locator": { "role": "button", "accessible_name": "Save", "exact": true } }),
            json!({ "action": "click", "locator": { "test_id": "submit", "nth": 1 } }),
            json!({ "action": "hover", "locator": { "text": "Menu" } }),
            json!({ "action": "double_click", "locator": { "css": "#row", "text": "dropped" } }),
            json!({ "action": "click", "locator": { "xpath": "//button[1]" } }),
            json!({ "action": "click", "locator": { "accessible_name": "Close" } }),
            json!({ "action": "click", "locator": { "coordinates": [10.5, 20.0] } }),
            json!({ "action": "click", "locator": { "reference": "e12" } }),
            json!({ "action": "press", "key": "Enter" }),
            json!({ "action": "press", "key": "{{key_4}}" }),
            json!({ "action": "scroll", "selector": "#panel", "dx": 0, "dy": 0 }),
            json!({ "action": "scroll", "selector": null, "dx": 0, "dy": 600 }),
            json!({ "action": "select_option", "locator": { "css": "#plan" }, "value": "{{select_value_5}}" }),
            json!({ "action": "check", "locator": { "label": "Agree" } }),
            json!({ "action": "uncheck", "locator": { "label": "News" } }),
            json!({ "action": "drag_and_drop", "source": { "css": "#a" }, "target": { "css": "#b" } }),
            json!({ "action": "upload_files", "locator": { "css": "#file" }, "files": "{{upload_files_6}}" }),
            json!({ "action": "set_dialog_policy", "policy": "accept", "prompt_text": "{{prompt_text_7}}" }),
            json!({ "action": "wait_for_selector", "selector": "#done", "state": "visible" }),
            json!({ "action": "wait_for_selector", "selector": "#gone", "state": "detached" }),
            json!({ "action": "wait_for_text", "text": "{{wait_text_8}}", "selector": "#out", "case_sensitive": false }),
            json!({ "action": "wait_for_url", "pattern": "{{wait_url_9}}" }),
            json!({ "action": "wait_for_url", "pattern": "*/dashboard?tab=*" }),
            json!({ "action": "wait_for_load_state", "state": "networkidle" }),
            json!({ "action": "back" }),
            json!({ "action": "forward" }),
            json!({ "action": "reload" }),
        ];
        let placeholders: Vec<Value> = [
            ("url_1", "url"),
            ("fill_2", "fill"),
            ("type_3", "type"),
            ("key_4", "key"),
            ("select_value_5", "select_value"),
            ("upload_files_6", "upload_files"),
            ("prompt_text_7", "prompt_text"),
            ("wait_text_8", "wait_text"),
            ("wait_url_9", "wait_url"),
        ]
        .iter()
        .map(|(name, kind)| json!({ "name": name, "kind": kind }))
        .collect();

        let ts = codegen_playwright_typescript(&steps, &placeholders);
        for needle in [
            "import { test, expect } from '@playwright/test';",
            "const fill_2 = process.env.FILL_2 ?? \"\";",
            "await page.goto(url_1);",
            "await page.getByLabel(\"User \\\"name\\\" \\\\ é\").fill(fill_2);",
            "await page.getByPlaceholder(\"Search…\").pressSequentially(type_3);",
            "await page.getByRole(\"button\", { name: \"Save\", exact: true }).click();",
            "await page.getByTestId(\"submit\").nth(1).click();",
            "await page.getByText(\"Menu\").hover();",
            "locator fallback chain not preserved: using css, dropping text",
            "await page.locator(\"#row\").dblclick();",
            "await page.locator(\"xpath=//button[1]\").click();",
            "accessible_name mapped to getByLabel",
            "await page.mouse.click(10.5, 20);",
            "throw new Error(\"jx-browser codegen:",
            "await page.keyboard.press(\"Enter\");",
            "await page.keyboard.press(key_4);",
            "await page.locator(\"#panel\").scrollIntoViewIfNeeded();",
            "await page.mouse.wheel(0, 600);",
            "await page.locator(\"#plan\").selectOption(select_value_5);",
            "await page.locator(\"#a\").dragTo(page.locator(\"#b\"));",
            "await page.locator(\"#file\").setInputFiles(upload_files_6);",
            "page.on('dialog', async (dialog) => { await dialog.accept(prompt_text_7); });",
            "await expect(page.locator(\"#done\")).toBeVisible();",
            "await expect(page.locator(\"#gone\")).not.toBeAttached();",
            "await expect(page.locator(\"#out\")).toContainText(wait_text_8, { ignoreCase: true });",
            "await expect(page).toHaveURL(new RegExp(escapeRegExp(wait_url_9)));",
            "await expect(page).toHaveURL(new RegExp(\"^.*/dashboard\\\\?tab=.*$\"));",
            "await page.waitForLoadState(\"networkidle\");",
            "await page.goBack();",
        ] {
            assert!(ts.contains(needle), "TS missing {needle:?}\n{ts}");
        }

        let py = codegen_playwright_python(&steps, &placeholders);
        for needle in [
            "from playwright.sync_api import expect, sync_playwright",
            "fill_2 = os.environ.get(\"FILL_2\", \"\")",
            "page.goto(url_1)",
            "page.get_by_label(\"User \\\"name\\\" \\\\ é\").fill(fill_2)",
            "page.get_by_role(\"button\", name=\"Save\", exact=True).click()",
            "page.get_by_test_id(\"submit\").nth(1).click()",
            "page.mouse.click(10.5, 20)",
            "raise RuntimeError(\"jx-browser codegen:",
            "page.locator(\"#panel\").scroll_into_view_if_needed()",
            "page.locator(\"#file\").set_input_files(upload_files_6)",
            "page.on(\"dialog\", lambda dialog: dialog.accept(prompt_text_7))",
            "expect(page.locator(\"#done\")).to_be_visible()",
            "expect(page.locator(\"#gone\")).not_.to_be_attached()",
            "expect(page.locator(\"#out\")).to_contain_text(wait_text_8, ignore_case=True)",
            "expect(page).to_have_url(re.compile(re.escape(wait_url_9)))",
            "page.wait_for_load_state(\"networkidle\")",
            "browser.close()",
        ] {
            assert!(py.contains(needle), "PY missing {needle:?}\n{py}");
        }

        let pytest = codegen_pytest(&steps, &placeholders);
        assert!(
            pytest.contains("def test_recorded_flow(page: Page) -> None:"),
            "{pytest}"
        );
        assert!(pytest.contains("pytest-playwright"), "{pytest}");
        assert!(
            pytest.contains("expect(page.locator(\"#done\")).to_be_visible()"),
            "{pytest}"
        );

        // Empty recording still generates valid skeletons.
        assert!(codegen_playwright_typescript(&[], &[]).contains("no recorded steps"));
        assert!(codegen_pytest(&[], &[]).contains("    pass"));

        // Syntax-validate with whatever parsers the host has: the
        // generated TS is annotation-free, so node's parser checks
        // it as an ES module when tsc is unavailable (Rust CI has no
        // node_modules); Python via py_compile.
        let dir = std::env::temp_dir().join(format!("jx-codegen-test-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let ts_path = dir.join("recorded.mjs");
        let py_path = dir.join("recorded.py");
        let pytest_path = dir.join("test_recorded.py");
        std::fs::write(&ts_path, &ts).unwrap();
        std::fs::write(&py_path, &py).unwrap();
        std::fs::write(&pytest_path, &pytest).unwrap();
        if let Ok(out) = std::process::Command::new("node")
            .arg("--check")
            .arg(&ts_path)
            .output()
        {
            assert!(
                out.status.success(),
                "node --check failed: {}",
                String::from_utf8_lossy(&out.stderr)
            );
        }
        for path in [&py_path, &pytest_path] {
            if let Ok(out) = std::process::Command::new("python3")
                .args(["-m", "py_compile"])
                .arg(path)
                .output()
            {
                assert!(
                    out.status.success(),
                    "py_compile {path:?} failed: {}",
                    String::from_utf8_lossy(&out.stderr)
                );
            }
        }
        let _ = std::fs::remove_dir_all(&dir);
    }
}
