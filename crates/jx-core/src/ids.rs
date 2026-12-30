//! Short, URL-safe identifiers for sessions and tabs.
//!
//! Ids are `prefix_` + 16 hex chars derived from a timestamp, process id and a
//! monotonic counter. They are unique per machine without pulling in a random
//! number dependency; they are not secrets and must never be used as
//! authentication tokens.

use serde::{Deserialize, Serialize};
use std::fmt;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

static COUNTER: AtomicU64 = AtomicU64::new(0);

fn make(prefix: &str) -> String {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_nanos() as u64)
        .unwrap_or(0);
    let n = COUNTER.fetch_add(1, Ordering::Relaxed);
    let pid = std::process::id() as u64;
    // Mix the fields. The constant is the 64-bit golden-ratio odd multiplier.
    let mut x = nanos ^ (pid << 32) ^ n.wrapping_mul(0x9E37_79B9_7F4A_7C15);
    x ^= x >> 33;
    x = x.wrapping_mul(0xFF51_AFD7_ED55_8CCD);
    x ^= x >> 33;
    format!("{prefix}_{x:016x}")
}

macro_rules! id_type {
    ($name:ident, $prefix:literal) => {
        /// Opaque identifier. Serializes as a plain string.
        #[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
        #[serde(transparent)]
        pub struct $name(String);

        impl $name {
            /// Generate a fresh id.
            pub fn new() -> Self {
                Self(make($prefix))
            }

            /// Wrap an id that was received from elsewhere (e.g. an API call).
            /// Rejects empty ids and ids with control characters.
            pub fn parse(value: impl Into<String>) -> Option<Self> {
                let v = value.into();
                if v.is_empty() || v.len() > 128 || v.chars().any(|c| c.is_control()) {
                    return None;
                }
                Some(Self(v))
            }

            pub fn as_str(&self) -> &str {
                &self.0
            }
        }

        impl Default for $name {
            fn default() -> Self {
                Self::new()
            }
        }

        impl fmt::Display for $name {
            fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                f.write_str(&self.0)
            }
        }
    };
}

id_type!(SessionId, "ses");
id_type!(TabId, "tab");
id_type!(CheckpointId, "chk");
id_type!(WatchId, "watch");

/// Generates ids; kept as a type so tests can swap it later.
#[derive(Debug, Default, Clone)]
pub struct IdGen;

impl IdGen {
    pub fn session(&self) -> SessionId {
        SessionId::new()
    }

    pub fn tab(&self) -> TabId {
        TabId::new()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ids_are_unique_and_prefixed() {
        let a = SessionId::new();
        let b = SessionId::new();
        assert_ne!(a, b);
        assert!(a.as_str().starts_with("ses_"));
        assert_eq!(a.as_str().len(), 20);
    }

    #[test]
    fn parse_rejects_garbage() {
        assert!(SessionId::parse("").is_none());
        assert!(SessionId::parse("abc\ndef").is_none());
        assert!(SessionId::parse("ses_0123").is_some());
    }
}
