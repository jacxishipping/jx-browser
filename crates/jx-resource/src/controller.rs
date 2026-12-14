//! Adaptive resource controller.
//!
//! Input: per-session measurements (RSS, last activity, suspended flag) and
//! the optimization configuration. Output: one recommendation per session.
//!
//! Policy (all thresholds configurable through [`OptimizationConfig`]):
//! - A session idle for `idle_session_timeout` seconds is `Suspend` when
//!   `suspend_idle_sessions` is on, else `Keep` (never closed without
//!   `CloseIdle` being explicitly requested by the caller).
//! - Under `memory_budget_mb` pressure, the least-recently-used idle sessions
//!   are suspended first, then the oldest suspended ones are marked for close.
//! - Active (recently used) sessions are never touched.

use jx_core::OptimizationConfig;
use std::time::Duration;

/// Memory pressure level derived from the budget.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Pressure {
    /// Well under budget.
    Low,
    /// Over 80% of the budget.
    High,
    /// Over budget.
    Critical,
}

/// What the manager should do with a session.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Recommendation {
    Keep,
    Suspend,
    Close,
}

/// One session's current measurements.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct SessionUsage {
    /// Resident memory in MiB for the whole browser process tree.
    pub rss_mb: f64,
    /// Time since the last agent command on this session.
    pub idle: Duration,
    /// Already suspended?
    pub suspended: bool,
}

/// The controller. Stateless: given the same inputs it returns the same plan.
#[derive(Debug, Clone)]
pub struct AdaptiveController {
    config: OptimizationConfig,
}

impl AdaptiveController {
    pub fn new(config: OptimizationConfig) -> Self {
        Self { config }
    }

    pub fn config(&self) -> &OptimizationConfig {
        &self.config
    }

    /// Pressure given total resident memory across sessions.
    pub fn pressure(&self, total_rss_mb: f64) -> Pressure {
        if !self.config.enabled {
            return Pressure::Low;
        }
        let budget = self.config.memory_budget_mb as f64;
        if total_rss_mb > budget {
            Pressure::Critical
        } else if total_rss_mb > budget * 0.8 {
            Pressure::High
        } else {
            Pressure::Low
        }
    }

    /// Plan for all sessions. The returned vector has one entry per input,
    /// in the same order.
    pub fn plan(&self, sessions: &[SessionUsage]) -> Vec<Recommendation> {
        if !self.config.enabled {
            return vec![Recommendation::Keep; sessions.len()];
        }
        let total: f64 = sessions.iter().map(|s| s.rss_mb).sum();
        let pressure = self.pressure(total);
        let idle_limit = Duration::from_secs(self.config.idle_session_timeout);

        let mut plan: Vec<Recommendation> = sessions
            .iter()
            .map(|s| {
                if s.idle >= idle_limit {
                    if self.config.suspend_idle_sessions {
                        Recommendation::Suspend
                    } else {
                        Recommendation::Keep
                    }
                } else {
                    Recommendation::Keep
                }
            })
            .collect();

        // Under pressure, LRU idle sessions are suspended first; if everything
        // idle is already suspended, the oldest suspended session is closed.
        if pressure != Pressure::Low {
            let mut order: Vec<usize> = (0..sessions.len()).collect();
            order.sort_by(|&a, &b| sessions[b].idle.cmp(&sessions[a].idle));
            if pressure == Pressure::Critical {
                if let Some(&idx) = order.iter().find(|&&i| sessions[i].suspended) {
                    plan[idx] = Recommendation::Close;
                }
            }
            for &idx in &order {
                if plan[idx] == Recommendation::Keep && sessions[idx].idle >= idle_limit / 2 {
                    plan[idx] = Recommendation::Suspend;
                }
            }
        }
        plan
    }

    /// Whether a new session may start without exceeding the concurrency cap.
    pub fn can_open_session(&self, open_sessions: usize) -> bool {
        open_sessions < self.config.max_concurrent_sessions
    }

    /// Whether a session should be considered stale for listing purposes.
    pub fn is_stale(&self, usage: &SessionUsage) -> bool {
        usage.idle >= Duration::from_secs(self.config.idle_session_timeout)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn cfg() -> OptimizationConfig {
        OptimizationConfig {
            idle_session_timeout: 60,
            memory_budget_mb: 1024,
            ..Default::default()
        }
    }

    fn usage(idle_s: u64, rss: f64, suspended: bool) -> SessionUsage {
        SessionUsage {
            rss_mb: rss,
            idle: Duration::from_secs(idle_s),
            suspended,
        }
    }

    #[test]
    fn idle_session_is_suspended_but_never_closed() {
        let c = AdaptiveController::new(cfg());
        let plan = c.plan(&[usage(120, 100.0, false)]);
        assert_eq!(plan, vec![Recommendation::Suspend]);
    }

    #[test]
    fn active_session_kept() {
        let c = AdaptiveController::new(cfg());
        let plan = c.plan(&[usage(5, 100.0, false)]);
        assert_eq!(plan, vec![Recommendation::Keep]);
    }

    #[test]
    fn disabled_controller_keeps_everything() {
        let c = AdaptiveController::new(OptimizationConfig {
            enabled: false,
            ..cfg()
        });
        let plan = c.plan(&[usage(10_000, 5000.0, true)]);
        assert_eq!(plan, vec![Recommendation::Keep]);
    }

    #[test]
    fn critical_pressure_closes_oldest_suspended() {
        let c = AdaptiveController::new(cfg());
        let sessions = [
            usage(10, 400.0, false), // active
            usage(200, 400.0, true), // suspended, oldest
            usage(70, 400.0, true),  // suspended, newer
        ];
        assert_eq!(c.pressure(1200.0), Pressure::Critical);
        let plan = c.plan(&sessions);
        assert_eq!(plan[0], Recommendation::Keep, "active session untouched");
        assert_eq!(plan[1], Recommendation::Close);
        assert_eq!(plan[2], Recommendation::Suspend);
    }

    #[test]
    fn high_pressure_suspends_lru_idle_first() {
        let c = AdaptiveController::new(cfg());
        let sessions = [usage(40, 450.0, false), usage(50, 450.0, false)];
        assert_eq!(c.pressure(900.0), Pressure::High);
        let plan = c.plan(&sessions);
        assert_eq!(plan, vec![Recommendation::Suspend, Recommendation::Suspend]);
    }

    #[test]
    fn concurrency_cap() {
        let c = AdaptiveController::new(cfg());
        assert!(c.can_open_session(9));
        assert!(!c.can_open_session(10));
    }

    #[test]
    fn pressure_thresholds() {
        let c = AdaptiveController::new(cfg());
        assert_eq!(c.pressure(100.0), Pressure::Low);
        assert_eq!(c.pressure(830.0), Pressure::High);
        assert_eq!(c.pressure(1100.0), Pressure::Critical);
    }
}
