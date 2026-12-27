//! The only crate that knows about the host operating system.
//!
//! Everything OS-specific (path conventions, Chromium executable names,
//! process termination flags) lives here behind one API.

pub mod chromium;
pub mod paths;
pub mod process_control;

pub use chromium::{discover_chromium, discover_headless_shell, ChromiumBinary, DiscoverySource};
pub use paths::{
    data_dir, executable_name, restrict_file_permissions, restrict_permissions, PlatformPaths,
};
pub use process_control::{kill_tree, ProcessPlatform};

/// The platform JX Browser is running on.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Platform {
    Linux,
    MacOs,
    Windows,
    Other,
}

impl Platform {
    pub fn current() -> Self {
        if cfg!(target_os = "linux") {
            Platform::Linux
        } else if cfg!(target_os = "macos") {
            Platform::MacOs
        } else if cfg!(target_os = "windows") {
            Platform::Windows
        } else {
            Platform::Other
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Platform::Linux => "linux",
            Platform::MacOs => "macos",
            Platform::Windows => "windows",
            Platform::Other => "other",
        }
    }

    /// Target triple prefix used to resolve bundled browser directories.
    pub fn arch(self) -> &'static str {
        if cfg!(target_arch = "aarch64") {
            "arm64"
        } else if cfg!(target_arch = "x86_64") {
            "x64"
        } else {
            "unknown"
        }
    }
}
