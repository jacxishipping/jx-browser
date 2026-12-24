//! Minimal structured logging to stderr.
//!
//! The engine has no async runtime and deliberately few dependencies, so
//! logging is a level filter plus one line per event:
//!
//! ```text
//! 2026-12-24T10:15:30Z INFO  jx-api listening on http://127.0.0.1:8080 (auth: bearer credential)
//! ```
//!
//! Level comes from `JX_LOG` (`error`, `warn`, `info`, `debug`; default
//! `info`). Output always goes to stderr: stdout is the MCP protocol
//! channel and must stay pure. Timestamps are UTC, computed without a date
//! library.

use std::sync::OnceLock;
use std::time::{SystemTime, UNIX_EPOCH};

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum Level {
    Error = 1,
    Warn = 2,
    Info = 3,
    Debug = 4,
}

impl Level {
    fn as_str(self) -> &'static str {
        match self {
            Level::Error => "ERROR",
            Level::Warn => "WARN",
            Level::Info => "INFO",
            Level::Debug => "DEBUG",
        }
    }

    fn parse(s: &str) -> Option<Self> {
        match s.trim().to_ascii_lowercase().as_str() {
            "error" => Some(Level::Error),
            "warn" | "warning" => Some(Level::Warn),
            "info" => Some(Level::Info),
            "debug" | "trace" => Some(Level::Debug),
            "off" | "none" => None,
            _ => Some(Level::Info),
        }
    }
}

fn configured_level() -> Option<Level> {
    static LEVEL: OnceLock<Option<Level>> = OnceLock::new();
    *LEVEL.get_or_init(|| match std::env::var("JX_LOG") {
        Ok(v) => Level::parse(&v),
        Err(_) => Some(Level::Info),
    })
}

/// Whether a message at `level` would be emitted.
pub fn enabled(level: Level) -> bool {
    configured_level().is_some_and(|max| level <= max)
}

/// Emit one log line. `target` is the subsystem (`jx-api`, `jx-mcp`,
/// `jx-session`, ...). Never pass secrets: log lines are operator-visible
/// and may be shipped to aggregators.
pub fn log(level: Level, target: &str, message: &str) {
    if !enabled(level) {
        return;
    }
    eprintln!("{} {:5} {target} {message}", timestamp(), level.as_str());
}

pub fn error(target: &str, message: &str) {
    log(Level::Error, target, message);
}

pub fn warn(target: &str, message: &str) {
    log(Level::Warn, target, message);
}

pub fn info(target: &str, message: &str) {
    log(Level::Info, target, message);
}

pub fn debug(target: &str, message: &str) {
    log(Level::Debug, target, message);
}

/// UTC timestamp `YYYY-MM-DDTHH:MM:SSZ` for the current time.
fn timestamp() -> String {
    let secs = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0);
    format_timestamp(secs)
}

/// Civil-date conversion (Howard Hinnant's algorithm), no date dependency.
fn format_timestamp(secs: i64) -> String {
    let days = secs.div_euclid(86_400);
    let tod = secs.rem_euclid(86_400);
    let (hh, mm, ss) = (tod / 3600, (tod % 3600) / 60, tod % 60);
    // Days since 1970-01-01 -> (year, month, day).
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097);
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let y = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let y = if m <= 2 { y + 1 } else { y };
    format!("{y:04}-{m:02}-{d:02}T{hh:02}:{mm:02}:{ss:02}Z")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn timestamp_known_values() {
        assert_eq!(format_timestamp(0), "1970-01-01T00:00:00Z");
        assert_eq!(format_timestamp(1_700_000_000), "2023-11-14T22:13:20Z");
        // Leap day.
        assert_eq!(format_timestamp(1_709_164_800), "2024-02-29T00:00:00Z");
        assert_eq!(format_timestamp(1_798_000_000), "2026-12-23T04:26:40Z");
    }

    #[test]
    fn level_parsing() {
        assert_eq!(Level::parse("debug"), Some(Level::Debug));
        assert_eq!(Level::parse("WARN"), Some(Level::Warn));
        assert_eq!(Level::parse("off"), None);
        assert_eq!(Level::parse("nonsense"), Some(Level::Info));
    }
}
