//! [`Browser`]: owns one Chromium process shared by many sessions.
//!
//! Each session gets its own isolated profile and its own browser process.
//! Process-per-session is deliberate: Chromium's site isolation already
//! assumes multiple renderers, and a crashed or compromised session must not
//! be able to reach another agent's cookies. The manager bounds how many
//! processes may run concurrently and can suspend idle ones.

use jx_core::OptimizationConfig;
use jx_core::{BrowserMode, JxResult, LaunchOptions, SessionId, SessionInfo};
use jx_network::policy::NavigationPolicy;
use jx_permission::guard::Operation;
use jx_platform::chromium::ChromiumBinary;
use jx_platform::PlatformPaths;
use jx_resource::controller::AdaptiveController;
use std::collections::BTreeMap;
use std::path::PathBuf;
use std::time::Duration;

use crate::session::{Session, SessionOptions};

/// Launch options plus host settings.
#[derive(Debug, Clone)]
pub struct BrowserHandle {
    pub binary: ChromiumBinary,
    pub paths: PlatformPaths,
    pub no_sandbox: bool,
    pub optimization: OptimizationConfig,
    pub policy: NavigationPolicy,
    pub navigation_timeout: Duration,
    pub action_timeout: Duration,
    pub default_mode: BrowserMode,
}

/// The browser manager: a registry of isolated sessions.
#[derive(Debug)]
pub struct Browser {
    pub handle: BrowserHandle,
    pub sessions: BTreeMap<SessionId, Session>,
    pub controller: AdaptiveController,
}

impl Browser {
    /// Create the manager and its data directories (no process yet).
    pub fn new(handle: BrowserHandle) -> JxResult<Self> {
        handle.paths.ensure()?;
        let controller = AdaptiveController::new(handle.optimization.clone());
        Ok(Self {
            handle,
            sessions: BTreeMap::new(),
            controller,
        })
    }

    /// Launch options to handle conversion.
    pub fn handle_from_launch(
        opts: &LaunchOptions,
        binary: ChromiumBinary,
        paths: PlatformPaths,
        optimization: OptimizationConfig,
        policy: NavigationPolicy,
    ) -> BrowserHandle {
        BrowserHandle {
            binary,
            paths,
            no_sandbox: opts.no_sandbox,
            optimization,
            policy,
            navigation_timeout: Duration::from_secs(30),
            action_timeout: Duration::from_secs(10),
            default_mode: opts.mode,
        }
    }

    /// Open a new session for `owner`. Enforces the concurrency cap.
    pub fn new_session(&mut self, owner: &str) -> JxResult<&mut Session> {
        if !self.controller.can_open_session(self.sessions.len()) {
            return Err(jx_core::JxError::new(
                jx_core::ErrorKind::ResourceExhausted,
                format!(
                    "max_concurrent_sessions ({}) reached; close or suspend a session first",
                    self.handle.optimization.max_concurrent_sessions
                ),
            ));
        }
        let id = SessionId::new();
        let profile = self.handle.paths.profiles.join(id.as_str());
        let mut opts = SessionOptions::new(owner, self.handle.binary.path.clone(), profile);
        opts.mode = self.handle.default_mode;
        opts.no_sandbox = self.handle.no_sandbox;
        opts.navigation_timeout = self.handle.navigation_timeout;
        opts.action_timeout = self.handle.action_timeout;
        opts.policy = self.handle.policy.clone();
        let session = Session::open(opts)?;
        let id = session.id.clone();
        self.sessions.insert(id.clone(), session);
        Ok(self.sessions.get_mut(&id).expect("just inserted"))
    }

    /// Fetch a session, authorizing `agent` for `op`.
    pub fn get(&mut self, id: &SessionId, agent: &str, op: Operation) -> JxResult<&mut Session> {
        let session = self
            .sessions
            .get(id)
            .ok_or_else(|| jx_core::JxError::not_found(format!("no session {id}")))?;
        let owner = session.owner.clone();
        let grant = session.grant.clone();
        let guard = session.guard.clone();
        let req = jx_permission::AccessRequest {
            agent,
            session_owner: &owner,
            op,
        };
        guard.authorize(&req, &grant, id.as_str())?;
        let session = self.sessions.get_mut(id).expect("checked above");
        session.touch();
        Ok(session)
    }

    /// Read-only listing of all sessions.
    pub fn list(&mut self) -> Vec<SessionInfo> {
        self.sessions.values_mut().map(|s| s.info()).collect()
    }

    /// Close a session and its browser process.
    pub fn close_session(&mut self, id: &SessionId, grace: Duration) -> JxResult<()> {
        let mut session = self
            .sessions
            .remove(id)
            .ok_or_else(|| jx_core::JxError::not_found(format!("no session {id}")))?;
        let result = session.close(grace);
        let _ = std::fs::remove_dir_all(self.handle.paths.profiles.join(id.as_str()));
        result
    }

    /// Run the resource controller over all sessions and apply its plan.
    /// Returns (session id, recommendation) pairs that were acted on.
    pub fn optimize(&mut self) -> Vec<(SessionId, jx_resource::Recommendation)> {
        let ids: Vec<SessionId> = self.sessions.keys().cloned().collect();
        let usages: Vec<jx_resource::SessionUsage> =
            ids.iter().map(|id| self.sessions[id].usage()).collect();
        let plan = self.controller.plan(&usages);
        let mut acted = Vec::new();
        for (id, rec) in ids.into_iter().zip(plan) {
            if rec != jx_resource::Recommendation::Keep {
                if let Some(s) = self.sessions.get_mut(&id) {
                    let _ = s.apply_recommendation(rec);
                    acted.push((id, rec));
                }
            }
        }
        acted
    }

    /// Shut every browser down.
    pub fn shutdown(&mut self) {
        let ids: Vec<SessionId> = self.sessions.keys().cloned().collect();
        for id in ids {
            let _ = self.close_session(&id, Duration::from_secs(5));
        }
    }
}

impl Drop for Browser {
    fn drop(&mut self) {
        self.shutdown();
    }
}

/// Default data directory for this host.
pub fn default_paths() -> PlatformPaths {
    PlatformPaths::new(jx_platform::data_dir())
}

/// Convenience used by the CLI: a data dir override.
pub fn paths_at(root: PathBuf) -> PlatformPaths {
    PlatformPaths::new(root)
}
