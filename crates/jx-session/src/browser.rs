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
use jx_core::{
    BrowserMode, CdpTransport, JxResult, LaunchOptions, Permission, SessionId, SessionInfo,
    SessionUsage, UsageQuota,
};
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

/// Lock, recovering from poisoning: a panic while holding a lock must not
/// brick the session/manager for every later call. The guarded state
/// (registry map, session fields) is plain data with no invariant a panic
/// mid-operation can leave torn beyond what the next operation tolerates.
pub(crate) fn lock<T>(m: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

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
    /// CDP transport for every spawned Chromium (`tcp` default, or
    /// `pipe` for `--remote-debugging-pipe` with no TCP listener).
    pub transport: CdpTransport,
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

/// One shared Chromium process hosting context-mode sessions.
struct SharedBrowser {
    process: Arc<Mutex<jx_process::BrowserProcess>>,
    mode: BrowserMode,
    contexts: usize,
    profile_dir: PathBuf,
}

/// Max contexts per shared process before another is spawned.
const MAX_CONTEXTS_PER_PROCESS: usize = 20;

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
    registry: Arc<Mutex<Registry>>,
    warm: Arc<Mutex<WarmPool>>,
    shared: Arc<Mutex<Vec<SharedBrowser>>>,
    pub controller: AdaptiveController,
    closed: Arc<std::sync::atomic::AtomicBool>,
    /// Global per-session usage quota (config); scoped-token quotas
    /// intersect with it at session creation.
    default_quota: Arc<Mutex<UsageQuota>>,
    /// Content-free audit trail shared by REST and MCP surfaces.
    audit: Arc<jx_core::AuditLog>,
    /// Live auth/hardening state (tokens, rate limits, trusted
    /// proxies) shared by REST and MCP; reloadable without restart.
    live_auth: Arc<jx_core::LiveAuth>,
    /// Operator watch config (webhook allowlist/signing), shared
    /// across clones and updated on live config reload. A watch
    /// snapshots it at start; reload affects new watches.
    watch_config: Arc<Mutex<jx_core::WatchConfig>>,
}

/// Cloning shares the session registry (all state is behind Arcs):
/// the MCP server uses this to run the REST/viewer surface in the
/// same process, so a human can take over MCP-launched sessions.
impl Clone for Browser {
    fn clone(&self) -> Self {
        Self {
            handle: self.handle.clone(),
            registry: Arc::clone(&self.registry),
            warm: Arc::clone(&self.warm),
            shared: Arc::clone(&self.shared),
            controller: self.controller.clone(),
            closed: Arc::clone(&self.closed),
            default_quota: Arc::clone(&self.default_quota),
            audit: Arc::clone(&self.audit),
            live_auth: Arc::clone(&self.live_auth),
            watch_config: Arc::clone(&self.watch_config),
        }
    }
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
        // Proxy wiring, both directions: a configured proxy_url becomes
        // Chromium's --proxy-server, and an operator-supplied
        // --proxy-server extra_arg makes the SSRF policy proxy-aware
        // (local DNS behind a proxy is not authoritative).
        let has_proxy_arg = handle
            .extra_args
            .iter()
            .any(|a| a == "--proxy-server" || a.starts_with("--proxy-server="));
        if has_proxy_arg {
            handle.policy.set_via_proxy(true);
        } else if let Some(proxy) = handle.policy.proxy_url().map(str::to_string) {
            handle.extra_args.push(format!("--proxy-server={proxy}"));
        }
        // Resolve the headless shell once here rather than stat-ing the
        // filesystem (env, JX_BROWSER_HOME, Playwright cache, PATH) on
        // every session spawn.
        if handle.headless_shell.is_none() {
            handle.headless_shell = jx_platform::discover_headless_shell().map(|b| b.path);
        }
        let controller = AdaptiveController::new(handle.optimization.clone());
        sweep_orphan_profiles(&handle.paths.profiles);
        let browser = Self {
            handle,
            registry: Arc::new(Mutex::new(Registry::default())),
            warm: Arc::new(Mutex::new(WarmPool::default())),
            shared: Arc::new(Mutex::new(Vec::new())),
            controller,
            closed: Arc::new(std::sync::atomic::AtomicBool::new(false)),
            default_quota: Arc::new(Mutex::new(UsageQuota::default())),
            audit: Arc::new(jx_core::AuditLog::default()),
            live_auth: Arc::new(jx_core::LiveAuth::uninstalled()),
            watch_config: Arc::new(Mutex::new(jx_core::WatchConfig::default())),
        };
        browser.ensure_warm_pool();
        browser.start_reaper();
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
            transport: CdpTransport::Tcp,
        }
    }

    /// Set the global per-session usage quota applied to sessions
    /// created from now on (existing sessions keep theirs).
    pub fn set_default_quota(&self, quota: UsageQuota) {
        *lock(&self.default_quota) = quota;
    }

    pub fn default_quota(&self) -> UsageQuota {
        *lock(&self.default_quota)
    }

    /// The shared audit log (REST + MCP record into the same ring).
    pub fn audit(&self) -> &Arc<jx_core::AuditLog> {
        &self.audit
    }

    /// Apply audit settings from config (startup and live reload).
    pub fn set_audit_config(&self, cfg: jx_core::AuditConfig) {
        self.audit.reconfigure(cfg);
    }

    /// Shared live auth/hardening state.
    pub fn live_auth(&self) -> &Arc<jx_core::LiveAuth> {
        &self.live_auth
    }

    /// Replace the live auth state. Call once at startup, before
    /// sharing the Browser with server threads.
    pub fn set_live_auth(&mut self, cfg: &jx_core::BrowserConfig, path: Option<PathBuf>) {
        self.live_auth = Arc::new(jx_core::LiveAuth::new(cfg, path));
        self.set_audit_config(cfg.audit.clone());
        self.set_default_quota(cfg.usage_quota());
        *lock(&self.watch_config) = cfg.watch.clone();
    }

    /// Current operator watch config snapshot.
    pub fn watch_config(&self) -> jx_core::WatchConfig {
        lock(&self.watch_config).clone()
    }

    /// Live config reload: re-read the startup config file, swap
    /// tokens/rate-limits/trusted-proxies atomically, apply audit
    /// and quota settings, and close revoked principals' sessions.
    /// A broken edit changes nothing.
    pub fn reload_config(&self) -> JxResult<jx_core::ReloadReport> {
        let (mut report, cfg) = self
            .live_auth
            .reload()
            .map_err(|e| jx_core::JxError::new(jx_core::ErrorKind::Conflict, e))?;
        self.set_audit_config(cfg.audit.clone());
        self.set_default_quota(cfg.usage_quota());
        *lock(&self.watch_config) = cfg.watch.clone();
        let mut closed = 0;
        for name in &report.revoked {
            closed += self.close_sessions_for_owner(name);
        }
        report.sessions_closed = closed;
        Ok(report)
    }

    /// Close every live session owned by `owner`; returns how many
    /// were closed. Live token revocation uses this so a revoked
    /// principal's browsers die with its credential instead of
    /// lingering until TTL/idle eviction. Checkpoints and auth
    /// profiles on disk are untouched (operator data; a re-issued
    /// token with the same name can use them again).
    pub fn close_sessions_for_owner(&self, owner: &str) -> usize {
        let ids: Vec<SessionId> = {
            let handles: Vec<(SessionId, SessionHandle)> = lock(&self.registry)
                .sessions
                .iter()
                .map(|(id, h)| (id.clone(), Arc::clone(h)))
                .collect();
            handles
                .into_iter()
                .filter(|(_, h)| {
                    lock_with_timeout(h, Duration::from_secs(2))
                        .map(|s| s.owner == owner)
                        .unwrap_or(false)
                })
                .map(|(id, _)| id)
                .collect()
        };
        let mut closed = 0;
        for id in ids {
            if self.close_session(&id, Duration::from_secs(5)).is_ok() {
                closed += 1;
            }
        }
        closed
    }

    /// Number of live sessions (excluding ones still spawning).
    pub fn session_count(&self) -> usize {
        lock(&self.registry).sessions.len()
    }

    /// Sessions currently pre-spawned and ready for instant checkout.
    pub fn warm_count(&self) -> usize {
        lock(&self.warm).ready.len()
    }

    /// Top the warm pool up to `warm_pool_size` from one background thread,
    /// spawning sequentially with a gap between browsers so refills do not
    /// contend with live work. Non-blocking; a no-op when the pool is
    /// disabled, full, already refilling, or shut down.
    fn ensure_warm_pool(&self) {
        let target = self.handle.optimization.warm_pool_size;
        if target == 0 || !self.handle.optimization.enabled {
            return;
        }
        {
            let mut warm = lock(&self.warm);
            if warm.closed || warm.refilling || warm.ready.len() >= target {
                return;
            }
            warm.refilling = true;
        }
        let handle = self.handle.clone();
        let warm = Arc::clone(&self.warm);
        std::thread::spawn(move || loop {
            {
                let mut pool = lock(&warm);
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
            opts.extra_args = spawn_args(&handle);
            opts.transport = handle.transport;
            opts.download_dir = Some(handle.paths.downloads.join(id.as_str()));
            let spawned = Session::open(opts);
            let mut pool = lock(&warm);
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
            let handle = lock(&self.warm).ready.pop()?;
            let alive = lock(&handle).process.is_alive();
            if alive {
                return Some(handle);
            }
            let id = lock(&handle).id.clone();
            let _ = lock(&handle).close(Duration::from_secs(1));
            let _ = std::fs::remove_dir_all(self.handle.paths.profiles.join(id.as_str()));
        }
    }

    /// Ids of all live sessions.
    pub fn session_ids(&self) -> Vec<SessionId> {
        self.registry
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .sessions
            .keys()
            .cloned()
            .collect()
    }

    /// The handle for a session without authorization or activity touch.
    /// For embedders that manage their own access control; agent-facing
    /// surfaces should use [`Browser::get`].
    pub fn handle_of(&self, id: &SessionId) -> Option<SessionHandle> {
        lock(&self.registry).sessions.get(id).cloned()
    }

    /// Live sessions owned by `owner` (per-principal quota checks).
    pub fn session_count_for(&self, owner: &str) -> usize {
        lock(&self.registry)
            .sessions
            .values()
            .filter(|h| h.try_lock().map(|s| s.owner == owner).unwrap_or(false))
            .count()
    }

    /// Owner of a session, if it exists. Cheap: no page round trips.
    pub fn owner_of(&self, id: &SessionId) -> Option<String> {
        let handle = self.handle_of(id)?;
        let owner = lock(&handle).owner.clone();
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
        self.new_session_profile(owner, mode, permission, None)
    }

    /// Path of a saved auth-state profile. Owner and name are validated
    /// to a safe charset: they become path components, and a profile is
    /// a credential that must never be reachable by another owner.
    pub fn auth_profile_path(&self, owner: &str, name: &str) -> JxResult<PathBuf> {
        for (what, v) in [("owner", owner), ("profile name", name)] {
            if v.is_empty()
                || v.len() > 64
                || !v
                    .chars()
                    .all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-' | '@'))
                || v.contains("..")
            {
                return Err(jx_core::JxError::invalid_argument(format!(
                    "{what} must be 1-64 chars of [A-Za-z0-9._@-]"
                )));
            }
        }
        Ok(self
            .handle
            .paths
            .auth_profiles
            .join(owner)
            .join(format!("{name}.json")))
    }

    /// Save a session's auth state under `name` for its owner.
    pub fn save_auth_profile(&self, id: &SessionId, owner: &str, name: &str) -> JxResult<PathBuf> {
        let path = self.auth_profile_path(owner, name)?;
        let handle = self
            .handle_of(id)
            .ok_or_else(|| jx_core::JxError::not_found(format!("no session {id}")))?;
        let mut session = lock(&handle);
        if session.owner != owner {
            return Err(jx_core::JxError::permission_denied(format!(
                "session {id} belongs to {}, not {owner}",
                session.owner
            )));
        }
        session.save_storage_state(&path)?;
        Ok(path)
    }

    /// List saved auth profile names for an owner.
    pub fn list_auth_profiles(&self, owner: &str) -> Vec<String> {
        let Ok(dir) = self
            .auth_profile_path(owner, "x")
            .map(|p| p.parent().map(|d| d.to_path_buf()).unwrap_or_default())
        else {
            return Vec::new();
        };
        let mut names: Vec<String> = std::fs::read_dir(dir)
            .map(|entries| {
                entries
                    .flatten()
                    .filter_map(|e| {
                        e.file_name()
                            .to_str()
                            .and_then(|n| n.strip_suffix(".json"))
                            .map(str::to_string)
                    })
                    .collect()
            })
            .unwrap_or_default();
        names.sort();
        names
    }

    /// Open a session, optionally restoring a saved auth profile.
    /// A named profile that does not exist yet is not an error: the
    /// session starts logged out and `save_auth_profile` creates it.
    /// Profile sessions never come from the warm pool (restoration
    /// happens at spawn).
    pub fn new_session_profile(
        &self,
        owner: &str,
        mode: BrowserMode,
        permission: Permission,
        profile: Option<&str>,
    ) -> JxResult<SessionHandle> {
        self.new_session_scoped(owner, mode, permission, profile, &[], 0)
    }

    /// Like `new_session_profile`, with per-principal scoping: a domain
    /// allowlist intersected into the session policy and a TTL cap.
    /// Scoped sessions bypass the warm pool (their policy differs).
    #[allow(clippy::too_many_arguments)]
    pub fn new_session_scoped(
        &self,
        owner: &str,
        mode: BrowserMode,
        permission: Permission,
        profile: Option<&str>,
        allowed_domains: &[String],
        ttl_seconds: u64,
    ) -> JxResult<SessionHandle> {
        self.new_session_scoped_quota(
            owner,
            mode,
            permission,
            profile,
            allowed_domains,
            ttl_seconds,
            UsageQuota::default(),
        )
    }

    /// Like `new_session_scoped`, with a per-principal usage quota
    /// (intersected with the global default quota).
    #[allow(clippy::too_many_arguments)]
    pub fn new_session_scoped_quota(
        &self,
        owner: &str,
        mode: BrowserMode,
        permission: Permission,
        profile: Option<&str>,
        allowed_domains: &[String],
        ttl_seconds: u64,
        quota: UsageQuota,
    ) -> JxResult<SessionHandle> {
        let quota = self.default_quota().intersect(quota);
        let auth_profile = match profile {
            Some(name) => Some(self.auth_profile_path(owner, name)?),
            None => None,
        };
        self.ensure_warm_pool();
        {
            let registry = lock(&self.registry);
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
        if auth_profile.is_none() && allowed_domains.is_empty() && ttl_seconds == 0 {
            // Warm sessions are re-owned below with fresh accounting
            // and this session's quota, so quota alone does not force
            // a cold spawn.
            if let Some(handle) = self.checkout_warm(mode) {
                let id = {
                    let mut session = lock(&handle);
                    session.owner = owner.to_string();
                    session.grant = jx_permission::AgentGrant::new(owner, permission);
                    session.created_at = std::time::Instant::now();
                    session.reset_usage(quota);
                    session.touch();
                    session.id.clone()
                };
                let mut registry = lock(&self.registry);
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
                lock(&self.warm).ready.push(handle);
                return Err(jx_core::JxError::new(
                    jx_core::ErrorKind::ResourceExhausted,
                    format!(
                        "max_concurrent_sessions ({}) reached; close or suspend a session first",
                        self.handle.optimization.max_concurrent_sessions
                    ),
                ));
            }
        }
        let id = SessionId::new();
        {
            let mut registry = lock(&self.registry);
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
        opts.policy = self.handle.policy.with_allowed_domains(allowed_domains);
        opts.headless_shell = self.handle.headless_shell.clone();
        opts.extra_args = spawn_args(&self.handle);
        opts.transport = self.handle.transport;
        opts.download_dir = Some(self.handle.paths.downloads.join(id.as_str()));
        opts.auth_profile = auth_profile;
        opts.ttl_seconds = ttl_seconds;
        opts.quota = quota;

        let spawned = Session::open(opts);
        let mut registry = lock(&self.registry);
        registry.pending -= 1;
        let session = spawned?;
        let handle: SessionHandle = Arc::new(Mutex::new(session));
        registry.sessions.insert(id, Arc::clone(&handle));
        Ok(handle)
    }

    /// Open a context-mode session: an isolated browser context inside
    /// a shared Chromium process (spawned on demand, up to
    /// `MAX_CONTEXTS_PER_PROCESS` contexts each). Weaker isolation than
    /// process-per-session — shared crash/process boundary — so this is
    /// explicit opt-in for trusted same-tenant agents. Density is the
    /// point: contexts cost a renderer, not a whole browser.
    #[allow(clippy::too_many_arguments)]
    pub fn new_session_context(
        &self,
        owner: &str,
        mode: BrowserMode,
        permission: Permission,
        profile: Option<&str>,
        allowed_domains: &[String],
        ttl_seconds: u64,
    ) -> JxResult<SessionHandle> {
        self.new_session_context_quota(
            owner,
            mode,
            permission,
            profile,
            allowed_domains,
            ttl_seconds,
            UsageQuota::default(),
        )
    }

    /// Like `new_session_context`, with a per-principal usage quota.
    #[allow(clippy::too_many_arguments)]
    pub fn new_session_context_quota(
        &self,
        owner: &str,
        mode: BrowserMode,
        permission: Permission,
        profile: Option<&str>,
        allowed_domains: &[String],
        ttl_seconds: u64,
        quota: UsageQuota,
    ) -> JxResult<SessionHandle> {
        let quota = self.default_quota().intersect(quota);
        let auth_profile = match profile {
            Some(name) => Some(self.auth_profile_path(owner, name)?),
            None => None,
        };
        {
            let registry = lock(&self.registry);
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
        let shared = self.acquire_shared(mode)?;
        let id = SessionId::new();
        {
            let mut registry = lock(&self.registry);
            registry.pending += 1;
        }
        let mut opts = SessionOptions::new(
            owner,
            self.handle.binary.path.clone(),
            self.handle.paths.profiles.join(id.as_str()),
        );
        opts.id = id.clone();
        opts.mode = mode;
        opts.permission = permission;
        opts.no_sandbox = self.handle.no_sandbox;
        opts.navigation_timeout = self.handle.navigation_timeout;
        opts.action_timeout = self.handle.action_timeout;
        opts.policy = self.handle.policy.with_allowed_domains(allowed_domains);
        opts.headless_shell = self.handle.headless_shell.clone();
        opts.extra_args = spawn_args(&self.handle);
        opts.transport = self.handle.transport;
        opts.download_dir = Some(self.handle.paths.downloads.join(id.as_str()));
        opts.auth_profile = auth_profile;
        opts.ttl_seconds = ttl_seconds;
        opts.quota = quota;
        let spawned = Session::open_context(opts, shared);
        let mut registry = lock(&self.registry);
        registry.pending -= 1;
        match spawned {
            Ok(session) => {
                let handle: SessionHandle = Arc::new(Mutex::new(session));
                registry.sessions.insert(id, Arc::clone(&handle));
                Ok(handle)
            }
            Err(e) => {
                drop(registry);
                self.release_shared(mode);
                Err(e)
            }
        }
    }

    /// Get a shared process for `mode` with a free context slot,
    /// spawning one if needed. Increments its context count.
    fn acquire_shared(
        &self,
        mode: BrowserMode,
    ) -> JxResult<Arc<Mutex<jx_process::BrowserProcess>>> {
        {
            let mut shared = lock(&self.shared);
            // Drop dead shared processes (their sessions are evicted by
            // the reaper; the slot must not be handed out again).
            shared.retain(|sb| {
                sb.contexts > 0
                    || sb
                        .process
                        .lock()
                        .unwrap_or_else(|e| e.into_inner())
                        .is_alive()
            });
            for sb in shared.iter_mut() {
                if sb.mode == mode && sb.contexts < MAX_CONTEXTS_PER_PROCESS {
                    let alive = sb
                        .process
                        .lock()
                        .unwrap_or_else(|e| e.into_inner())
                        .is_alive();
                    if alive {
                        sb.contexts += 1;
                        return Ok(Arc::clone(&sb.process));
                    }
                }
            }
        }
        // Spawn outside the lock.
        let profile_dir = self
            .handle
            .paths
            .profiles
            .join(format!("shared-{}", SessionId::new().as_str()));
        std::fs::create_dir_all(&profile_dir)?;
        jx_platform::restrict_permissions(&profile_dir);
        let _ = std::fs::write(
            profile_dir.join(".jx-owner-pid"),
            std::process::id().to_string(),
        );
        let executable = match mode {
            BrowserMode::Lightweight => self
                .handle
                .headless_shell
                .clone()
                .unwrap_or_else(|| self.handle.binary.path.clone()),
            _ => self.handle.binary.path.clone(),
        };
        let is_shell = executable != self.handle.binary.path;
        let mut proc_opts = jx_process::BrowserProcessOptions::new(executable, &profile_dir);
        proc_opts.headless = mode.headless() && !is_shell;
        proc_opts.no_sandbox = self.handle.no_sandbox;
        proc_opts.extra_args = spawn_args(&self.handle);
        proc_opts.transport = self.handle.transport;
        let process = jx_process::BrowserProcess::spawn(&proc_opts)?;
        let process = Arc::new(Mutex::new(process));
        lock(&self.shared).push(SharedBrowser {
            process: Arc::clone(&process),
            mode,
            contexts: 1,
            profile_dir,
        });
        Ok(process)
    }

    /// Release one context slot for `mode`; shut the shared process
    /// down when its last context goes away.
    fn release_shared(&self, mode: BrowserMode) {
        let mut to_stop = Vec::new();
        {
            let mut shared = lock(&self.shared);
            for sb in shared.iter_mut() {
                if sb.mode == mode && sb.contexts > 0 {
                    sb.contexts -= 1;
                    break;
                }
            }
            let mut i = 0;
            while i < shared.len() {
                if shared[i].contexts == 0 {
                    to_stop.push(shared.remove(i));
                } else {
                    i += 1;
                }
            }
        }
        for sb in to_stop {
            let _ = sb
                .process
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .shutdown(Duration::from_secs(5));
            let _ = std::fs::remove_dir_all(&sb.profile_dir);
        }
    }

    /// Fetch a session, authorizing `agent` for `op`.
    pub fn get(&self, id: &SessionId, agent: &str, op: Operation) -> JxResult<SessionHandle> {
        let handle = self
            .handle_of(id)
            .ok_or_else(|| jx_core::JxError::not_found(format!("no session {id}")))?;
        {
            let mut session = lock(&handle);
            if !session.process.is_alive() {
                drop(session);
                lock(&self.registry).sessions.remove(id);
                return Err(jx_core::JxError::new(
                    jx_core::ErrorKind::BrowserUnavailable,
                    format!("session {id} browser process has exited; launch a new session"),
                ));
            }
            // Idle suspension is transparent: authorized access resumes.
            session.resume()?;
            let owner = session.owner.clone();
            let grant = session.grant.clone();
            let guard = session.guard.clone();
            let req = jx_permission::AccessRequest {
                agent,
                session_owner: &owner,
                op,
            };
            guard.authorize(&req, &grant, id.as_str())?;
            // Usage accounting + quota gate: counted here, the one
            // choke point every MCP/REST operation passes through.
            session.begin_action(op)?;
            session.touch();
        }
        Ok(handle)
    }

    /// Fetch a session for the human operator surface (takeover
    /// input/completion). Bypasses owner/grant checks: the caller
    /// (API layer) must already have authenticated an operator token
    /// or a scoped token with an ADMIN ceiling. Never expose this to
    /// agent surfaces — an agent must not approve its own takeover.
    pub fn get_human(&self, id: &SessionId) -> JxResult<SessionHandle> {
        let handle = self
            .handle_of(id)
            .ok_or_else(|| jx_core::JxError::not_found(format!("no session {id}")))?;
        {
            let mut session = lock(&handle);
            if !session.process.is_alive() {
                drop(session);
                lock(&self.registry).sessions.remove(id);
                return Err(jx_core::JxError::new(
                    jx_core::ErrorKind::BrowserUnavailable,
                    format!("session {id} browser process has exited; launch a new session"),
                ));
            }
            session.resume()?;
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
            .unwrap_or_else(|e| e.into_inner())
            .sessions
            .values()
            .cloned()
            .collect();
        std::thread::scope(|scope| {
            let joins: Vec<_> = handles
                .iter()
                .map(|h| {
                    scope.spawn(move || {
                        lock_with_timeout(h, Duration::from_secs(2)).map(|mut s| s.info())
                    })
                })
                .collect();
            joins
                .into_iter()
                .filter_map(|j| j.join().ok().flatten())
                .collect()
        })
    }

    /// Record an operation outcome for accounting: returned-payload
    /// bytes by class (`snapshot`/`compact`/`screenshot`/`pdf`) and
    /// whether it failed. Called by the MCP/REST wrappers after the
    /// operation completes. Bounded wait: accounting must never
    /// queue behind a long operation on the same session.
    pub fn record_result(&self, id: &SessionId, kind: Option<&str>, bytes: u64, error: bool) {
        let Some(handle) = self.handle_of(id) else {
            return;
        };
        let guard = lock_with_timeout(&handle, Duration::from_secs(2));
        if let Some(mut session) = guard {
            if let Some(kind) = kind {
                if bytes > 0 {
                    session.record_returned_bytes(kind, bytes);
                }
            }
            if error {
                session.record_error();
            }
        }
    }

    /// Per-owner usage aggregates over live sessions, for /metrics.
    /// Owners are bounded by the session cap; busy sessions are
    /// skipped rather than queued behind (their counters join the
    /// next scrape). Returns (owner, live_sessions, summed usage).
    pub fn usage_by_owner(&self) -> Vec<(String, u64, SessionUsage)> {
        let handles: Vec<SessionHandle> = lock(&self.registry).sessions.values().cloned().collect();
        let mut by_owner: BTreeMap<String, (u64, SessionUsage)> = BTreeMap::new();
        for handle in handles {
            let Ok(mut session) = handle.try_lock() else {
                continue;
            };
            let owner = session.owner.clone();
            let usage = session.usage_counters();
            let entry = by_owner.entry(owner).or_default();
            entry.0 += 1;
            let a = &mut entry.1;
            a.actions_total = a.actions_total.saturating_add(usage.actions_total);
            for (k, v) in usage.actions_by_type {
                *a.actions_by_type.entry(k).or_default() += v;
            }
            a.errors_total = a.errors_total.saturating_add(usage.errors_total);
            a.snapshot_bytes = a.snapshot_bytes.saturating_add(usage.snapshot_bytes);
            a.compact_bytes = a.compact_bytes.saturating_add(usage.compact_bytes);
            a.screenshot_bytes = a.screenshot_bytes.saturating_add(usage.screenshot_bytes);
            a.pdf_bytes = a.pdf_bytes.saturating_add(usage.pdf_bytes);
            a.network_requests = a.network_requests.saturating_add(usage.network_requests);
            a.network_responses = a.network_responses.saturating_add(usage.network_responses);
            a.network_failed = a.network_failed.saturating_add(usage.network_failed);
            a.network_bytes_in = a.network_bytes_in.saturating_add(usage.network_bytes_in);
            a.network_bytes_out = a.network_bytes_out.saturating_add(usage.network_bytes_out);
            a.duration_ms = a.duration_ms.saturating_add(usage.duration_ms);
            a.tabs_current = a.tabs_current.saturating_add(usage.tabs_current);
            a.tabs_peak = a.tabs_peak.saturating_add(usage.tabs_peak);
        }
        by_owner
            .into_iter()
            .map(|(owner, (n, usage))| (owner, n, usage))
            .collect()
    }

    /// Usage snapshot for sessions not mid-operation, for the resource
    /// controller. Busy sessions are skipped rather than queueing the
    /// caller behind a long navigation.
    pub fn usages(&self) -> Vec<jx_resource::SessionUsage> {
        // Context sessions share one process: split its RSS across the
        // contexts on it instead of counting the whole browser per
        // session (which would make density look 10x worse and trip
        // memory-pressure eviction spuriously).
        let entries: Vec<(u32, bool, jx_resource::SessionUsage)> = lock(&self.registry)
            .sessions
            .values()
            .filter_map(|h| {
                h.try_lock()
                    .ok()
                    .map(|s| (s.process.pid(), s.process.is_shared(), s.usage()))
            })
            .collect();
        let mut shared_counts: std::collections::HashMap<u32, usize> =
            std::collections::HashMap::new();
        for (pid, shared, _) in &entries {
            if *shared {
                *shared_counts.entry(*pid).or_default() += 1;
            }
        }
        entries
            .into_iter()
            .map(|(pid, shared, mut usage)| {
                if shared {
                    if let Some(n) = shared_counts.get(&pid) {
                        usage.rss_mb /= *n as f64;
                    }
                }
                usage
            })
            .collect()
    }

    /// Close a session and its browser process.
    pub fn close_session(&self, id: &SessionId, grace: Duration) -> JxResult<()> {
        let handle = self
            .registry
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .sessions
            .remove(id)
            .ok_or_else(|| jx_core::JxError::not_found(format!("no session {id}")))?;
        let (result, shared_mode) = match lock_with_timeout(&handle, grace + Duration::from_secs(5))
        {
            Some(mut session) => {
                let shared_mode = session.process.is_shared().then_some(session.mode);
                (session.close(grace), shared_mode)
            }
            None => (
                Err(jx_core::JxError::new(
                    jx_core::ErrorKind::Timeout,
                    format!("session {id} is busy; close timed out waiting for its lock"),
                )),
                None,
            ),
        };
        if let Some(mode) = shared_mode {
            self.release_shared(mode);
        }
        if result.is_ok() {
            let _ = std::fs::remove_dir_all(self.handle.paths.profiles.join(id.as_str()));
        }
        result
    }

    /// One reaper pass: evict dead sessions, enforce the session TTL,
    /// then apply the resource controller's plan (idle suspension, memory
    /// pressure). Busy sessions (mid-operation) are skipped, never queued
    /// behind. Returns (session id, recommendation) pairs acted on; dead
    /// and TTL evictions report as `Close`.
    ///
    /// The manager runs this every 15 s from a background thread; it is
    /// public so embedders and tests can force a pass.
    pub fn reap_once(&self) -> Vec<(SessionId, jx_resource::Recommendation)> {
        let entries: Vec<(SessionId, SessionHandle)> = lock(&self.registry)
            .sessions
            .iter()
            .map(|(id, h)| (id.clone(), Arc::clone(h)))
            .collect();
        let ttl = self.handle.optimization.session_ttl_seconds;
        let mut acted = Vec::new();
        let mut plan_entries: Vec<(SessionId, SessionHandle)> = Vec::new();
        let mut usages = Vec::new();
        for (id, handle) in entries {
            let Ok(mut session) = handle.try_lock() else {
                continue; // mid-operation; next pass will see it
            };
            let dead = !session.process.is_alive();
            let session_ttl = match (ttl, session.ttl_seconds) {
                (0, t) => t,
                (t, 0) => t,
                (a, b) => a.min(b),
            };
            let expired =
                session_ttl > 0 && session.created_at.elapsed() > Duration::from_secs(session_ttl);
            if dead || expired {
                jx_core::log::info(
                    "jx-session",
                    &format!(
                        "evicting session {id}: {}",
                        if dead {
                            "browser process exited"
                        } else {
                            "session TTL reached"
                        }
                    ),
                );
                drop(session);
                if self.close_session(&id, Duration::from_secs(5)).is_ok() || dead {
                    // close_session removes the registry entry; for a dead
                    // process it may still error on shutdown, but the
                    // session is gone either way.
                    lock(&self.registry).sessions.remove(&id);
                    let _ = std::fs::remove_dir_all(self.handle.paths.profiles.join(id.as_str()));
                    acted.push((id, jx_resource::Recommendation::Close));
                }
                continue;
            }
            usages.push(session.usage());
            drop(session);
            plan_entries.push((id, handle));
        }
        let plan = self.controller.plan(&usages);
        for ((id, handle), rec) in plan_entries.into_iter().zip(plan) {
            match rec {
                jx_resource::Recommendation::Keep => {}
                jx_resource::Recommendation::Suspend => {
                    if let Ok(mut session) = handle.try_lock() {
                        if !session.suspended && session.suspend().is_ok() {
                            jx_core::log::debug(
                                "jx-session",
                                &format!("suspended idle session {id}"),
                            );
                            acted.push((id, rec));
                        }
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

    /// Backwards-compatible name for [`Browser::reap_once`].
    pub fn optimize(&self) -> Vec<(SessionId, jx_resource::Recommendation)> {
        self.reap_once()
    }

    /// Background reaper: without it, idle suspension, memory-budget
    /// eviction, dead-session cleanup and the TTL would be inert config.
    /// Exits when the manager shuts down.
    fn start_reaper(&self) {
        let registry = Arc::clone(&self.registry);
        let shared = Arc::clone(&self.shared);
        let closed = Arc::clone(&self.closed);
        let handle = self.handle.clone();
        let controller = self.controller.clone();
        let audit = Arc::clone(&self.audit);
        let live_auth = Arc::clone(&self.live_auth);
        let watch_config = Arc::clone(&self.watch_config);
        std::thread::spawn(move || {
            // A lightweight Browser view over the same shared state.
            let view = Browser {
                handle,
                registry,
                warm: Arc::new(Mutex::new(WarmPool {
                    ready: Vec::new(),
                    refilling: false,
                    closed: true,
                })),
                shared,
                controller,
                closed: Arc::clone(&closed),
                default_quota: Arc::new(Mutex::new(UsageQuota::default())),
                audit,
                live_auth,
                watch_config,
            };
            while !closed.load(std::sync::atomic::Ordering::Relaxed) {
                // Sleep in slices so shutdown is noticed promptly.
                for _ in 0..15 {
                    if closed.load(std::sync::atomic::Ordering::Relaxed) {
                        break;
                    }
                    std::thread::sleep(Duration::from_secs(1));
                }
                if closed.load(std::sync::atomic::Ordering::Relaxed) {
                    break;
                }
                // A panic in one pass must not kill the reaper forever.
                let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                    view.reap_once();
                }));
            }
            // The view shares the real manager's registry; dropping it
            // would run Browser::shutdown on shared state. Leak the view
            // (a few Arcs) instead — the thread is ending anyway.
            std::mem::forget(view);
        });
    }

    /// Shut every browser down, in parallel: each Chromium gets its grace
    /// period concurrently instead of one after another.
    pub fn shutdown(&self) {
        self.closed
            .store(true, std::sync::atomic::Ordering::Relaxed);
        // Stop the pool refilling and take its sessions for closing too;
        // spawns still in flight see `closed` and reap themselves.
        let warm_ready: Vec<SessionHandle> = {
            let mut warm = lock(&self.warm);
            warm.closed = true;
            std::mem::take(&mut warm.ready)
        };
        let mut entries: Vec<(SessionId, SessionHandle)> = {
            let mut registry = lock(&self.registry);
            std::mem::take(&mut registry.sessions).into_iter().collect()
        };
        for handle in warm_ready {
            let id = lock(&handle).id.clone();
            entries.push((id, handle));
        }
        if entries.is_empty() {
            let shared: Vec<SharedBrowser> = std::mem::take(&mut *lock(&self.shared));
            for sb in shared {
                let _ = sb
                    .process
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .shutdown(Duration::from_secs(5));
                let _ = std::fs::remove_dir_all(&sb.profile_dir);
            }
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
        // Context sessions disposed their contexts above; now stop the
        // shared processes themselves.
        let shared: Vec<SharedBrowser> = std::mem::take(&mut *lock(&self.shared));
        for sb in shared {
            let _ = sb
                .process
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .shutdown(Duration::from_secs(5));
            let _ = std::fs::remove_dir_all(&sb.profile_dir);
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

/// Chromium switches for a spawn: operator `extra_args` first, then the
/// switches derived from optimization config (image loading, disk cache)
/// so config intent wins over a conflicting extra_arg.
fn spawn_args(handle: &BrowserHandle) -> Vec<String> {
    let mut args = handle.extra_args.clone();
    let o = &handle.optimization;
    if o.image_loading == "disabled" {
        args.push("--blink-settings=imagesEnabled=false".to_string());
    }
    if !o.cache {
        args.push("--disk-cache-size=1".to_string());
    } else if let Some(mb) = o.cache_max_mb {
        args.push(format!(
            "--disk-cache-size={}",
            mb.saturating_mul(1024 * 1024)
        ));
    }
    args
}

/// Remove profile directories abandoned by a previous manager process
/// (kill -9, host crash). A profile is swept only when its owner marker
/// names a pid that no longer exists and is not this process, so a second
/// live manager sharing the data dir keeps its profiles.
fn sweep_orphan_profiles(profiles: &std::path::Path) {
    let Ok(entries) = std::fs::read_dir(profiles) else {
        return;
    };
    let own_pid = std::process::id();
    let mut swept = 0usize;
    for entry in entries.flatten() {
        let dir = entry.path();
        if !dir.is_dir() {
            continue;
        }
        let Ok(marker) = std::fs::read_to_string(dir.join(".jx-owner-pid")) else {
            continue;
        };
        let Ok(pid) = marker.trim().parse::<u32>() else {
            continue;
        };
        if pid != own_pid
            && !jx_platform::process_control::pid_alive(pid)
            && std::fs::remove_dir_all(&dir).is_ok()
        {
            swept += 1;
        }
    }
    if swept > 0 {
        jx_core::log::info(
            "jx-session",
            &format!("swept {swept} orphaned session profile(s)"),
        );
    }
}
