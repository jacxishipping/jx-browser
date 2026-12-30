//! Shared types, errors and configuration for JX Browser.

pub mod config;
pub mod error;
pub mod hardening;
pub mod hash;
pub mod ids;
pub mod log;
pub mod types;

pub use config::{
    validate_owner, ApiTokenConfig, AuditConfig, BrowserConfig, CdpTransport, NetworkPolicy,
    OptimizationConfig, Principal, RateLimitConfig, WatchConfig,
};
pub use error::{ErrorKind, JxError, JxResult};
pub use hardening::{AuditEntry, AuditLog, IpNet, LiveAuth, RateLimiter, ReloadReport};
pub use ids::{CheckpointId, IdGen, SessionId, TabId, WatchId};
pub use types::{
    BoundingBox, BrowserMode, DownloadPolicy, ElementInfo, ElementType, InteractiveQuery,
    LaunchOptions, Locator, NetworkEvent, PdfOptions, Permission, ScreenshotFormat,
    ScreenshotOptions, SessionInfo, SessionUsage, TabInfo, TakeoverInfo, UsageQuota,
};
