//! Per-session request routing rules (mock / abort / continue), composed
//! with the SSRF [`NavigationPolicy`] — never instead of it.
//!
//! Composition rules (the security contract; see
//! `docs/security/security-model.md`):
//!
//! - Rules are evaluated in insertion order; the first match wins.
//! - `fulfill` and `abort` are answered locally by Chromium's Fetch
//!   domain. The request never touches the network, so a rule may match
//!   a private or non-existent URL to mock it — that grants no access to
//!   anything real. A redirect out of a fulfilled response is a new
//!   request and goes through rules + policy again.
//! - `continue` (and "no rule matched") means the request *will* hit the
//!   network, so it must still pass the full SSRF policy check. A
//!   continue rule can never allowlist a private address.
//!
//! Pattern semantics: an anchored glob over the whole URL. `*` matches
//! any sequence (including empty), `?` matches exactly one character,
//! everything else is literal. A backslash escapes the next character
//! (`\?`, `\*`, `\\`), which is how exact URLs containing a query
//! string are matched (HAR import generates these). Matching is
//! case-sensitive; write `https://api.example.com/*` or
//! `*/api/items*` accordingly. There is no regex and no substring
//! mode — `*` at both ends gives substring.

use crate::policy::{CheckOutcome, NavigationPolicy};
use crate::redact::redact_headers;
use jx_core::{JxError, JxResult};
use serde_json::{json, Value};
use std::collections::BTreeMap;
use std::sync::{Arc, Mutex};

/// Maximum rules per session.
pub const MAX_ROUTE_RULES: usize = 64;
/// Maximum pattern length in bytes.
pub const MAX_PATTERN_LEN: usize = 512;
/// Maximum fulfilled body size in bytes.
pub const MAX_FULFILL_BODY: usize = 256 * 1024;
/// Maximum fulfilled response headers.
pub const MAX_FULFILL_HEADERS: usize = 32;

/// What a matching rule does with the request.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RouteAction {
    /// Answer locally with this response; no network access.
    Fulfill {
        status: u16,
        headers: Vec<(String, String)>,
        body: String,
    },
    /// Fail locally with a CDP `Fetch.ErrorReason`; no network access.
    Abort { error_reason: String },
    /// Let the request proceed — still subject to the SSRF policy.
    Continue,
}

impl RouteAction {
    pub fn kind(&self) -> &'static str {
        match self {
            RouteAction::Fulfill { .. } => "fulfill",
            RouteAction::Abort { .. } => "abort",
            RouteAction::Continue => "continue",
        }
    }
    /// True when the request is answered locally and never reaches the
    /// network (fulfill/abort).
    pub fn is_local(&self) -> bool {
        !matches!(self, RouteAction::Continue)
    }
}

/// One routing rule.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RouteRule {
    pub id: u64,
    pub pattern: String,
    pub action: RouteAction,
}

impl RouteRule {
    /// Validate bounds and shapes. Fail closed on anything odd: these
    /// values are handed to Chromium's Fetch domain verbatim.
    pub fn validate(pattern: &str, action: &RouteAction) -> JxResult<()> {
        if pattern.is_empty() || pattern.len() > MAX_PATTERN_LEN {
            return Err(JxError::invalid_argument(format!(
                "route pattern must be 1..={MAX_PATTERN_LEN} bytes"
            )));
        }
        if pattern.chars().any(|c| c.is_control()) {
            return Err(JxError::invalid_argument(
                "route pattern must not contain control characters",
            ));
        }
        match action {
            RouteAction::Fulfill {
                status,
                headers,
                body,
            } => {
                if !(100..=599).contains(status) {
                    return Err(JxError::invalid_argument(
                        "fulfill status must be 100..=599",
                    ));
                }
                if body.len() > MAX_FULFILL_BODY {
                    return Err(JxError::invalid_argument(format!(
                        "fulfill body exceeds {MAX_FULFILL_BODY} bytes"
                    )));
                }
                if headers.len() > MAX_FULFILL_HEADERS {
                    return Err(JxError::invalid_argument(format!(
                        "fulfill headers exceed {MAX_FULFILL_HEADERS}"
                    )));
                }
                for (name, value) in headers {
                    let token = !name.is_empty()
                        && name.len() <= 128
                        && name.bytes().all(|b| {
                            b.is_ascii_alphanumeric()
                                || matches!(
                                    b,
                                    b'!' | b'#'
                                        | b'$'
                                        | b'%'
                                        | b'&'
                                        | b'\''
                                        | b'*'
                                        | b'+'
                                        | b'-'
                                        | b'.'
                                        | b'^'
                                        | b'_'
                                        | b'`'
                                        | b'|'
                                        | b'~'
                                )
                        });
                    if !token {
                        return Err(JxError::invalid_argument(format!(
                            "invalid fulfill header name: {name:?}"
                        )));
                    }
                    if value.len() > 1024 || value.chars().any(|c| c.is_control()) {
                        return Err(JxError::invalid_argument(format!(
                            "invalid fulfill header value for {name}"
                        )));
                    }
                    // Framing headers would desync Chromium from the body
                    // we hand it; CDP sets length from the body itself.
                    if matches!(
                        name.to_ascii_lowercase().as_str(),
                        "content-length" | "transfer-encoding" | "connection"
                    ) {
                        return Err(JxError::invalid_argument(format!(
                            "fulfill header {name} is managed by the runtime"
                        )));
                    }
                }
            }
            RouteAction::Abort { error_reason } => {
                if normalize_error_reason(error_reason).is_none() {
                    return Err(JxError::invalid_argument(format!(
                        "unknown abort error_reason {error_reason:?}; use a CDP Fetch.ErrorReason such as Aborted, Failed, ConnectionRefused, NameNotResolved, BlockedByClient"
                    )));
                }
            }
            RouteAction::Continue => {}
        }
        Ok(())
    }

    /// JSON view for list endpoints. The fulfilled body is *not* echoed
    /// (it may carry test credentials the caller planted) — only its
    /// size; sensitive header values are redacted like network logs.
    pub fn to_json(&self) -> Value {
        let mut out = json!({
            "id": self.id,
            "pattern": self.pattern,
            "action": self.action.kind(),
        });
        match &self.action {
            RouteAction::Fulfill {
                status,
                headers,
                body,
            } => {
                let map: BTreeMap<String, String> = headers.iter().cloned().collect();
                out["status"] = json!(status);
                out["headers"] = json!(redact_headers(&map));
                out["body_bytes"] = json!(body.len());
            }
            RouteAction::Abort { error_reason } => {
                out["error_reason"] = json!(error_reason);
            }
            RouteAction::Continue => {}
        }
        out
    }
}

/// CDP `Fetch.ErrorReason` values accepted for abort rules
/// (case-insensitive on input, stored canonical).
const ERROR_REASONS: &[&str] = &[
    "Failed",
    "Aborted",
    "TimedOut",
    "AccessDenied",
    "ConnectionClosed",
    "ConnectionReset",
    "ConnectionRefused",
    "ConnectionAborted",
    "ConnectionFailed",
    "NameNotResolved",
    "InternetDisconnected",
    "AddressUnreachable",
    "BlockedByClient",
    "BlockedByResponse",
];

pub fn normalize_error_reason(s: &str) -> Option<&'static str> {
    ERROR_REASONS
        .iter()
        .find(|r| r.eq_ignore_ascii_case(s))
        .copied()
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum GlobToken {
    Literal(char),
    AnyOne,
    AnySeq,
}

/// Anchored glob match: `*` any sequence, `?` one character, `\x`
/// literal `x` (so `\?` matches a query-string question mark), rest
/// literal. Iterative two-pointer with star backtracking over the
/// tokenized pattern, so a hostile pattern cannot blow up matching
/// (patterns are also length-capped at insert time).
pub fn glob_match(pattern: &str, text: &str) -> bool {
    let mut p: Vec<GlobToken> = Vec::with_capacity(pattern.len());
    let mut chars = pattern.chars();
    while let Some(c) = chars.next() {
        match c {
            '\\' => match chars.next() {
                Some(escaped) => p.push(GlobToken::Literal(escaped)),
                None => p.push(GlobToken::Literal('\\')),
            },
            '*' => p.push(GlobToken::AnySeq),
            '?' => p.push(GlobToken::AnyOne),
            other => p.push(GlobToken::Literal(other)),
        }
    }
    let t: Vec<char> = text.chars().collect();
    let (mut pi, mut ti) = (0usize, 0usize);
    let (mut star, mut star_ti) = (usize::MAX, 0usize);
    while ti < t.len() {
        let single = match p.get(pi) {
            Some(GlobToken::AnyOne) => true,
            Some(GlobToken::Literal(c)) => *c == t[ti],
            _ => false,
        };
        if single {
            pi += 1;
            ti += 1;
        } else if p.get(pi) == Some(&GlobToken::AnySeq) {
            star = pi;
            star_ti = ti;
            pi += 1;
        } else if star != usize::MAX {
            pi = star + 1;
            star_ti += 1;
            ti = star_ti;
        } else {
            return false;
        }
    }
    while p.get(pi) == Some(&GlobToken::AnySeq) {
        pi += 1;
    }
    pi == p.len()
}

/// The outcome of routing one paused request.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RouteDecision {
    Fulfill {
        status: u16,
        headers: Vec<(String, String)>,
        body: String,
    },
    Abort {
        error_reason: String,
    },
    /// Proceed to the network; the SSRF policy allowed this URL.
    Continue,
    /// Proceeding would hit the network and the SSRF policy refused.
    Blocked(String),
}

#[derive(Debug, Default)]
struct Inner {
    rules: Vec<RouteRule>,
    next_id: u64,
}

/// A session's routing rules, shared by every tab in the session (the
/// Fetch interceptor closures hold a clone). Cheap to clone.
#[derive(Debug, Clone, Default)]
pub struct RouteRuleSet {
    inner: Arc<Mutex<Inner>>,
}

impl RouteRuleSet {
    pub fn new() -> Self {
        Self::default()
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, Inner> {
        self.inner.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Add a rule; returns its id. Rules match in insertion order.
    pub fn add(&self, pattern: &str, action: RouteAction) -> JxResult<u64> {
        RouteRule::validate(pattern, &action)?;
        let action = match action {
            RouteAction::Abort { error_reason } => RouteAction::Abort {
                error_reason: normalize_error_reason(&error_reason)
                    .expect("validated")
                    .to_string(),
            },
            other => other,
        };
        let mut inner = self.lock();
        if inner.rules.len() >= MAX_ROUTE_RULES {
            return Err(JxError::new(
                jx_core::ErrorKind::ResourceExhausted,
                format!("route rule limit reached ({MAX_ROUTE_RULES} per session)"),
            ));
        }
        inner.next_id += 1;
        let id = inner.next_id;
        inner.rules.push(RouteRule {
            id,
            pattern: pattern.to_string(),
            action,
        });
        Ok(id)
    }

    /// Add several rules atomically: every rule is validated and the
    /// capacity check passes before any is inserted, so a batch
    /// (HAR import) never half-applies. Returns the new rule ids.
    pub fn add_many(&self, rules: Vec<(String, RouteAction)>) -> JxResult<Vec<u64>> {
        let mut prepared = Vec::with_capacity(rules.len());
        for (pattern, action) in rules {
            RouteRule::validate(&pattern, &action)?;
            let action = match action {
                RouteAction::Abort { error_reason } => RouteAction::Abort {
                    error_reason: normalize_error_reason(&error_reason)
                        .expect("validated")
                        .to_string(),
                },
                other => other,
            };
            prepared.push((pattern, action));
        }
        let mut inner = self.lock();
        if inner.rules.len() + prepared.len() > MAX_ROUTE_RULES {
            return Err(JxError::new(
                jx_core::ErrorKind::ResourceExhausted,
                format!("route rule limit reached ({MAX_ROUTE_RULES} per session)"),
            ));
        }
        let mut ids = Vec::with_capacity(prepared.len());
        for (pattern, action) in prepared {
            inner.next_id += 1;
            let id = inner.next_id;
            ids.push(id);
            inner.rules.push(RouteRule {
                id,
                pattern,
                action,
            });
        }
        Ok(ids)
    }

    pub fn list(&self) -> Vec<RouteRule> {
        self.lock().rules.clone()
    }

    /// Remove one rule by id; returns whether it existed.
    pub fn remove(&self, id: u64) -> bool {
        let mut inner = self.lock();
        let before = inner.rules.len();
        inner.rules.retain(|r| r.id != id);
        inner.rules.len() != before
    }

    /// Remove all rules; returns how many there were.
    pub fn clear(&self) -> usize {
        let mut inner = self.lock();
        let n = inner.rules.len();
        inner.rules.clear();
        n
    }

    pub fn is_empty(&self) -> bool {
        self.lock().rules.is_empty()
    }

    /// First matching rule's action for `url`, if any.
    pub fn matching_action(&self, url: &str) -> Option<RouteAction> {
        self.lock()
            .rules
            .iter()
            .find(|r| glob_match(&r.pattern, url))
            .map(|r| r.action.clone())
    }

    /// True when a fulfill/abort rule matches: the request is answered
    /// locally and never reaches the network, so callers (e.g. `goto`)
    /// may skip the policy pre-check for it. A continue match is *not*
    /// local and never skips anything.
    pub fn answers_locally(&self, url: &str) -> bool {
        self.matching_action(url).is_some_and(|a| a.is_local())
    }

    /// Decide one paused request. This is the single composition point
    /// with the SSRF policy: fulfill/abort short-circuit before the
    /// policy (no network), everything else must pass it.
    pub fn decide(&self, url: &str, policy: &NavigationPolicy) -> RouteDecision {
        match self.matching_action(url) {
            Some(RouteAction::Fulfill {
                status,
                headers,
                body,
            }) => RouteDecision::Fulfill {
                status,
                headers,
                body,
            },
            Some(RouteAction::Abort { error_reason }) => RouteDecision::Abort { error_reason },
            Some(RouteAction::Continue) | None => match policy.check(url) {
                CheckOutcome::Allow => RouteDecision::Continue,
                CheckOutcome::Block(reason) => RouteDecision::Blocked(reason),
            },
        }
    }
}

/// Parse a rule from the JSON shape shared by MCP and REST:
/// `{pattern, action: "fulfill"|"abort"|"continue", status?, headers?,
/// body?, error_reason?}`. Headers may be an object or a list of
/// `{name, value}`. Defaults: status 200, body "", error_reason Aborted.
pub fn parse_rule_json(v: &Value) -> JxResult<(String, RouteAction)> {
    let pattern = v
        .get("pattern")
        .and_then(Value::as_str)
        .ok_or_else(|| JxError::invalid_argument("missing string field pattern"))?
        .to_string();
    let action_name = v
        .get("action")
        .and_then(Value::as_str)
        .ok_or_else(|| JxError::invalid_argument("missing string field action"))?;
    let action = match action_name {
        "fulfill" => {
            let status = v.get("status").and_then(Value::as_u64).unwrap_or(200);
            let status = u16::try_from(status)
                .map_err(|_| JxError::invalid_argument("fulfill status must be 100..=599"))?;
            let mut headers: Vec<(String, String)> = Vec::new();
            match v.get("headers") {
                None => {}
                Some(Value::Object(map)) => {
                    for (k, val) in map {
                        let val = val.as_str().ok_or_else(|| {
                            JxError::invalid_argument(format!("header {k} value must be a string"))
                        })?;
                        headers.push((k.clone(), val.to_string()));
                    }
                }
                Some(Value::Array(items)) => {
                    for item in items {
                        let name = item.get("name").and_then(Value::as_str).ok_or_else(|| {
                            JxError::invalid_argument("header entries need name and value")
                        })?;
                        let val = item.get("value").and_then(Value::as_str).ok_or_else(|| {
                            JxError::invalid_argument("header entries need name and value")
                        })?;
                        headers.push((name.to_string(), val.to_string()));
                    }
                }
                Some(_) => {
                    return Err(JxError::invalid_argument(
                        "headers must be an object or a list of {name, value}",
                    ))
                }
            }
            if let Some(ct) = v.get("content_type").and_then(Value::as_str) {
                if !headers
                    .iter()
                    .any(|(n, _)| n.eq_ignore_ascii_case("content-type"))
                {
                    headers.push(("Content-Type".to_string(), ct.to_string()));
                }
            }
            let body = match v.get("body") {
                None => String::new(),
                Some(Value::String(s)) => s.clone(),
                Some(other) => {
                    return Err(JxError::invalid_argument(format!(
                        "fulfill body must be a string, got {}",
                        other
                    )))
                }
            };
            RouteAction::Fulfill {
                status,
                headers,
                body,
            }
        }
        "abort" => RouteAction::Abort {
            error_reason: v
                .get("error_reason")
                .and_then(Value::as_str)
                .unwrap_or("Aborted")
                .to_string(),
        },
        "continue" => RouteAction::Continue,
        other => {
            return Err(JxError::invalid_argument(format!(
                "unknown route action {other:?}; use fulfill, abort or continue"
            )))
        }
    };
    RouteRule::validate(&pattern, &action)?;
    Ok((pattern, action))
}

#[cfg(test)]
mod tests {
    use super::*;
    use jx_core::NetworkPolicy;

    fn default_policy() -> NavigationPolicy {
        NavigationPolicy::new(NetworkPolicy::default())
    }

    #[test]
    fn glob_semantics() {
        assert!(glob_match(
            "https://api.example.com/*",
            "https://api.example.com/v1/x?y=1"
        ));
        assert!(!glob_match(
            "https://api.example.com/*",
            "https://api.example.com.evil.com/"
        ));
        assert!(glob_match("*/api/items*", "https://x.test/api/items/3"));
        assert!(glob_match("https://x.test/a?c", "https://x.test/abc"));
        assert!(!glob_match("https://x.test/a?c", "https://x.test/ac"));
        assert!(glob_match("*", "anything at all"));
        assert!(glob_match("https://x.test/", "https://x.test/"));
        assert!(!glob_match("https://x.test/", "https://x.test/a"));
        assert!(glob_match("*a*b*c*", "xaaybbzcc"));
        assert!(!glob_match("*a*b*c*", "xcba"));
        // Backslash escapes: exact URLs with query strings.
        assert!(glob_match(
            r"https://x.test/search\?q=\*",
            "https://x.test/search?q=*"
        ));
        assert!(!glob_match(
            r"https://x.test/search\?q=1",
            "https://x.test/searchXq=1"
        ));
        assert!(glob_match(r"https://x.test/a\\b", r"https://x.test/a\b"));
    }

    #[test]
    fn validation_bounds() {
        let ok = RouteAction::Fulfill {
            status: 200,
            headers: vec![("Content-Type".into(), "application/json".into())],
            body: "{}".into(),
        };
        assert!(RouteRule::validate("https://x.test/*", &ok).is_ok());
        assert!(RouteRule::validate("", &ok).is_err());
        assert!(RouteRule::validate(&"x".repeat(513), &ok).is_err());
        let bad_status = RouteAction::Fulfill {
            status: 99,
            headers: vec![],
            body: String::new(),
        };
        assert!(RouteRule::validate("*", &bad_status).is_err());
        let framing = RouteAction::Fulfill {
            status: 200,
            headers: vec![("Content-Length".into(), "2".into())],
            body: "{}".into(),
        };
        assert!(RouteRule::validate("*", &framing).is_err());
        let crlf = RouteAction::Fulfill {
            status: 200,
            headers: vec![("X-Test".into(), "a\r\nInjected: 1".into())],
            body: String::new(),
        };
        assert!(RouteRule::validate("*", &crlf).is_err());
        let big = RouteAction::Fulfill {
            status: 200,
            headers: vec![],
            body: "x".repeat(MAX_FULFILL_BODY + 1),
        };
        assert!(RouteRule::validate("*", &big).is_err());
        assert!(RouteRule::validate(
            "*",
            &RouteAction::Abort {
                error_reason: "nope".into()
            }
        )
        .is_err());
    }

    #[test]
    fn continue_rule_never_bypasses_policy() {
        let rules = RouteRuleSet::new();
        rules.add("*", RouteAction::Continue).unwrap();
        // Private address with a matching continue rule: still blocked.
        match rules.decide("http://127.0.0.1:9/admin", &default_policy()) {
            RouteDecision::Blocked(_) => {}
            other => panic!("expected Blocked, got {other:?}"),
        }
        match rules.decide(
            "http://169.254.169.254/latest/meta-data/",
            &default_policy(),
        ) {
            RouteDecision::Blocked(_) => {}
            other => panic!("expected Blocked, got {other:?}"),
        }
    }

    #[test]
    fn fulfill_and_abort_answer_locally_even_for_private_urls() {
        let rules = RouteRuleSet::new();
        rules
            .add(
                "http://127.0.0.1:9/*",
                RouteAction::Fulfill {
                    status: 200,
                    headers: vec![],
                    body: "mock".into(),
                },
            )
            .unwrap();
        assert!(rules.answers_locally("http://127.0.0.1:9/x"));
        match rules.decide("http://127.0.0.1:9/x", &default_policy()) {
            RouteDecision::Fulfill { body, .. } => assert_eq!(body, "mock"),
            other => panic!("expected Fulfill, got {other:?}"),
        }
        let rules = RouteRuleSet::new();
        rules
            .add(
                "*",
                RouteAction::Abort {
                    error_reason: "connectionrefused".into(),
                },
            )
            .unwrap();
        match rules.decide("http://10.0.0.1/", &default_policy()) {
            RouteDecision::Abort { error_reason } => {
                assert_eq!(error_reason, "ConnectionRefused")
            }
            other => panic!("expected Abort, got {other:?}"),
        }
    }

    #[test]
    fn first_match_wins_and_caps_hold() {
        let rules = RouteRuleSet::new();
        let a = rules.add("*/x*", RouteAction::Continue).unwrap();
        rules
            .add(
                "*",
                RouteAction::Abort {
                    error_reason: "Aborted".into(),
                },
            )
            .unwrap();
        assert_eq!(
            rules.matching_action("https://e.test/x"),
            Some(RouteAction::Continue)
        );
        assert!(rules.remove(a));
        assert!(!rules.remove(a));
        assert_eq!(rules.clear(), 1);
        for _ in 0..MAX_ROUTE_RULES {
            rules.add("*", RouteAction::Continue).unwrap();
        }
        assert!(rules.add("*", RouteAction::Continue).is_err());
    }

    #[test]
    fn parse_json_shapes() {
        let (p, a) = parse_rule_json(&json!({
            "pattern": "*/api/*", "action": "fulfill", "status": 201,
            "content_type": "application/json", "body": "{\"ok\":true}",
            "headers": {"X-Test": "1"}
        }))
        .unwrap();
        assert_eq!(p, "*/api/*");
        match a {
            RouteAction::Fulfill {
                status,
                headers,
                body,
            } => {
                assert_eq!(status, 201);
                assert_eq!(body, "{\"ok\":true}");
                assert!(headers
                    .iter()
                    .any(|(n, v)| n == "Content-Type" && v == "application/json"));
            }
            other => panic!("{other:?}"),
        }
        assert!(parse_rule_json(&json!({"pattern": "*", "action": "redirect"})).is_err());
        assert!(parse_rule_json(&json!({"action": "abort"})).is_err());
        let (_, a) = parse_rule_json(&json!({"pattern": "*", "action": "abort"})).unwrap();
        assert_eq!(
            a,
            RouteAction::Abort {
                error_reason: "Aborted".into()
            }
        );
    }

    #[test]
    fn list_json_redacts_and_omits_body() {
        let rule = RouteRule {
            id: 7,
            pattern: "*".into(),
            action: RouteAction::Fulfill {
                status: 200,
                headers: vec![("Authorization".into(), "Bearer secret".into())],
                body: "planted-secret".into(),
            },
        };
        let v = rule.to_json();
        assert_eq!(v["headers"]["Authorization"], "[REDACTED]");
        assert_eq!(v["body_bytes"], 14);
        assert!(!v.to_string().contains("planted-secret"));
        assert!(!v.to_string().contains("Bearer secret"));
    }
}
