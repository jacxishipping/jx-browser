//! Chromium executable discovery.
//!
//! Resolution order (first hit wins):
//! 1. Explicit path (config or `JX_BROWSER_EXECUTABLE`).
//! 2. `JX_BROWSER_HOME` directory containing a provisioned browser.
//! 3. Playwright browser cache (`~/.cache/ms-playwright`), newest first.
//! 4. `google-chrome` / `chromium` / `chromium-browser` on `PATH` (Unix) or
//!    the standard Program Files locations (Windows), macOS app bundles.
//!
//! Discovery never downloads anything; `jx-browser install` handles that.

use crate::Platform;
use jx_core::JxResult;
use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};

/// Where the executable was found.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DiscoverySource {
    Explicit,
    JxHome,
    PlaywrightCache,
    SystemPath,
    MacAppBundle,
    WindowsProgramFiles,
}

/// A usable Chromium binary.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ChromiumBinary {
    pub path: PathBuf,
    pub source: DiscoverySource,
    /// Version string if it could be read from the directory layout.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub version: Option<String>,
}

fn is_executable(path: &Path) -> bool {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        path.is_file()
            && std::fs::metadata(path)
                .map(|m| m.permissions().mode() & 0o111 != 0)
                .unwrap_or(false)
    }
    #[cfg(not(unix))]
    {
        path.is_file()
    }
}

fn from_path(name: &str) -> Option<PathBuf> {
    let path_var = std::env::var_os("PATH")?;
    for dir in std::env::split_paths(&path_var) {
        let candidate = dir.join(crate::paths::executable_name(name));
        if is_executable(&candidate) {
            return Some(candidate);
        }
    }
    None
}

fn playwright_candidates() -> Vec<ChromiumBinary> {
    let mut out = Vec::new();
    let cache = match std::env::var_os("HOME") {
        Some(home) => PathBuf::from(home).join(".cache/ms-playwright"),
        None => return out,
    };
    let Ok(entries) = std::fs::read_dir(&cache) else {
        return out;
    };
    let mut dirs: Vec<(u64, PathBuf)> = entries
        .filter_map(|e| e.ok())
        .filter_map(|e| {
            let name = e.file_name().to_string_lossy().to_string();
            let rev: u64 = name.strip_prefix("chromium-")?.parse().ok()?;
            Some((rev, e.path()))
        })
        .collect();
    // Newest revision first.
    dirs.sort_by_key(|d| std::cmp::Reverse(d.0));
    for (rev, dir) in dirs {
        for rel in [
            "chrome-linux64/chrome",
            "chrome-linux/chrome",
            "chrome-mac/Chromium.app/Contents/MacOS/Chromium",
        ] {
            let candidate = dir.join(rel);
            if is_executable(&candidate) {
                out.push(ChromiumBinary {
                    path: candidate,
                    source: DiscoverySource::PlaywrightCache,
                    version: Some(format!("playwright-rev-{rev}")),
                });
                break;
            }
        }
    }
    out
}

fn jx_home_candidates() -> Vec<ChromiumBinary> {
    let Some(home) = std::env::var_os("JX_BROWSER_HOME") else {
        return Vec::new();
    };
    let home = PathBuf::from(home);
    let platform = Platform::current();
    let rels = match platform {
        Platform::Linux => vec![
            "chrome-headless-shell-linux64/chrome-headless-shell",
            "chrome-linux64/chrome",
            "chromium/chrome",
            "chrome",
        ],
        Platform::MacOs => vec![
            "Chromium.app/Contents/MacOS/Chromium",
            "chrome-mac/Chromium.app/Contents/MacOS/Chromium",
        ],
        Platform::Windows => vec![
            "chrome-win64/chrome.exe",
            "chrome-win/chrome.exe",
            "chrome.exe",
        ],
        Platform::Other => vec!["chrome"],
    };
    rels.into_iter()
        .map(|rel| home.join(rel))
        .filter(|p| is_executable(p))
        .map(|path| ChromiumBinary {
            path,
            source: DiscoverySource::JxHome,
            version: None,
        })
        .collect()
}

/// Find a Chromium headless-shell executable (lightweight runtime).
///
/// The headless shell is a stripped browser build: no GPU stack, no
/// extensions, no windowing, far lower memory. It speaks the same CDP, so it
/// fits agent browsing. Returns `None` when unavailable; callers then fall
/// back to the full Chromium in headless mode.
pub fn discover_headless_shell() -> Option<ChromiumBinary> {
    if let Some(env_path) = std::env::var_os("JX_HEADLESS_SHELL") {
        let p = PathBuf::from(env_path);
        if is_executable(&p) {
            return Some(ChromiumBinary {
                path: p,
                source: DiscoverySource::Explicit,
                version: None,
            });
        }
    }
    if let Some(home) = std::env::var_os("JX_BROWSER_HOME") {
        let home = PathBuf::from(home);
        for rel in [
            "chrome-headless-shell-linux64/chrome-headless-shell",
            "chrome-headless-shell-mac-arm64/chrome-headless-shell",
            "chrome-headless-shell-mac-x64/chrome-headless-shell",
            "chrome-headless-shell-win64/chrome-headless-shell.exe",
            "chrome-headless-shell",
        ] {
            let p = home.join(rel);
            if is_executable(&p) {
                return Some(ChromiumBinary {
                    path: p,
                    source: DiscoverySource::JxHome,
                    version: None,
                });
            }
        }
    }
    if let Some(entries) =
        std::env::var_os("HOME").map(|h| PathBuf::from(h).join(".cache/ms-playwright"))
    {
        if let Ok(rd) = std::fs::read_dir(entries) {
            let mut dirs: Vec<(u64, PathBuf)> = rd
                .filter_map(|e| e.ok())
                .filter_map(|e| {
                    let name = e.file_name().to_string_lossy().to_string();
                    let rev: u64 = name
                        .strip_prefix("chromium_headless_shell-")?
                        .parse()
                        .ok()?;
                    Some((rev, e.path()))
                })
                .collect();
            dirs.sort_by_key(|d| std::cmp::Reverse(d.0));
            for (rev, dir) in dirs {
                for rel in [
                    "chrome-headless-shell-linux64/chrome-headless-shell",
                    "chrome-headless-shell-mac-arm64/chrome-headless-shell",
                    "chrome-headless-shell-mac-x64/chrome-headless-shell",
                    "chrome-headless-shell-win64/chrome-headless-shell.exe",
                ] {
                    let p = dir.join(rel);
                    if is_executable(&p) {
                        return Some(ChromiumBinary {
                            path: p,
                            source: DiscoverySource::PlaywrightCache,
                            version: Some(format!("playwright-rev-{rev}")),
                        });
                    }
                }
            }
        }
    }
    for name in ["chrome-headless-shell", "headless_shell"] {
        if let Some(p) = from_path(name) {
            return Some(ChromiumBinary {
                path: p,
                source: DiscoverySource::SystemPath,
                version: None,
            });
        }
    }
    None
}

/// Find a Chromium-compatible executable for the current host.
pub fn discover_chromium(explicit: Option<&Path>) -> JxResult<ChromiumBinary> {
    if let Some(path) = explicit {
        if is_executable(path) {
            return Ok(ChromiumBinary {
                path: path.to_path_buf(),
                source: DiscoverySource::Explicit,
                version: None,
            });
        }
        return Err(jx_core::JxError::new(
            jx_core::ErrorKind::Configuration,
            format!(
                "configured Chromium executable is missing or not executable: {}",
                path.display()
            ),
        ));
    }
    if let Some(env_path) = std::env::var_os("JX_BROWSER_EXECUTABLE") {
        let p = PathBuf::from(env_path);
        if is_executable(&p) {
            return Ok(ChromiumBinary {
                path: p,
                source: DiscoverySource::Explicit,
                version: None,
            });
        }
    }
    if let Some(found) = jx_home_candidates().into_iter().next() {
        return Ok(found);
    }
    if let Some(found) = playwright_candidates().into_iter().next() {
        return Ok(found);
    }
    match Platform::current() {
        Platform::Linux => {
            for name in [
                "google-chrome",
                "google-chrome-stable",
                "chromium",
                "chromium-browser",
            ] {
                if let Some(p) = from_path(name) {
                    return Ok(ChromiumBinary {
                        path: p,
                        source: DiscoverySource::SystemPath,
                        version: None,
                    });
                }
            }
        }
        Platform::MacOs => {
            for p in [
                "/Applications/Google Chrome.app/Contents/MacOS/Google Chrome",
                "/Applications/Chromium.app/Contents/MacOS/Chromium",
            ] {
                let p = PathBuf::from(p);
                if is_executable(&p) {
                    return Ok(ChromiumBinary {
                        path: p,
                        source: DiscoverySource::MacAppBundle,
                        version: None,
                    });
                }
            }
        }
        Platform::Windows => {
            for base in [
                r"C:\Program Files\Google\Chrome\Application\chrome.exe",
                r"C:\Program Files (x86)\Google\Chrome\Application\chrome.exe",
                r"C:\Program Files\Chromium\Application\chrome.exe",
            ] {
                let p = PathBuf::from(base);
                if is_executable(&p) {
                    return Ok(ChromiumBinary {
                        path: p,
                        source: DiscoverySource::WindowsProgramFiles,
                        version: None,
                    });
                }
            }
        }
        Platform::Other => {}
    }
    Err(jx_core::JxError::new(
        jx_core::ErrorKind::BrowserUnavailable,
        "no Chromium executable found; run `jx-browser install` or set JX_BROWSER_EXECUTABLE",
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn explicit_path_is_honored_and_validated() {
        // /bin/sh exists and is executable on Unix.
        #[cfg(unix)]
        {
            let found = discover_chromium(Some(Path::new("/bin/sh"))).unwrap();
            assert_eq!(found.source, DiscoverySource::Explicit);
        }
        let err = discover_chromium(Some(Path::new("/nonexistent/chrome"))).unwrap_err();
        assert_eq!(err.kind, jx_core::ErrorKind::Configuration);
    }

    #[test]
    fn headless_shell_discovery_is_optional_but_valid_when_present() {
        if let Some(shell) = discover_headless_shell() {
            assert!(shell.path.is_file());
            assert!(
                shell.path.to_string_lossy().contains("headless-shell")
                    || shell.path.to_string_lossy().contains("headless_shell")
            );
        }
    }

    #[test]
    fn playwright_cache_parses_revision() {
        for c in playwright_candidates() {
            assert_eq!(c.source, DiscoverySource::PlaywrightCache);
            assert!(c.version.as_deref().unwrap().starts_with("playwright-rev-"));
        }
    }
}
