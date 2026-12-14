//! Resource optimization engine.
//!
//! Tracks per-session usage against the configured budget, detects idle
//! sessions, and recommends actions (keep, suspend, close). It never kills
//! anything itself: the session manager executes its recommendations, so the
//! policy is testable in isolation.

pub mod controller;

pub use controller::{AdaptiveController, Pressure, Recommendation, SessionUsage};
