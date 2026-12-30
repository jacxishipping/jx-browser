//! Human-in-the-loop takeover: an agent pauses and asks a human to
//! solve what it must not (captcha, login, 2FA), the human drives the
//! page from the authenticated viewer, then marks done and the agent
//! resumes. This is the opposite of stealth: no automation evasion,
//! the human solves their own challenge in their own session.
//!
//! State lives behind its own lock + condvar, separate from the
//! session lock: `wait_for_human` blocks without holding the session,
//! so human input/completion calls can still reach the page.
//!
//! Audit records carry who/when/reason/outcome and an input-event
//! *count* — never keystroke or typed content.

use jx_core::{ErrorKind, JxError, JxResult, TakeoverInfo};
use serde_json::{json, Value};
use std::sync::{Condvar, Mutex};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

/// Longest a single takeover request may stay open.
pub const MAX_TAKEOVER_TIMEOUT: Duration = Duration::from_secs(30 * 60);
/// Default request lifetime when the caller does not pick one.
pub const DEFAULT_TAKEOVER_TIMEOUT: Duration = Duration::from_secs(5 * 60);
const MAX_MESSAGE_CHARS: usize = 500;
const MAX_AUDIT: usize = 100;
/// Input events per takeover (a human typing a password is dozens;
/// this bounds a runaway client, not a person).
const MAX_INPUT_EVENTS: u64 = 20_000;

#[derive(Debug, Clone, PartialEq)]
struct Record {
    seq: u64,
    reason: String,
    message: String,
    requested_by: String,
    requested_at_ms: u64,
    deadline: Instant,
    expires_at_ms: u64,
    /// awaiting_human | done | cancelled | timeout
    status: String,
    completed_by: Option<String>,
    completed_at_ms: Option<u64>,
    input_events: u64,
}

impl Record {
    fn info(&self) -> TakeoverInfo {
        TakeoverInfo {
            status: self.status.clone(),
            seq: self.seq,
            reason: Some(self.reason.clone()),
            message: Some(self.message.clone()),
            requested_by: Some(self.requested_by.clone()),
            requested_at_ms: Some(self.requested_at_ms),
            expires_at_ms: Some(self.expires_at_ms),
            completed_by: self.completed_by.clone(),
            completed_at_ms: self.completed_at_ms,
            input_events: self.input_events,
        }
    }
}

#[derive(Default)]
struct Inner {
    current: Option<Record>,
    audit: Vec<Value>,
    next_seq: u64,
}

/// Shared takeover state for one session.
#[derive(Default)]

pub struct Takeover {
    inner: Mutex<Inner>,
    changed: Condvar,
}

impl std::fmt::Debug for Takeover {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Takeover")
            .field("status", &self.info().0.status)
            .finish()
    }
}

fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

pub fn validate_reason(reason: &str) -> JxResult<&str> {
    match reason {
        "captcha" | "login" | "2fa" | "other" => Ok(reason),
        other => Err(JxError::invalid_argument(format!(
            "unknown takeover reason {other:?}: use captcha, login, 2fa or other"
        ))),
    }
}

pub fn validate_timeout(timeout_ms: Option<u64>) -> JxResult<Duration> {
    match timeout_ms {
        None => Ok(DEFAULT_TAKEOVER_TIMEOUT),
        Some(0) => Err(JxError::invalid_argument("timeout_ms must be at least 1")),
        Some(ms) => {
            let d = Duration::from_millis(ms);
            if d > MAX_TAKEOVER_TIMEOUT {
                Err(JxError::invalid_argument(format!(
                    "timeout_ms must be at most {}",
                    MAX_TAKEOVER_TIMEOUT.as_millis()
                )))
            } else {
                Ok(d)
            }
        }
    }
}

impl Takeover {
    fn lock(&self) -> std::sync::MutexGuard<'_, Inner> {
        self.inner.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Lazily expire an overdue request. Returns true when this call
    /// performed the transition (so the caller can record a tab event
    /// exactly once).
    fn expire(inner: &mut Inner) -> bool {
        let overdue = inner
            .current
            .as_ref()
            .is_some_and(|r| r.status == "awaiting_human" && Instant::now() >= r.deadline);
        if !overdue {
            return false;
        }
        let rec = inner.current.as_mut().expect("checked above");
        rec.status = "timeout".into();
        rec.completed_at_ms = Some(now_ms());
        Self::audit(inner);
        true
    }

    fn audit(inner: &mut Inner) {
        if let Some(rec) = &inner.current {
            let entry = json!({
                "seq": rec.seq,
                "reason": rec.reason,
                "requested_by": rec.requested_by,
                "requested_at_ms": rec.requested_at_ms,
                "status": rec.status,
                "completed_by": rec.completed_by,
                "completed_at_ms": rec.completed_at_ms,
                "input_events": rec.input_events,
            });
            if inner.audit.len() >= MAX_AUDIT {
                inner.audit.remove(0);
            }
            inner.audit.push(entry);
        }
    }

    /// Open a takeover request. Fails while one is already awaiting a
    /// human: one challenge at a time per session.
    pub fn request(
        &self,
        reason: &str,
        message: &str,
        timeout: Duration,
        requested_by: &str,
    ) -> JxResult<TakeoverInfo> {
        validate_reason(reason)?;
        if message.chars().count() > MAX_MESSAGE_CHARS {
            return Err(JxError::invalid_argument(format!(
                "message must be at most {MAX_MESSAGE_CHARS} chars"
            )));
        }
        let mut inner = self.lock();
        Self::expire(&mut inner);
        if inner
            .current
            .as_ref()
            .is_some_and(|r| r.status == "awaiting_human")
        {
            return Err(JxError::new(
                ErrorKind::Conflict,
                "a takeover request is already awaiting a human for this session",
            ));
        }
        inner.next_seq += 1;
        let requested_at_ms = now_ms();
        let rec = Record {
            seq: inner.next_seq,
            reason: reason.to_string(),
            message: message.to_string(),
            requested_by: requested_by.to_string(),
            requested_at_ms,
            deadline: Instant::now() + timeout,
            expires_at_ms: requested_at_ms + timeout.as_millis() as u64,
            status: "awaiting_human".into(),
            completed_by: None,
            completed_at_ms: None,
            input_events: 0,
        };
        let info = rec.info();
        inner.current = Some(rec);
        self.changed.notify_all();
        Ok(info)
    }

    /// Current state (idle when no request was ever made), plus
    /// whether this read expired an overdue request.
    pub fn info(&self) -> (TakeoverInfo, bool) {
        let mut inner = self.lock();
        let expired = Self::expire(&mut inner);
        if expired {
            self.changed.notify_all();
        }
        let info = inner.current.as_ref().map(Record::info).unwrap_or_default();
        (info, expired)
    }

    pub fn is_awaiting(&self) -> bool {
        self.info().0.status == "awaiting_human"
    }

    /// State + bounded audit trail (no input content, ever).
    pub fn state_json(&self) -> (Value, bool) {
        let mut inner = self.lock();
        let expired = Self::expire(&mut inner);
        if expired {
            self.changed.notify_all();
        }
        let info = inner.current.as_ref().map(Record::info).unwrap_or_default();
        (
            json!({
                "takeover": info,
                "audit": inner.audit,
            }),
            expired,
        )
    }

    /// Block until the current request completes or the request's own
    /// deadline passes (whichever first), bounded additionally by
    /// `wait` when given. Returns the final state; a wait that ends
    /// because the *caller's* bound elapsed while still awaiting
    /// returns status `awaiting_human` (not an error), so agents can
    /// poll in slices. No request at all is an error: waiting for a
    /// human nobody asked for is a caller bug.
    pub fn wait(&self, wait: Option<Duration>) -> JxResult<(TakeoverInfo, bool)> {
        let caller_deadline = wait.map(|d| Instant::now() + d);
        let mut inner = self.lock();
        if inner.current.is_none() {
            return Err(JxError::invalid_argument(
                "no takeover request exists for this session; request human help first",
            ));
        }
        loop {
            let expired = Self::expire(&mut inner);
            let rec = inner.current.as_ref().expect("checked above");
            if rec.status != "awaiting_human" {
                return Ok((rec.info(), expired));
            }
            let now = Instant::now();
            let mut wake = rec.deadline;
            if let Some(cd) = caller_deadline {
                wake = wake.min(cd);
            }
            if now >= wake {
                // Caller bound elapsed (request deadline is handled by
                // expire() above on the next pass).
                if caller_deadline.is_some_and(|cd| now >= cd) && now < rec.deadline {
                    return Ok((rec.info(), expired));
                }
                continue;
            }
            let (guard, _) = self
                .changed
                .wait_timeout(inner, wake - now)
                .unwrap_or_else(|e| e.into_inner());
            inner = guard;
        }
    }

    /// Human marks the request done/cancelled. Only valid while
    /// awaiting; completing twice is a conflict, not a no-op, so a
    /// stale viewer cannot silently "approve" a later request (seq
    /// must match when given).
    pub fn complete(
        &self,
        outcome: &str,
        completed_by: &str,
        seq: Option<u64>,
    ) -> JxResult<TakeoverInfo> {
        if !matches!(outcome, "done" | "cancelled") {
            return Err(JxError::invalid_argument(
                "outcome must be \"done\" or \"cancelled\"",
            ));
        }
        let mut inner = self.lock();
        Self::expire(&mut inner);
        let rec = inner.current.as_mut().ok_or_else(|| {
            JxError::new(
                ErrorKind::Conflict,
                "no takeover request exists for this session",
            )
        })?;
        if let Some(seq) = seq {
            if seq != rec.seq {
                return Err(JxError::new(
                    ErrorKind::Conflict,
                    format!(
                        "takeover seq {seq} is stale; current request is {}",
                        rec.seq
                    ),
                ));
            }
        }
        if rec.status != "awaiting_human" {
            return Err(JxError::new(
                ErrorKind::Conflict,
                format!(
                    "takeover request already finished with status {}",
                    rec.status
                ),
            ));
        }
        rec.status = outcome.to_string();
        rec.completed_by = Some(completed_by.to_string());
        rec.completed_at_ms = Some(now_ms());
        let info = rec.info();
        Self::audit(&mut inner);
        self.changed.notify_all();
        Ok(info)
    }

    /// Count one forwarded input event, enforcing awaiting state and
    /// the per-request cap. Content is never stored.
    pub fn count_input(&self) -> JxResult<()> {
        let mut inner = self.lock();
        let expired = Self::expire(&mut inner);
        if expired {
            self.changed.notify_all();
        }
        let rec = inner
            .current
            .as_mut()
            .ok_or_else(|| JxError::permission_denied("no takeover request is awaiting a human"))?;
        if rec.status != "awaiting_human" {
            return Err(JxError::permission_denied(
                "takeover is not active; human input is only forwarded while awaiting_human",
            ));
        }
        if rec.input_events >= MAX_INPUT_EVENTS {
            return Err(JxError::new(
                ErrorKind::ResourceExhausted,
                "takeover input event cap reached for this request",
            ));
        }
        rec.input_events += 1;
        Ok(())
    }
}

/// Validate one viewer input event and translate it to a CDP Input
/// command. Pure and bounded: coordinates, buttons, keys and text are
/// all capped; anything unrecognized is rejected, never passed raw.
pub fn input_command(event: &Value) -> JxResult<(&'static str, Value)> {
    let kind = event
        .get("type")
        .and_then(Value::as_str)
        .ok_or_else(|| JxError::invalid_argument("input event requires a string type"))?;
    let coord = |key: &str| -> JxResult<f64> {
        let v = event
            .get(key)
            .and_then(Value::as_f64)
            .ok_or_else(|| JxError::invalid_argument(format!("input event requires {key}")))?;
        if !v.is_finite() || !(0.0..=16384.0).contains(&v) {
            return Err(JxError::invalid_argument(format!(
                "{key} must be within 0..=16384"
            )));
        }
        Ok(v)
    };
    let modifiers = event.get("modifiers").and_then(Value::as_u64).unwrap_or(0);
    if modifiers > 15 {
        return Err(JxError::invalid_argument("modifiers must be within 0..=15"));
    }
    match kind {
        "mouseMoved" | "mousePressed" | "mouseReleased" | "mouseWheel" => {
            let mut params = json!({
                "type": kind,
                "x": coord("x")?,
                "y": coord("y")?,
                "modifiers": modifiers,
            });
            if kind == "mousePressed" || kind == "mouseReleased" {
                let button = event
                    .get("button")
                    .and_then(Value::as_str)
                    .unwrap_or("left");
                if !matches!(button, "left" | "middle" | "right") {
                    return Err(JxError::invalid_argument(
                        "button must be left, middle or right",
                    ));
                }
                let clicks = event.get("clickCount").and_then(Value::as_u64).unwrap_or(1);
                if !(1..=3).contains(&clicks) {
                    return Err(JxError::invalid_argument("clickCount must be within 1..=3"));
                }
                params["button"] = json!(button);
                params["clickCount"] = json!(clicks);
            }
            if kind == "mouseWheel" {
                for key in ["deltaX", "deltaY"] {
                    let v = event.get(key).and_then(Value::as_f64).unwrap_or(0.0);
                    if !v.is_finite() || !(-10000.0..=10000.0).contains(&v) {
                        return Err(JxError::invalid_argument(format!(
                            "{key} must be within -10000..=10000"
                        )));
                    }
                    params[key] = json!(v);
                }
            }
            Ok(("Input.dispatchMouseEvent", params))
        }
        "keyDown" | "keyUp" | "char" => {
            let key = event
                .get("key")
                .and_then(Value::as_str)
                .ok_or_else(|| JxError::invalid_argument("key event requires key"))?;
            if key.is_empty() || key.chars().count() > 64 {
                return Err(JxError::invalid_argument("key must be 1..=64 chars"));
            }
            let mut params = json!({
                "type": kind,
                "key": key,
                "modifiers": modifiers,
            });
            if let Some(code) = event.get("code").and_then(Value::as_str) {
                if code.chars().count() > 64 {
                    return Err(JxError::invalid_argument("code must be at most 64 chars"));
                }
                params["code"] = json!(code);
            }
            if kind == "char" {
                let text = event.get("text").and_then(Value::as_str).unwrap_or(key);
                if text.chars().count() > 256 {
                    return Err(JxError::invalid_argument("text must be at most 256 chars"));
                }
                params["text"] = json!(text);
            }
            Ok(("Input.dispatchKeyEvent", params))
        }
        other => Err(JxError::invalid_argument(format!(
            "unknown input event type {other:?}"
        ))),
    }
}

impl crate::session::Session {
    fn record_takeover_event(&mut self, kind: &str, info: &TakeoverInfo) {
        self.record_tab_event(json!({
            "type": kind,
            "seq": info.seq,
            "reason": info.reason,
            "status": info.status,
            "requested_by": info.requested_by,
            "completed_by": info.completed_by,
        }));
    }

    /// Agent asks for a human. Records a tab event; the session is
    /// `awaiting_human` until the human completes or it times out.
    pub fn request_human(
        &mut self,
        reason: &str,
        message: &str,
        timeout: Duration,
        requested_by: &str,
    ) -> JxResult<Value> {
        let info = self
            .takeover
            .request(reason, message, timeout, requested_by)?;
        self.record_takeover_event("takeover_requested", &info);
        self.touch();
        Ok(json!({ "takeover": info }))
    }

    /// Current takeover state + audit trail.
    pub fn takeover_state(&mut self) -> Value {
        let (state, expired) = self.takeover.state_json();
        if expired {
            let info = self.takeover.info().0;
            self.record_takeover_event("takeover_timeout", &info);
        }
        state
    }

    /// Shared handle so callers can wait without holding the session
    /// lock (human input/completion need it meanwhile).
    pub fn takeover_handle(&self) -> std::sync::Arc<Takeover> {
        std::sync::Arc::clone(&self.takeover)
    }

    /// After a wait returns, mirror a timeout transition into the
    /// tab-event log (completion is recorded by `complete_human`).
    pub fn note_takeover_wait(&mut self, info: &TakeoverInfo, expired: bool) {
        if expired {
            self.record_takeover_event("takeover_timeout", info);
        }
        self.touch();
    }

    /// Human marks done/cancelled (operator/ADMIN surface only; the
    /// API layer enforces who may call this).
    pub fn complete_human(
        &mut self,
        outcome: &str,
        completed_by: &str,
        seq: Option<u64>,
    ) -> JxResult<Value> {
        let info = self.takeover.complete(outcome, completed_by, seq)?;
        self.record_takeover_event("takeover_completed", &info);
        self.touch();
        Ok(json!({ "takeover": info }))
    }

    /// Forward one validated human input event to the active page.
    /// Only while awaiting_human; content is never logged/recorded.
    pub fn human_input(&mut self, event: &Value) -> JxResult<Value> {
        let (method, params) = input_command(event)?;
        self.takeover.count_input()?;
        let page = self.active()?;
        page.conn.call(method, params)?;
        self.touch();
        Ok(json!({ "ok": true }))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn request_complete_wait_and_audit() {
        let t = Takeover::default();
        assert_eq!(t.info().0.status, "idle");
        assert!(t.wait(None).is_err(), "wait without request is a bug");
        let info = t
            .request("captcha", "solve it", Duration::from_secs(60), "agent-a")
            .unwrap();
        assert_eq!(info.status, "awaiting_human");
        assert!(
            t.request("login", "", Duration::from_secs(60), "agent-a")
                .is_err(),
            "one at a time"
        );
        t.count_input().unwrap();
        // Stale seq cannot complete.
        assert!(t.complete("done", "operator", Some(99)).is_err());
        let done = t.complete("done", "operator", Some(info.seq)).unwrap();
        assert_eq!(done.status, "done");
        assert_eq!(done.input_events, 1);
        assert!(t.complete("done", "operator", None).is_err(), "twice");
        assert!(t.count_input().is_err(), "input after done rejected");
        let (state, _) = t.state_json();
        assert_eq!(state["audit"].as_array().unwrap().len(), 1);
        assert_eq!(state["audit"][0]["completed_by"], "operator");
        let (waited, _) = t.wait(None).unwrap();
        assert_eq!(waited.status, "done");
    }

    #[test]
    fn timeout_expires_and_wait_returns() {
        let t = Takeover::default();
        t.request("2fa", "", Duration::from_millis(30), "agent-a")
            .unwrap();
        let (info, _) = t.wait(None).unwrap();
        assert_eq!(info.status, "timeout");
        assert!(t.count_input().is_err());
        // A fresh request may follow a timed-out one.
        assert!(t
            .request("login", "", Duration::from_secs(60), "agent-a")
            .is_ok());
    }

    #[test]
    fn caller_bounded_wait_returns_awaiting() {
        let t = Takeover::default();
        t.request("login", "", Duration::from_secs(60), "agent-a")
            .unwrap();
        let (info, _) = t.wait(Some(Duration::from_millis(20))).unwrap();
        assert_eq!(info.status, "awaiting_human");
    }

    #[test]
    fn input_validation_bounds() {
        let (method, params) = input_command(
            &json!({"type":"mousePressed","x":10,"y":20,"button":"left","clickCount":1}),
        )
        .unwrap();
        assert_eq!(method, "Input.dispatchMouseEvent");
        assert_eq!(params["x"], 10.0);
        assert!(input_command(&json!({"type":"mousePressed","x":-1,"y":0})).is_err());
        assert!(input_command(&json!({"type":"mousePressed","x":0,"y":0,"button":"x"})).is_err());
        assert!(input_command(&json!({"type":"keyDown","key":"a".repeat(65)})).is_err());
        assert!(input_command(&json!({"type":"evaluate","expression":"1"})).is_err());
        let (method, _) = input_command(&json!({"type":"char","key":"a","text":"a"})).unwrap();
        assert_eq!(method, "Input.dispatchKeyEvent");
    }

    #[test]
    fn reason_and_timeout_validation() {
        assert!(validate_reason("captcha").is_ok());
        assert!(validate_reason("stealth").is_err());
        assert!(validate_timeout(Some(0)).is_err());
        assert!(validate_timeout(Some(u64::MAX)).is_err());
        assert_eq!(validate_timeout(None).unwrap(), DEFAULT_TAKEOVER_TIMEOUT);
    }
}
