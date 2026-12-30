//! Platform path conventions.

use crate::Platform;
use std::path::PathBuf;

/// Resolved, per-user directories used by JX Browser.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PlatformPaths {
    /// Root for profiles, downloads, metadata.
    pub data: PathBuf,
    /// Per-session browser profiles.
    pub profiles: PathBuf,
    /// Downloaded files.
    pub downloads: PathBuf,
    /// Logs.
    pub logs: PathBuf,
    /// Saved auth-state profiles, per owner: `auth-profiles/<owner>/<name>.json`.
    pub auth_profiles: PathBuf,
    /// Session checkpoints, per owner: `checkpoints/<owner>/<id>.json`.
    /// Credential files like auth profiles (cookies/storage/tab URLs).
    pub checkpoints: PathBuf,
    /// Visual-diff screenshot baselines, per owner:
    /// `visual-baselines/<owner>/<name>.json` (0600; screenshots can
    /// show logged-in content).
    pub visual_baselines: PathBuf,
}

impl PlatformPaths {
    pub fn new(root: PathBuf) -> Self {
        Self {
            profiles: root.join("profiles"),
            downloads: root.join("downloads"),
            logs: root.join("logs"),
            auth_profiles: root.join("auth-profiles"),
            checkpoints: root.join("checkpoints"),
            visual_baselines: root.join("visual-baselines"),
            data: root,
        }
    }

    /// Create every directory if missing.
    ///
    /// On Unix the directories are forced to `0700`: profiles hold cookies
    /// and storage (with `--password-store=basic`, effectively plaintext),
    /// so other local users must not be able to read them regardless of
    /// the process umask.
    pub fn ensure(&self) -> std::io::Result<()> {
        for d in [
            &self.data,
            &self.profiles,
            &self.downloads,
            &self.logs,
            &self.auth_profiles,
            &self.checkpoints,
            &self.visual_baselines,
        ] {
            std::fs::create_dir_all(d)?;
            restrict_permissions(d);
        }
        Ok(())
    }
}

/// Default data directory:
/// - Linux/macOS: `$XDG_DATA_HOME/jx-browser` or `~/.local/share/jx-browser`
/// - Windows: `%LOCALAPPDATA%\jx-browser`
pub fn data_dir() -> PathBuf {
    match Platform::current() {
        Platform::Windows => std::env::var_os("LOCALAPPDATA")
            .map(PathBuf::from)
            .unwrap_or_else(|| PathBuf::from("."))
            .join("jx-browser"),
        _ => {
            if let Some(xdg) = std::env::var_os("XDG_DATA_HOME") {
                PathBuf::from(xdg).join("jx-browser")
            } else if let Some(home) = std::env::var_os("HOME") {
                PathBuf::from(home).join(".local/share/jx-browser")
            } else {
                PathBuf::from(".jx-browser")
            }
        }
    }
}

/// Executable file name with platform extension.
pub fn executable_name(base: &str) -> String {
    if Platform::current() == Platform::Windows {
        format!("{base}.exe")
    } else {
        base.to_string()
    }
}

/// Force `0600` on a file holding credentials (Unix); no-op elsewhere.
pub fn restrict_file_permissions(file: &std::path::Path) {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = std::fs::set_permissions(file, std::fs::Permissions::from_mode(0o600));
    }
    #[cfg(not(unix))]
    {
        let _ = file;
    }
}

/// Force `0700` on a directory (Unix); no-op elsewhere.
pub fn restrict_permissions(dir: &std::path::Path) {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = std::fs::set_permissions(dir, std::fs::Permissions::from_mode(0o700));
    }
    #[cfg(not(unix))]
    {
        let _ = dir;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn paths_are_under_root() {
        let p = PlatformPaths::new(PathBuf::from("/tmp/jx"));
        assert_eq!(p.profiles, PathBuf::from("/tmp/jx/profiles"));
        assert_eq!(p.downloads, PathBuf::from("/tmp/jx/downloads"));
    }

    #[test]
    fn data_dir_is_absolute_when_home_is_set() {
        // HOME is set in every normal test environment.
        if std::env::var_os("HOME").is_some() {
            assert!(data_dir().is_absolute());
        }
    }
}
