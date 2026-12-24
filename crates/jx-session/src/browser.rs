//! [`Browser`]: the session manager.
//!
//! Each session gets its own isolated profile and its own browser process.
//! Process-per-session is deliberate: Chromium's site isolation already
//! assumes multiple renderers, and a crashed or compromised session must not
//! be able to reach another agent's cookies. The manager bounds how many
//! processes may run concurrently and can suspend idle ones.
//!
//! The manager is internally synchronized and every method takes `&self`:
//! sessions live behind per-session locks, so operations on different
//! sessions — including spawning new ones, which takes ~100-300 ms of
//! Chromium startup — run truly in parallel instead of serializing behind
//! one manager-wide lock. Only operations on the *same* session serialize,
//! which is what CDP on one connection requires anyway.

use jx_core::OptimizationConfig;
use jx_core::{BrowserMode, JxResult, LaunchOptions, Permission, SessionId, SessionInfo};
use jx_network::policy::NavigationPolicy;
use jx_permission::guard::Operation;
use jx_platform::chromium::ChromiumBinary;
use jx_platform::PlatformPaths;
use jx_resource::controller::AdaptiveController;
use std::collections::BTreeMap;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use crate::session::{Session, SessionOptions};

/// A handle to one session. Lock it to operate on the session; other
/// sessions stay usable meanwhile.
///
/// Do not hold the lock while calling manager methods (`list`, `optimize`,
/// `close_session`, `shutdown`, `get` for the same session): they need the
/// same lock and would wait on you. `close_session`/`shutdown` bound that
/// wait and give up rather than deadlocking forever.
pub type SessionHandle = Arc<Mutex<Session>>;

/// Lock a session, giving up after `timeout` instead of blocking forever
/// (e.g. when the calling thread itself holds the lock).
fn lock_with_timeout(
    handle: &SessionHandle,
    timeout: Duration,
) -> Option<std::sync::MutexGuard<'_, Session>> {
    let deadline = std::time::Instant::now() + timeout;
    loop {
        match handle.try_lock() {
            Ok(guard) => return Some(guard),
            Err(std::sync::TryLockError::Poisoned(e)) => return Some(e.into_inner()),
            Err(std::sync::TryLockError::WouldBlock) => {
                if std::time::Instant::now() >= deadline {
                    return None;
                }
                std::thread::sleep(Duration::from_millis(10));
            }
        }
    }
}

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
    /// Pre-resolved headless-shell path for lightweight sessions. `None`
    /// resolves once when the manager is created.
    pub headless_shell: Option<PathBuf>,
    /// Extra Chromium command-line arguments from configuration.
    pub extra_args: Vec<String>,
}

/// Pre-spawned spare sessions (see `OptimizationConfig::warm_pool_size`).
/// A warm session has never navigated and owns a fresh profile, so checking
/// one out preserves the same isolation as a cold spawn; it only skips the
/// Chromium startup wait. The pool refills in the background after checkout.
#[derive(Default)]
struct WarmPool {
    ready: Vec<SessionHandle>,
    /// A refill thread is running. Refills spawn one session at a time with
    /// a gap: spawning a whole pool at once is a CPU/memory storm that
    /// slows the very burst the pool just served (measured: 9 parallel
    /// refills tripled a 10-session navigation burst).
    refilling: bool,
    closed: bool,
}

#[derive(Default)]
struct Registry {
    sessions: BTreeMap<SessionId, SessionHandle>,
    /// Sessions currently spawning; counted against the concurrency cap so
    /// parallel launches cannot overshoot it.
    pending: usize,
}

/// The browser manager: a registry of isolated sessions.
pub struct Browser {
    pub handle: BrowserHandle,
    registry: Mutex<Registry>,
    warm: Arc<Mutex<WarmPool>>,
    pub controller: AdaptiveController,
}

impl std::fmt::Debug for Browser {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Browser")
            .field("sessions", &self.session_count())
            .finish_non_exhaustive()
    }
}

impl Browser {
    /// Create the manager and its data directories (no process yet).
    pub fn new(mut handle: BrowserHandle) -> JxResult<Self> {
        handle.paths.ensure()?;
        // Resolve the headless shell once here rather than stat-ing the
        // filesystem (env, JX_BROWSER_HOME, Playwright cache, PATH) on
        // every session spawn.
        if handle.headless_shell.is_none() {
            handle.headless_shell = jx_platform::discover_headless_shell().map(|b| b.path);
        }
        let controller = AdaptiveController::new(handle.optimization.clone());
        let browser = Self {
            handle,
            registry: Mutex::new(Registry::default()),
            warm: Arc::new(Mutex::new(WarmPool::default())),
            controller,
        };
        browser.ensure_warm_pool();
        Ok(browser)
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
            headless_shell: None,
            extra_args: Vec::new(),
        }
    }

    /// Number of live sessions (excluding ones still spawning).
    pub fn session_count(&self) -> usize {
        self.registry.lock().unwrap().sessions.len()
    }

    /// Sessions currently pre-spawned and ready for instant checkout.
    pub fn warm_count(&self) -> usize {
        self.warm.lock().unwrap().ready.len()
    }

    /// Top the warm pool up to `warm_pool_size` from one background thread,
    /// spawning sequentially with a gap between browsers so refills do not
    /// contend with live work. Non-blocking; a no-op when the pool is
    /// disabled, full, already refilling, or shut down.
    fn ensure_warm_pool(&self) {
        let target = self.handle.optimization.warm_pool_size;
        if target == 0 {
            return;
        }
        {
            let mut warm = self.warm.lock().unwrap();
            if warm.closed || warm.refilling || warm.ready.len() >= target {
                return;
            }
            warm.refilling = true;
        }
        let handle = self.handle.clone();
        let warm = Arc::clone(&self.warm);
        std::thread::spawn(move || loop {
            {
                let mut pool = warm.lock().unwrap();
                if pool.closed || pool.ready.len() >= target {
                    pool.refilling = false;
                    return;
                }
            }
            let id = SessionId::new();
            let profile = handle.paths.profiles.join(id.as_str());
            let mut opts = SessionOptions::new("warm-pool", handle.binary.path.clone(), profile);
            opts.id = id.clone();
            opts.mode = handle.default_mode;
            opts.no_sandbox = handle.no_sandbox;
            opts.navigation_timeout = handle.navigation_timeout;
            opts.action_timeout = handle.action_timeout;
            opts.policy = handle.policy.clone();
            opts.headless_shell = handle.headless_shell.clone();
            opts.extra_args = handle.extra_args.clone();
            let spawned = Session::open(opts);
            let mut pool = warm.lock().unwrap();
            match spawned {
                Ok(session) if !pool.closed => {
                    pool.ready.push(Arc::new(Mutex::new(session)));
                }
                Ok(mut session) => {
                    pool.refilling = false;
                    drop(pool);
                    let _ = session.close(Duration::from_secs(5));
                    let _ = std::fs::remove_dir_all(handle.paths.profiles.join(id.as_str()));
                    return;
                }
                Err(_) => {
                    // A failed warm spawn is not fatal: the next
                    // new_session retries the refill, and a cold spawn
                    // surfaces the real error to the caller. Back off so a
                    // broken browser install is not spawn-looped.
                    pool.refilling = false;
                    return;
                }
            }
            drop(pool);
            std::thread::sleep(Duration::from_millis(250));
        });
    }

    /// Take a ready warm session for `mode`, discarding any that died while
    /// idle. Only the manager's default mode is pooled.
    fn checkout_warm(&self, mode: BrowserMode) -> Option<SessionHandle> {
        if mode != self.handle.default_mode || self.handle.optimization.warm_pool_size == 0 {
            return None;
        }
        loop {
            let handle = self.warm.lock().unwrap().ready.pop()?;
            let alive = handle.lock().unwrap().process.is_alive();
            if alive {
                return Some(handle);
            }
            let id = handle.lock().unwrap().id.clone();
            let _ = handle.lock().unwrap().close(Duration::from_secs(1));
            let _ = std::fs::remove_dir_all(self.handle.paths.profiles.join(id.as_str()));
        }
    }

    /// Ids of all live sessions.
    pub fn session_ids(&self) -> Vec<SessionId> {
        self.registry
            .lock()
            .unwrap()
            .sessions
            .keys()
            .cloned()
            .collect()
    }

    /// The handle for a session without authorization or activity touch.
    /// For embedders that manage their own access control; agent-facing
    /// surfaces should use [`Browser::get`].
    pub fn handle_of(&self, id: &SessionId) -> Option<SessionHandle> {
        self.registry.lock().unwrap().sessions.get(id).cloned()
    }

    /// Owner of a session, if it exists. Cheap: no page round trips.
    pub fn owner_of(&self, id: &SessionId) -> Option<String> {
        let handle = self.handle_of(id)?;
        let owner = handle.lock().unwrap().owner.clone();
        Some(owner)
    }

    /// Open a new session for `owner` with the manager's default mode and
    /// the default INTERACT permission. Enforces the concurrency cap.
    pub fn new_session(&self, owner: &str) -> JxResult<SessionHandle> {
        self.new_session_with(owner, self.handle.default_mode, Permission::Interact)
    }

    /// Open a new session with an explicit mode and permission. The mode is
    /// applied to the spawn itself (lightweight picks the headless shell,
    /// full/headed the full browser), not relabelled afterwards.
    ///
    /// Spawning happens outside the registry lock, so any number of
    /// sessions can start in parallel; the cap counts in-flight spawns.
    pub fn new_session_with(
        &self,
        owner: &str,
        mode: BrowserMode,
        permission: Permission,
    ) -> JxResult<SessionHandle> {
        self.ensure_warm_pool();
        {
            let registry = self.registry.lock().unwrap();
            let live = registry.sessions.len() + registry.pending;
            if !self.controller.can_open_session(live) {
                return Err(jx_core::JxError::new(
                    jx_core::ErrorKind::ResourceExhausted,
                    format!(
                        "max_concurrent_sessions ({}) reached; close or suspend a session first",
                        self.handle.optimization.max_concurrent_sessions
                    ),
                ));
            }
        }
        // Warm checkout: reassign ownership on the never-navigated session
        // and register it. Its profile is fresh, so isolation is identical
        // to a cold spawn; only the startup wait is gone.
        if let Some(handle) = self.checkout_warm(mode) {
            let id = {
                let mut session = handle.lock().unwrap();
                session.owner = owner.to_string();
                session.grant = jx_permission::AgentGrant::new(owner, permission);
                session.created_at = std::time::Instant::now();
                session.touch();
                session.id.clone()
            };
            let mut registry = self.registry.lock().unwrap();
            // Another thread may have taken the last slot while we checked
            // out; if so, put the session back and fall through to the cap
            // error a cold spawn would have produced.
            if self
                .controller
                .can_open_session(registry.sessions.len() + registry.pending)
            {
                registry.sessions.insert(id, Arc::clone(&handle));
                drop(registry);
                self.ensure_warm_pool();
                return Ok(handle);
            }
            drop(registry);
            self.warm.lock().unwrap().ready.push(handle);
            return Err(jx_core::JxError::new(
                jx_core::ErrorKind::ResourceExhausted,
                format!(
                    "max_concurrent_sessions ({}) reached; close or suspend a session first",
                    self.handle.optimization.max_concurrent_sessions
                ),
            ));
        }
        let id = SessionId::new();
        {
            let mut registry = self.registry.lock().unwrap();
            let live = registry.sessions.len() + registry.pending;
            if !self.controller.can_open_session(live) {
                return Err(jx_core::JxError::new(
                    jx_core::ErrorKind::ResourceExhausted,
                    format!(
                        "max_concurrent_sessions ({}) reached; close or suspend a session first",
                        self.handle.optimization.max_concurrent_sessions
                    ),
                ));
            }
            registry.pending += 1;
        }
        let profile = self.handle.paths.profiles.join(id.as_str());
        let mut opts = SessionOptions::new(owner, self.handle.binary.path.clone(), profile);
        opts.id = id.clone();
        opts.mode = mode;
        opts.permission = permission;
        opts.no_sandbox = self.handle.no_sandbox;
        opts.navigation_timeout = self.handle.navigation_timeout;
        opts.action_timeout = self.handle.action_timeout;
        opts.policy = self.handle.policy.clone();
        opts.headless_shell = self.handle.headless_shell.clone();
        opts.extra_args = self.handle.extra_args.clone();

        let spawned = Session::open(opts);
        let mut registry = self.registry.lock().unwrap();
        registry.pending -= 1;
        let session = spawned?;
        let handle: SessionHandle = Arc::new(Mutex::new(session));
        registry.sessions.insert(id, Arc::clone(&handle));
        Ok(handle)
    }

    /// Fetch a session, authorizing `agent` for `op`.
    pub fn get(&self, id: &SessionId, agent: &str, op: Operation) -> JxResult<SessionHandle> {
        let handle = self
            .handle_of(id)
            .ok_or_else(|| jx_core::JxError::not_found(format!("no session {id}")))?;
        {
            let mut session = handle.lock().unwrap();
            let owner = session.owner.clone();
            let grant = session.grant.clone();
            let guard = session.guard.clone();
            let req = jx_permission::AccessRequest {
                agent,
                session_owner: &owner,
                op,
            };
            guard.authorize(&req, &grant, id.as_str())?;
            session.touch();
        }
        Ok(handle)
    }

    /// Read-only listing of all sessions. Per-session info (a page round
    /// trip per tab) is gathered in parallel across sessions.
    pub fn list(&self) -> Vec<SessionInfo> {
        let handles: Vec<SessionHandle> = self
            .registry
            .lock()
            .unwrap()
            .sessions
            .values()
            .cloned()
            .collect();
        std::thread::scope(|scope| {
            let joins: Vec<_> = handles
                .iter()
                .map(|h| scope.spawn(move || h.lock().unwrap().info()))
                .collect();
            joins
                .into_iter()
                .map(|j| j.join().expect("session info thread"))
                .collect()
        })
    }

    /// Usage snapshot for every session, for the resource controller.
    pub fn usages(&self) -> Vec<jx_resource::SessionUsage> {
        self.registry
            .lock()
            .unwrap()
            .sessions
            .values()
            .map(|h| h.lock().unwrap().usage())
            .collect()
    }

    /// Close a session and its browser process.
    pub fn close_session(&self, id: &SessionId, grace: Duration) -> JxResult<()> {
        let handle = self
            .registry
            .lock()
            .unwrap()
            .sessions
            .remove(id)
            .ok_or_else(|| jx_core::JxError::not_found(format!("no session {id}")))?;
        let result = match lock_with_timeout(&handle, grace + Duration::from_secs(5)) {
            Some(mut session) => session.close(grace),
            None => Err(jx_core::JxError::new(
                jx_core::ErrorKind::Timeout,
                format!("session {id} is busy; close timed out waiting for its lock"),
            )),
        };
        if result.is_ok() {
            let _ = std::fs::remove_dir_all(self.handle.paths.profiles.join(id.as_str()));
        }
        result
    }

    /// Run the resource controller over all sessions and apply its plan.
    /// Returns (session id, recommendation) pairs that were acted on.
    pub fn optimize(&self) -> Vec<(SessionId, jx_resource::Recommendation)> {
        let entries: Vec<(SessionId, SessionHandle)> = self
            .registry
            .lock()
            .unwrap()
            .sessions
            .iter()
            .map(|(id, h)| (id.clone(), Arc::clone(h)))
            .collect();
        let usages: Vec<jx_resource::SessionUsage> = entries
            .iter()
            .map(|(_, h)| h.lock().unwrap().usage())
            .collect();
        let plan = self.controller.plan(&usages);
        let mut acted = Vec::new();
        for ((id, handle), rec) in entries.into_iter().zip(plan) {
            match rec {
                jx_resource::Recommendation::Keep => {}
                jx_resource::Recommendation::Suspend => {
                    if handle.lock().unwrap().suspend().is_ok() {
                        acted.push((id, rec));
                    }
                }
                jx_resource::Recommendation::Close => {
                    if self.close_session(&id, Duration::from_secs(5)).is_ok() {
                        acted.push((id, rec));
                    }
                }
            }
        }
        acted
    }

    /// Shut every browser down, in parallel: each Chromium gets its grace
    /// period concurrently instead of one after another.
    pub fn shutdown(&self) {
        // Stop the pool refilling and take its sessions for closing too;
        // spawns still in flight see `closed` and reap themselves.
        let warm_ready: Vec<SessionHandle> = {
            let mut warm = self.warm.lock().unwrap();
            warm.closed = true;
            std::mem::take(&mut warm.ready)
        };
        let mut entries: Vec<(SessionId, SessionHandle)> = {
            let mut registry = self.registry.lock().unwrap();
            std::mem::take(&mut registry.sessions).into_iter().collect()
        };
        for handle in warm_ready {
            let id = handle.lock().unwrap().id.clone();
            entries.push((id, handle));
        }
        if entries.is_empty() {
            return;
        }
        std::thread::scope(|scope| {
            for (id, handle) in &entries {
                let profiles = &self.handle.paths.profiles;
                scope.spawn(move || {
                    // Bounded lock wait: shutdown must not deadlock behind a
                    // caller that holds the session lock. If it times out,
                    // the process is still reaped when the last handle drops
                    // (BrowserProcess::drop).
                    if let Some(mut session) = lock_with_timeout(handle, Duration::from_secs(10)) {
                        let _ = session.close(Duration::from_secs(5));
                        let _ = std::fs::remove_dir_all(profiles.join(id.as_str()));
                    }
                });
            }
        });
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
