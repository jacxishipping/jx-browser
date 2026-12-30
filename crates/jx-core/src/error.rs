//! Structured error type shared by every JX Browser crate.

use serde::{Deserialize, Serialize};
use std::fmt;

/// Machine-readable error category. Stable across releases.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ErrorKind {
    /// Caller supplied malformed or missing arguments.
    InvalidArgument,
    /// Requested entity (session, tab, element) does not exist.
    NotFound,
    /// Caller is not allowed to perform the operation.
    PermissionDenied,
    /// Operation exceeded its timeout.
    Timeout,
    /// The browser process exited or could not be reached.
    BrowserUnavailable,
    /// The page could not be navigated / network failure.
    NavigationFailed,
    /// Element could not be located.
    ElementNotFound,
    /// Locator matched more than one element (strict mode); refine
    /// the locator or set `nth`.
    AmbiguousLocator,
    /// State conflict (e.g. a takeover request already awaiting a
    /// human, or completing one twice).
    Conflict,
    /// CDP returned an error or an unexpected payload.
    Protocol,
    /// Local I/O failure.
    Io,
    /// Configuration problem.
    Configuration,
    /// The operation is not supported on this platform/runtime.
    Unsupported,
    /// Resource limits (memory, sessions) were hit.
    ResourceExhausted,
    /// Anything else; message carries details.
    Internal,
}

impl ErrorKind {
    /// Whether the same request may succeed if retried.
    pub fn is_retryable(self) -> bool {
        matches!(self, ErrorKind::Timeout | ErrorKind::BrowserUnavailable)
    }

    /// Stable machine-readable name (snake_case, matches the serde form).
    pub fn as_str(self) -> &'static str {
        match self {
            ErrorKind::InvalidArgument => "invalid_argument",
            ErrorKind::NotFound => "not_found",
            ErrorKind::PermissionDenied => "permission_denied",
            ErrorKind::Timeout => "timeout",
            ErrorKind::BrowserUnavailable => "browser_unavailable",
            ErrorKind::NavigationFailed => "navigation_failed",
            ErrorKind::ElementNotFound => "element_not_found",
            ErrorKind::AmbiguousLocator => "ambiguous_locator",
            ErrorKind::Conflict => "conflict",
            ErrorKind::Protocol => "protocol",
            ErrorKind::Io => "io",
            ErrorKind::Configuration => "configuration",
            ErrorKind::Unsupported => "unsupported",
            ErrorKind::ResourceExhausted => "resource_exhausted",
            ErrorKind::Internal => "internal",
        }
    }
}

/// The error type used throughout JX Browser.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct JxError {
    pub kind: ErrorKind,
    pub message: String,
    /// Optional structured details (selector, url, cdp code...).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub details: Option<serde_json::Value>,
}

impl JxError {
    pub fn new(kind: ErrorKind, message: impl Into<String>) -> Self {
        Self {
            kind,
            message: message.into(),
            details: None,
        }
    }

    pub fn with_details(mut self, details: serde_json::Value) -> Self {
        self.details = Some(details);
        self
    }

    pub fn invalid_argument(message: impl Into<String>) -> Self {
        Self::new(ErrorKind::InvalidArgument, message)
    }

    pub fn not_found(message: impl Into<String>) -> Self {
        Self::new(ErrorKind::NotFound, message)
    }

    pub fn permission_denied(message: impl Into<String>) -> Self {
        Self::new(ErrorKind::PermissionDenied, message)
    }

    pub fn protocol(message: impl Into<String>) -> Self {
        Self::new(ErrorKind::Protocol, message)
    }

    pub fn io(message: impl Into<String>) -> Self {
        Self::new(ErrorKind::Io, message)
    }

    pub fn internal(message: impl Into<String>) -> Self {
        Self::new(ErrorKind::Internal, message)
    }
}

impl fmt::Display for JxError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "[{}] {}", self.kind.as_str(), self.message)
    }
}

impl std::error::Error for JxError {}

impl From<std::io::Error> for JxError {
    fn from(e: std::io::Error) -> Self {
        JxError::io(e.to_string())
    }
}

impl From<serde_json::Error> for JxError {
    fn from(e: serde_json::Error) -> Self {
        JxError::protocol(format!("json: {e}"))
    }
}

/// Convenience result alias.
pub type JxResult<T> = Result<T, JxError>;
