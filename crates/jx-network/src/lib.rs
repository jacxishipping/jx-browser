//! Network intelligence.
//!
//! - `recorder`: collects Network domain CDP events into [`NetworkEvent`]s.
//! - `redact`: removes credentials from headers/logs before anything is
//!   stored or returned.
//! - `policy`: decides whether a URL may be navigated to (SSRF protection).

pub mod policy;
pub mod recorder;
pub mod redact;

pub use policy::{check_url, CheckOutcome, NavigationPolicy};
pub use recorder::NetworkRecorder;
pub use redact::{redact_headers, redact_url};
