//! Shared types, errors and configuration for JX Browser.

pub mod config;
pub mod error;
pub mod hash;
pub mod ids;
pub mod log;
pub mod types;

pub use config::{ApiTokenConfig, BrowserConfig, CdpTransport, NetworkPolicy, OptimizationConfig};
pub use error::{ErrorKind, JxError, JxResult};
pub use ids::{CheckpointId, IdGen, SessionId, TabId};
pub use types::{
    BoundingBox, BrowserMode, DownloadPolicy, ElementInfo, ElementType, InteractiveQuery,
    LaunchOptions, Locator, NetworkEvent, PdfOptions, Permission, ScreenshotFormat,
    ScreenshotOptions, SessionInfo, SessionUsage, TabInfo, TakeoverInfo, UsageQuota,
};
