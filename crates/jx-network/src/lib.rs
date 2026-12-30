//! Network intelligence.
//!
//! - `recorder`: collects Network domain CDP events into `NetworkEvent`s.
//! - `redact`: removes credentials from headers/logs before anything is
//!   stored or returned.
//! - `policy`: decides whether a URL may be navigated to (SSRF protection).
//! - `routing`: per-session fulfill/abort/continue rules, composed with
//!   the policy so a rule can never allowlist a private address.

pub mod policy;
pub mod recorder;
pub mod redact;
pub mod routing;

pub use policy::{check_url, CheckOutcome, NavigationPolicy};
pub use recorder::NetworkRecorder;
pub use redact::{redact_headers, redact_url};
pub use routing::{parse_rule_json, RouteAction, RouteDecision, RouteRule, RouteRuleSet};
