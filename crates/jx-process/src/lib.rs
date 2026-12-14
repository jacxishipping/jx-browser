//! Owns the lifetime of one Chromium browser process.

pub mod browser_process;
pub mod metrics;

pub use browser_process::{BrowserProcess, BrowserProcessOptions};
pub use metrics::{ProcessMetrics, ProcessSnapshot};
