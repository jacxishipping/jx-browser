//! One isolated browser session: its own profile directory, cookies, storage
//! and tabs. Sessions of different agents never share a profile.

use jx_cdp::{CdpConnection, CdpTarget};
use jx_core::{
    BrowserMode, CdpTransport, ErrorKind, JxError, JxResult, Permission, SessionId, SessionInfo,
    SessionUsage, TabInfo, UsageQuota,
};
use jx_network::policy::NavigationPolicy;
use jx_network::routing::RouteRuleSet;
use jx_permission::guard::{AgentGrant, Guard};
use jx_process::{BrowserProcess, BrowserProcessOptions};
use jx_resource::controller::{AdaptiveController, SessionUsage as ResourceUsage};
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

/// How a session owns its Chromium: a dedicated process (default,
/// strongest isolation) or a browser context inside a shared process
/// (context mode: separate cookies/storage/cache, shared crash and
/// process boundary — explicit opt-in for trusted same-tenant agents).
#[derive(Debug)]
pub enum SessionProcess {
    Own(Box<BrowserProcess>),
    Shared {
        process: Arc<Mutex<BrowserProcess>>,
        context_id: String,
    },
}

impl SessionProcess {
    pub fn addr(&self) -> Option<std::net::SocketAddr> {
        match self {
            SessionProcess::Own(p) => p.addr(),
            SessionProcess::Shared { process, .. } => {
                process.lock().unwrap_or_else(|e| e.into_inner()).addr()
            }
        }
    }
    pub fn pid(&self) -> u32 {
        match self {
            SessionProcess::Own(p) => p.pid(),
            SessionProcess::Shared { process, .. } => {
                process.lock().unwrap_or_else(|e| e.into_inner()).pid()
            }
        }
    }
    pub fn is_alive(&mut self) -> bool {
        match self {
            SessionProcess::Own(p) => p.is_alive(),
            SessionProcess::Shared { process, .. } => {
                process.lock().unwrap_or_else(|e| e.into_inner()).is_alive()
            }
        }
    }
    pub fn metrics(&self) -> Option<jx_process::ProcessSnapshot> {
        match self {
            SessionProcess::Own(p) => p.metrics(),
            SessionProcess::Shared { process, .. } => {
                process.lock().unwrap_or_else(|e| e.into_inner()).metrics()
            }
        }
    }
    pub fn browser_version(&self) -> String {
        match self {
            SessionProcess::Own(p) => p.browser_version().to_string(),
            SessionProcess::Shared { process, .. } => process
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .browser_version()
                .to_string(),
        }
    }
    pub fn is_shared(&self) -> bool {
        matches!(self, SessionProcess::Shared { .. })
    }
    pub fn transport(&self) -> CdpTransport {
        match self {
            SessionProcess::Own(p) => p.transport(),
            SessionProcess::Shared { process, .. } => process
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .transport(),
        }
    }
    pub fn pipe_hub(&self) -> Option<std::sync::Arc<jx_cdp::PipeHub>> {
        match self {
            SessionProcess::Own(p) => p.pipe_hub(),
            SessionProcess::Shared { process, .. } => {
                process.lock().unwrap_or_else(|e| e.into_inner()).pipe_hub()
            }
        }
    }
    pub fn context_id(&self) -> Option<&str> {
        match self {
            SessionProcess::Shared { context_id, .. } => Some(context_id),
            SessionProcess::Own(_) => None,
        }
    }
}

use crate::page::{DialogPolicy, Page};

/// How to create a session.
#[derive(Debug, Clone)]
pub struct SessionOptions {
    /// Session id; the profile directory is named after it, so the manager
    /// assigns it before spawning.
    pub id: SessionId,
    pub owner: String,
    pub mode: BrowserMode,
    pub permission: Permission,
    pub profile_dir: PathBuf,
    pub navigation_timeout: Duration,
    pub action_timeout: Duration,
    pub no_sandbox: bool,
    pub executable: PathBuf,
    /// Pre-resolved headless-shell path for lightweight mode. `None` means
    /// discover at open time (direct API use); the manager resolves it once
    /// instead of stat-ing the filesystem on every session spawn.
    pub headless_shell: Option<PathBuf>,
    /// Extra Chromium command-line arguments from configuration.
    pub extra_args: Vec<String>,
    pub policy: NavigationPolicy,
    /// Per-session download directory. Downloads are denied at the
    /// browser level until explicitly enabled for one download call;
    /// when enabled they land here, never in a shared directory.
    pub download_dir: Option<PathBuf>,
    /// Saved auth-state file to restore (cookies + localStorage) after
    /// the initial page opens, if it exists. See `save_storage_state`.
    pub auth_profile: Option<PathBuf>,
    /// Per-session TTL cap in seconds (per-token scoping); 0 = manager
    /// default only.
    pub ttl_seconds: u64,
    /// Test emulation to apply to the initial page (viewport, locale,
    /// timezone, geolocation, user agent). See `crate::emulation`.
    pub emulation: Option<crate::emulation::EmulationOptions>,
    /// CDP transport for the spawned Chromium (`tcp` default, or
    /// `pipe` for `--remote-debugging-pipe` with no TCP listener).
    pub transport: CdpTransport,
    /// Per-session usage quota (actions / snapshot bytes).
    pub quota: UsageQuota,
}

impl SessionOptions {
    pub fn new(owner: impl Into<String>, executable: PathBuf, profile_dir: PathBuf) -> Self {
        Self {
            id: SessionId::new(),
            owner: owner.into(),
            mode: BrowserMode::Lightweight,
            permission: Permission::Interact,
            profile_dir,
            navigation_timeout: Duration::from_secs(30),
            action_timeout: Duration::from_secs(10),
            no_sandbox: false,
            executable,
            headless_shell: None,
            extra_args: Vec::new(),
            policy: NavigationPolicy::new(jx_core::NetworkPolicy::default()),
            download_dir: None,
            auth_profile: None,
            ttl_seconds: 0,
            emulation: None,
            transport: CdpTransport::Tcp,
            quota: UsageQuota::default(),
        }
    }
}

/// A running, isolated session.
#[derive(Debug)]
pub struct Session {
    pub id: SessionId,
    pub owner: String,
    pub grant: AgentGrant,
    pub guard: Guard,
    pub mode: BrowserMode,
    pub process: SessionProcess,
    pub pages: Vec<Page>,
    pub active_page: usize,
    pub created_at: Instant,
    pub last_activity: Instant,
    pub suspended: bool,
    /// Where downloads land when enabled for a call.
    pub download_dir: Option<PathBuf>,
    /// Per-session TTL cap in seconds; 0 = manager default only.
    pub ttl_seconds: u64,
    /// JavaScript dialog policy for every tab in the session
    /// (new tabs inherit it). Default dismiss; dialogs are always
    /// answered immediately, never left to freeze the renderer.
    pub dialog_policy: DialogPolicy,
    /// Text returned for an accepted `prompt` (never logged/returned).
    pub dialog_prompt_text: Option<String>,
    /// Browser-level connection holding the download behavior.
    /// `Browser.setDownloadBehavior` is scoped to the connection
    /// that set it; closing it silently reverts to the default, so
    /// the connection must stay alive while downloads are enabled.
    download_conn: Option<CdpConnection>,
    /// Stored test-emulation state; new tabs inherit it.
    pub emulation: crate::emulation::EmulationOptions,
    /// Persistent browser-level connection holding the geolocation
    /// permission grant. Chromium resets DevTools-granted
    /// permissions when the granting session disconnects (verified
    /// Chrome 159), so this must outlive the grant call.
    pub(crate) permission_conn: Option<CdpConnection>,
    /// Request routing rules for this session, shared by all its tabs.
    /// Rules die with the session; they are never shared across
    /// sessions or agents.
    pub routes: RouteRuleSet,
    /// Opt-in response-body capture state (off by default), applied
    /// to every tab; new tabs inherit it.
    pub body_capture: (bool, usize),
    /// Navigation policy + timeouts, retained so popup tabs can be
    /// adopted with the same settings as session-created tabs.
    pub policy: NavigationPolicy,
    pub navigation_timeout: Duration,
    pub action_timeout: Duration,
    /// Browser-level popup watcher (see `crate::tabs`).
    pub(crate) watcher: Option<crate::tabs::TabWatcher>,
    /// Popup handling policy (allow as tab / auto-close).
    pub popup_policy: crate::tabs::PopupPolicy,
    /// Bounded tab lifecycle event ring.
    pub tab_events: Vec<serde_json::Value>,
    pub tab_events_dropped: u64,
    /// DevTools-set browser permissions (see `crate::tabs`).
    pub permissions: crate::tabs::PermissionRecord,
    /// Usage counters (actions/errors/returned bytes). Network,
    /// duration and tab fields are merged in at read time.
    pub counters: SessionUsage,
    /// Network totals of tabs already closed, so accounting covers
    /// the session's whole life, not just live tabs.
    pub retired_network: jx_network::recorder::NetworkTotals,
    /// Human-in-the-loop takeover state (shared so waiting does not
    /// hold the session lock; see `crate::takeover`).
    pub takeover: std::sync::Arc<crate::takeover::Takeover>,
    /// Page-change watches on this session (bounded; see
    /// `crate::watch`). Poll threads own their own CDP
    /// connections and never hold this session's lock.
    pub watches: Vec<std::sync::Arc<crate::watch::Watch>>,
    /// Imported storage-state localStorage by origin, retained so
    /// tabs opened later inherit it via init scripts (see
    /// `crate::compat`). Bounded by the import validator; values are
    /// credentials and never logged or traced.
    pub(crate) imported_local_storage: std::collections::BTreeMap<String, Vec<(String, String)>>,
}

/// Maximum tabs per session. Each tab is a renderer; uncapped tab
/// creation is a memory-exhaustion vector for a prompt-injected agent.
pub const MAX_TABS: usize = 32;

/// Browser-level CDP connection for a process, over whichever
/// transport it was spawned with: a fresh WebSocket to the DevTools
/// port, or a fresh endpoint on the pipe multiplexer.
fn browser_conn_for(process: &SessionProcess) -> JxResult<CdpConnection> {
    if let Some(hub) = process.pipe_hub() {
        return Ok(CdpConnection::from_pipe(hub.endpoint()?));
    }
    let addr = process.addr().ok_or_else(|| {
        JxError::new(
            ErrorKind::BrowserUnavailable,
            "browser has no DevTools address",
        )
    })?;
    let ws = jx_cdp::http::version(addr, Duration::from_secs(5))?
        .web_socket_debugger_url
        .ok_or_else(|| JxError::new(ErrorKind::Protocol, "browser has no webSocketDebuggerUrl"))?;
    let path = ws
        .strip_prefix("ws://")
        .and_then(|rest| rest.find('/').map(|i| &rest[i..]))
        .ok_or_else(|| JxError::new(ErrorKind::Protocol, "unsupported browser ws url"))?
        .to_string();
    CdpConnection::connect(addr, &path, Duration::from_secs(5))
}

impl Session {
    /// Spawn a browser for this session and open an initial page.
    ///
    /// Runtime selection: Lightweight mode prefers the Chromium headless
    /// shell when one is installed (lower memory, no GPU stack); Full and
    /// Headed modes always use the full Chromium. Falling back never changes
    /// an existing session's runtime: this only runs at session creation.
    pub fn open(opts: SessionOptions) -> JxResult<Self> {
        std::fs::create_dir_all(&opts.profile_dir)?;
        jx_platform::restrict_permissions(&opts.profile_dir);
        // Owner marker for orphan sweeping: if this process dies without
        // cleanup (kill -9, host crash), a later manager can tell the
        // profile is abandoned instead of leaking it forever.
        let _ = std::fs::write(
            opts.profile_dir.join(".jx-owner-pid"),
            std::process::id().to_string(),
        );
        if let Some(dir) = &opts.download_dir {
            std::fs::create_dir_all(dir)?;
            jx_platform::restrict_permissions(dir);
        }
        let executable = match opts.mode {
            BrowserMode::Lightweight => opts
                .headless_shell
                .clone()
                .or_else(|| jx_platform::discover_headless_shell().map(|b| b.path))
                .unwrap_or_else(|| opts.executable.clone()),
            _ => opts.executable.clone(),
        };
        let is_shell = executable != opts.executable;
        let mut proc_opts = BrowserProcessOptions::new(executable, &opts.profile_dir);
        // The headless shell has no window at all; the full browser needs
        // --headless=new in headless modes.
        proc_opts.headless = opts.mode.headless() && !is_shell;
        proc_opts.no_sandbox = opts.no_sandbox;
        proc_opts.extra_args = opts.extra_args.clone();
        proc_opts.transport = opts.transport;
        let process = BrowserProcess::spawn(&proc_opts)?;
        let id = opts.id.clone();
        let owner = opts.owner.clone();
        let mut session = Self {
            id,
            owner: owner.clone(),
            grant: AgentGrant::new(owner, opts.permission),
            guard: Guard::new(),
            mode: opts.mode,
            process: SessionProcess::Own(Box::new(process)),
            pages: Vec::new(),
            active_page: 0,
            created_at: Instant::now(),
            last_activity: Instant::now(),
            suspended: false,
            download_dir: opts.download_dir.clone(),
            ttl_seconds: opts.ttl_seconds,
            dialog_policy: DialogPolicy::default(),
            dialog_prompt_text: None,
            download_conn: None,
            emulation: crate::emulation::EmulationOptions::default(),
            permission_conn: None,
            routes: RouteRuleSet::new(),
            body_capture: (false, jx_network::recorder::DEFAULT_MAX_BODY_BYTES),
            policy: opts.policy.clone(),
            navigation_timeout: opts.navigation_timeout,
            action_timeout: opts.action_timeout,
            watcher: None,
            popup_policy: crate::tabs::PopupPolicy::default(),
            tab_events: Vec::new(),
            tab_events_dropped: 0,
            permissions: Default::default(),
            counters: SessionUsage {
                quota: opts.quota,
                tabs_peak: 1,
                ..SessionUsage::default()
            },
            retired_network: Default::default(),
            takeover: Default::default(),
            watches: Vec::new(),
            imported_local_storage: Default::default(),
        };
        session.new_page_with(&opts)?;
        session.start_tab_watcher();
        if let Some(state) = &opts.auth_profile {
            if state.is_file() {
                session.restore_storage_state(state)?;
            }
        }
        if let Some(emulation) = &opts.emulation {
            session.set_emulation(emulation)?;
        }
        // Downloads denied by default at the browser level: a page (or a
        // prompt-injected click) must not write files unless a caller with
        // DOWNLOAD permission explicitly enables one download.
        let _ = session.set_download_behavior(false);
        Ok(session)
    }

    /// Open a session as a browser context inside a shared Chromium
    /// process (context mode). The caller (manager) owns the shared
    /// process lifecycle; this session only disposes its context on
    /// close. Isolation is cookies/storage/cache per context, not a
    /// process boundary.
    pub fn open_context(
        opts: SessionOptions,
        shared: Arc<Mutex<BrowserProcess>>,
    ) -> JxResult<Self> {
        if let Some(dir) = &opts.download_dir {
            std::fs::create_dir_all(dir)?;
            jx_platform::restrict_permissions(dir);
        }
        // Create the context and its first target over a browser-level
        // connection (TCP WebSocket or a pipe endpoint, whichever
        // transport the shared process was spawned with).
        let (context_id, target_id) = {
            let probe = SessionProcess::Shared {
                process: Arc::clone(&shared),
                context_id: String::new(),
            };
            let mut conn = browser_conn_for(&probe)?;
            let ctx = conn.call("Target.createBrowserContext", serde_json::json!({}))?;
            let context_id = ctx
                .get("browserContextId")
                .and_then(serde_json::Value::as_str)
                .ok_or_else(|| {
                    JxError::new(ErrorKind::Protocol, "createBrowserContext returned no id")
                })?
                .to_string();
            let target = conn.call(
                "Target.createTarget",
                serde_json::json!({ "url": "about:blank", "browserContextId": context_id }),
            )?;
            let target_id = target
                .get("targetId")
                .and_then(serde_json::Value::as_str)
                .ok_or_else(|| JxError::new(ErrorKind::Protocol, "createTarget returned no id"))?
                .to_string();
            (context_id, target_id)
        };
        let owner = opts.owner.clone();
        let mut session = Self {
            id: opts.id.clone(),
            owner: owner.clone(),
            grant: AgentGrant::new(owner, opts.permission),
            guard: Guard::new(),
            mode: opts.mode,
            process: SessionProcess::Shared {
                process: shared,
                context_id,
            },
            pages: Vec::new(),
            active_page: 0,
            created_at: Instant::now(),
            last_activity: Instant::now(),
            suspended: false,
            download_dir: opts.download_dir.clone(),
            ttl_seconds: opts.ttl_seconds,
            dialog_policy: DialogPolicy::default(),
            dialog_prompt_text: None,
            download_conn: None,
            emulation: crate::emulation::EmulationOptions::default(),
            permission_conn: None,
            routes: RouteRuleSet::new(),
            body_capture: (false, jx_network::recorder::DEFAULT_MAX_BODY_BYTES),
            policy: opts.policy.clone(),
            navigation_timeout: opts.navigation_timeout,
            action_timeout: opts.action_timeout,
            watcher: None,
            popup_policy: crate::tabs::PopupPolicy::default(),
            tab_events: Vec::new(),
            tab_events_dropped: 0,
            permissions: Default::default(),
            counters: SessionUsage {
                quota: opts.quota,
                tabs_peak: 1,
                ..SessionUsage::default()
            },
            retired_network: Default::default(),
            takeover: Default::default(),
            watches: Vec::new(),
            imported_local_storage: Default::default(),
        };
        session.attach_target(&opts, &target_id)?;
        session.start_tab_watcher();
        if let Some(state) = &opts.auth_profile {
            if state.is_file() {
                session.restore_storage_state(state)?;
            }
        }
        if let Some(emulation) = &opts.emulation {
            session.set_emulation(emulation)?;
        }
        let _ = session.set_download_behavior(false);
        Ok(session)
    }

    /// Connect to an existing target by id and make it the active page.
    fn attach_target(&mut self, opts: &SessionOptions, target_id: &str) -> JxResult<()> {
        // Context targets have no direct DevTools socket (/json/list
        // only lists the default context, and the per-page WS URL is
        // rejected for them). Use a browser-level connection with a
        // flat-mode attach; each page gets its own connection, so
        // sessions never share a socket.
        let mut conn = self.browser_conn()?;
        conn.attach_flat(target_id)?;
        let mut page = Page::new(
            target_id.to_string(),
            conn,
            opts.policy.clone(),
            opts.navigation_timeout,
            opts.action_timeout,
            self.routes.clone(),
        );
        page.enable_domains()?;
        page.inherit_dialog_policy(self.dialog_policy, self.dialog_prompt_text.clone());
        self.inherit_imported_local_storage(&mut page)?;
        self.pages.push(page);
        self.active_page = self.pages.len() - 1;
        Ok(())
    }

    fn new_page_with(&mut self, opts: &SessionOptions) -> JxResult<&Page> {
        if self.process.transport() == CdpTransport::Pipe {
            // No /json/list in pipe mode: enumerate targets over CDP
            // and attach flat, like a context-mode page.
            let open: Vec<String> = self.pages.iter().map(|p| p.target_id.clone()).collect();
            let process = &self.process;
            // DevTools answering does not mean the initial page target
            // is listed yet. Under parallel startup load that listing
            // can lag, so poll bounded instead of failing the session.
            let target_id = wait_for_page_target(PAGE_TARGET_TIMEOUT, || {
                let mut conn = browser_conn_for(process)?;
                let result = conn.call("Target.getTargets", serde_json::json!({}))?;
                drop(conn);
                Ok(result
                    .get("targetInfos")
                    .and_then(serde_json::Value::as_array)
                    .and_then(|infos| {
                        infos
                            .iter()
                            .filter(|t| {
                                t.get("type").and_then(serde_json::Value::as_str) == Some("page")
                            })
                            .filter(|t| {
                                t.get("targetId")
                                    .and_then(serde_json::Value::as_str)
                                    .is_some_and(|id| !open.iter().any(|o| o == id))
                            })
                            .min_by_key(|t| {
                                // Prefer the initial blank page.
                                usize::from(
                                    t.get("url").and_then(serde_json::Value::as_str)
                                        != Some("about:blank"),
                                )
                            })
                            .and_then(|t| t.get("targetId").and_then(serde_json::Value::as_str))
                            .map(str::to_string)
                    }))
            })?;
            self.attach_target(opts, &target_id)?;
            return Ok(self.pages.last().expect("just pushed"));
        }
        let addr = self.process.addr().ok_or_else(|| {
            JxError::new(
                ErrorKind::BrowserUnavailable,
                "browser has no DevTools address",
            )
        })?;
        // Same startup race as pipe mode: /json/version can answer
        // before the initial page appears in /json/list, especially
        // when many Chromiums start at once. Poll bounded.
        let target = wait_for_page_target(PAGE_TARGET_TIMEOUT, || {
            let targets = jx_cdp::http::list(addr, Duration::from_secs(1))?;
            // Prefer a blank page target; Chromium may already have one.
            Ok(targets
                .iter()
                .find(|t| t.target_type == "page" && (t.url == "about:blank" || t.url.is_empty()))
                .or_else(|| targets.iter().find(|t| t.target_type == "page"))
                .cloned())
        })?;
        let target = &target;
        let cdp_target = CdpTarget {
            id: target.id.clone(),
            target_type: target.target_type.clone(),
            url: target.url.clone(),
            title: target.title.clone(),
            web_socket_debugger_url: target.web_socket_debugger_url.clone(),
        };
        let conn = CdpConnection::connect_to_target(&cdp_target, addr, Duration::from_secs(5))?;
        let mut page = Page::new(
            target.id.clone(),
            conn,
            opts.policy.clone(),
            opts.navigation_timeout,
            opts.action_timeout,
            self.routes.clone(),
        );
        page.enable_domains()?;
        page.inherit_dialog_policy(self.dialog_policy, self.dialog_prompt_text.clone());
        self.inherit_imported_local_storage(&mut page)?;
        self.pages.push(page);
        self.active_page = self.pages.len() - 1;
        Ok(self.pages.last().expect("just pushed"))
    }

    /// Browser-level DevTools endpoint (address + WS path) for this
    /// session's Chromium. Used by the raw CDP proxy; the address is
    /// loopback and must never be handed to clients directly.
    pub fn cdp_browser_endpoint(&self) -> JxResult<(std::net::SocketAddr, String)> {
        if self.process.is_shared() {
            // The browser-level endpoint controls every context in the
            // shared process; handing it to one tenant would break the
            // isolation context mode does provide.
            return Err(JxError::permission_denied(
                "raw CDP endpoint is not available for context-mode sessions",
            ));
        }
        if self.process.transport() == CdpTransport::Pipe {
            // The raw CDP proxy forwards an external client's
            // WebSocket to Chromium's DevTools socket. Pipe mode
            // deliberately has no such socket; inventing one would
            // undo the point of the transport.
            return Err(JxError::permission_denied(
                "raw CDP endpoint is not available in pipe transport mode (no DevTools TCP listener); use cdp_transport=tcp for Puppeteer/Playwright clients",
            ));
        }
        let addr = self.process.addr().ok_or_else(|| {
            JxError::new(
                ErrorKind::BrowserUnavailable,
                "browser has no DevTools address",
            )
        })?;
        let browser_ws = jx_cdp::http::version(addr, Duration::from_secs(5))?
            .web_socket_debugger_url
            .ok_or_else(|| {
                JxError::new(ErrorKind::Protocol, "browser has no webSocketDebuggerUrl")
            })?;
        let path = browser_ws
            .strip_prefix("ws://")
            .and_then(|rest| rest.find('/').map(|i| &rest[i..]))
            .ok_or_else(|| JxError::new(ErrorKind::Protocol, "unsupported browser ws url"))?
            .to_string();
        Ok((addr, path))
    }

    /// This Chromium's `/json/version` payload (for the
    /// Browserless-compatible discovery endpoint).
    pub fn devtools_version(&self) -> JxResult<jx_cdp::http::DevToolsVersion> {
        match self.process.addr() {
            Some(addr) => jx_cdp::http::version(addr, Duration::from_secs(5)),
            None => {
                // Pipe mode: no /json/version; ask over CDP and map
                // onto the same shape (no webSocketDebuggerUrl —
                // there is no socket to point at).
                let mut conn = self.browser_conn()?;
                let result = conn.call("Browser.getVersion", serde_json::json!({}))?;
                let get = |k: &str| {
                    result
                        .get(k)
                        .and_then(serde_json::Value::as_str)
                        .unwrap_or_default()
                        .to_string()
                };
                Ok(jx_cdp::http::DevToolsVersion {
                    browser: get("product"),
                    protocol_version: get("protocolVersion"),
                    user_agent: get("userAgent"),
                    v8_version: get("jsVersion"),
                    webkit_version: String::new(),
                    web_socket_debugger_url: None,
                })
            }
        }
    }

    /// Enable/disable Fetch SSRF interception on every page we hold a
    /// connection to. Best effort per page: tabs the external CDP
    /// client opened/closed are not in our list.
    pub fn set_fetch_interception(&mut self, enabled: bool) {
        self.watcher_set_interception(enabled);
        for page in &mut self.pages {
            let _ = page.set_fetch_interception(enabled);
        }
    }

    /// Connect to the browser-level CDP endpoint (Target/Browser domains).
    /// Internal use only; external raw-CDP access goes through
    /// `cdp_browser_endpoint`, which refuses context-mode sessions.
    pub(crate) fn browser_conn(&self) -> JxResult<CdpConnection> {
        browser_conn_for(&self.process)
    }

    /// Allow or deny downloads browser-wide for this session. When allowed,
    /// files land in the per-session download directory.
    pub fn set_download_behavior(&mut self, allow: bool) -> JxResult<()> {
        let mut params = serde_json::json!({
            "behavior": if allow { "allow" } else { "deny" },
            "eventsEnabled": true,
        });
        if allow {
            if let Some(dir) = &self.download_dir {
                params["downloadPath"] = serde_json::json!(dir.display().to_string());
            }
        }
        if let Some(ctx) = self.process.context_id() {
            params["browserContextId"] = serde_json::json!(ctx);
        }
        // Headless shell honors the page-level call; full Chromium
        // the browser-level one (which also covers context mode).
        // Apply both; each is best-effort on the other runtime.
        let mut page_params = serde_json::json!({
            "behavior": if allow { "allow" } else { "deny" },
        });
        if allow {
            if let Some(dir) = &self.download_dir {
                page_params["downloadPath"] = serde_json::json!(dir.display().to_string());
            }
        }
        for page in &mut self.pages {
            let _ = page
                .conn
                .call("Page.setDownloadBehavior", page_params.clone());
        }
        if allow {
            let mut conn = self.browser_conn()?;
            conn.call("Browser.setDownloadBehavior", params)?;
            // Keep the connection: the behavior dies with it.
            self.download_conn = Some(conn);
        } else if let Some(mut conn) = self.download_conn.take() {
            let _ = conn.call("Browser.setDownloadBehavior", params);
            conn.close();
        } else {
            let mut conn = self.browser_conn()?;
            conn.call("Browser.setDownloadBehavior", params)?;
        }
        Ok(())
    }

    /// Open an additional tab.
    pub fn new_page(&mut self, opts: &SessionOptions) -> JxResult<()> {
        if self.pages.len() >= MAX_TABS {
            return Err(JxError::new(
                ErrorKind::ResourceExhausted,
                format!("tab limit reached ({MAX_TABS} per session)"),
            ));
        }
        // Create the target first so CDP lists it. Context sessions must
        // create it inside their context, never the default one.
        let mut browser_conn = self.browser_conn()?;
        let mut params = serde_json::json!({ "url": "about:blank" });
        if let Some(ctx) = self.process.context_id() {
            params["browserContextId"] = serde_json::json!(ctx);
        }
        let created = browser_conn.call("Target.createTarget", params)?;
        drop(browser_conn);
        if self.process.is_shared() || self.process.transport() == CdpTransport::Pipe {
            let target_id = created
                .get("targetId")
                .and_then(serde_json::Value::as_str)
                .ok_or_else(|| JxError::new(ErrorKind::Protocol, "createTarget returned no id"))?
                .to_string();
            self.attach_target(opts, &target_id)?;
        } else {
            self.new_page_with(opts)?;
        }
        // Tabs opened later inherit the session's emulation state.
        self.apply_stored_emulation()?;
        let (enabled, max) = self.body_capture;
        if enabled {
            self.active()?.set_body_capture(true, max)?;
        }
        self.record_tab_event(serde_json::json!({
            "type": "tab_opened",
            "tab_id": self.pages.last().map(|p| p.id.to_string()),
            "source": "session",
        }));
        self.sync_watcher_state();
        Ok(())
    }

    /// Set the JavaScript dialog policy for the whole session
    /// (all current tabs; new tabs inherit it). `prompt_text`
    /// replaces any previous one and is never logged or returned.
    pub fn set_dialog_policy(
        &mut self,
        policy: DialogPolicy,
        prompt_text: Option<String>,
    ) -> JxResult<()> {
        if let Some(text) = &prompt_text {
            if text.chars().count() > 4096 {
                return Err(JxError::invalid_argument(
                    "prompt_text must be at most 4096 chars",
                ));
            }
        }
        self.dialog_policy = policy;
        self.dialog_prompt_text = prompt_text;
        for page in &mut self.pages {
            page.set_dialog_policy(policy, self.dialog_prompt_text.clone());
        }
        self.sync_watcher_state();
        self.touch();
        Ok(())
    }

    /// Recent dialogs across the session's tabs, oldest first per
    /// tab, each tagged with its tab id. Bounded per tab.
    pub fn dialogs(&mut self) -> serde_json::Value {
        let mut all = Vec::new();
        let mut dropped = 0u64;
        for page in &mut self.pages {
            let view = page.dialogs();
            dropped += view
                .get("dropped")
                .and_then(serde_json::Value::as_u64)
                .unwrap_or(0);
            if let Some(records) = view.get("dialogs").and_then(serde_json::Value::as_array) {
                for record in records {
                    let mut record = record.clone();
                    record["tab_id"] = serde_json::json!(page.id.to_string());
                    all.push(record);
                }
            }
        }
        serde_json::json!({
            "policy": self.dialog_policy.as_str(),
            "prompt_text_set": self.dialog_prompt_text.is_some(),
            "dialogs": all,
            "dropped": dropped,
        })
    }

    /// Configure opt-in response-body capture for the whole session
    /// (all current tabs; new tabs inherit). Off by default: bodies
    /// can contain secrets the page received, so enabling is an
    /// explicit operator/agent choice at NETWORK permission.
    /// `max_body_bytes` is clamped to the recorder hard cap.
    pub fn set_body_capture(
        &mut self,
        enabled: bool,
        max_body_bytes: Option<usize>,
    ) -> JxResult<serde_json::Value> {
        let max = max_body_bytes
            .unwrap_or(jx_network::recorder::DEFAULT_MAX_BODY_BYTES)
            .clamp(1, jx_network::recorder::MAX_BODY_BYTES);
        self.body_capture = (enabled, max);
        for page in &mut self.pages {
            page.set_body_capture(enabled, max)?;
        }
        self.touch();
        Ok(self.body_capture_state())
    }

    pub fn body_capture_state(&self) -> serde_json::Value {
        serde_json::json!({
            "enabled": self.body_capture.0,
            "max_body_bytes": self.body_capture.1,
            "max_total_body_bytes": jx_network::recorder::MAX_TOTAL_BODY_BYTES,
        })
    }

    /// Downloads in this session's download directory: filename,
    /// size and state only — never a path, and nothing outside the
    /// session directory is ever listed (symlinks and subdirectories
    /// are skipped, the scan and result are bounded).
    /// `*.crdownload` files are Chromium's in-progress downloads.
    pub fn downloads(&mut self) -> serde_json::Value {
        // Pump each page briefly: a download request pauses in Fetch
        // interception until some call reads the socket, so polling
        // the directory alone can wait forever on a paused request.
        for page in &mut self.pages {
            for ev in page.conn.take_buffered_events() {
                page.recorder.handle(&ev);
            }
            for _ in 0..20 {
                match page.conn.next_event(Duration::from_millis(10)) {
                    Ok(Some(ev)) => {
                        page.recorder.handle(&ev);
                    }
                    _ => break,
                }
            }
        }
        const MAX_SCANNED: usize = 1000;
        const MAX_RETURNED: usize = 200;
        let mut files = Vec::new();
        let mut truncated = false;
        if let Some(dir) = &self.download_dir {
            if let Ok(entries) = std::fs::read_dir(dir) {
                for (scanned, entry) in entries.enumerate() {
                    if scanned >= MAX_SCANNED {
                        truncated = true;
                        break;
                    }
                    let Ok(entry) = entry else { continue };
                    // symlink_metadata: a symlink planted in the dir
                    // must not leak metadata about its target.
                    let Ok(meta) = entry.metadata() else { continue };
                    if !meta.file_type().is_file() {
                        continue;
                    }
                    let name = entry.file_name().to_string_lossy().into_owned();
                    let in_progress = name.ends_with(".crdownload");
                    files.push(serde_json::json!({
                        "filename": name,
                        "bytes": meta.len(),
                        "state": if in_progress { "in_progress" } else { "completed" },
                    }));
                }
            }
        }
        files.sort_by(|a, b| {
            a.get("filename")
                .and_then(serde_json::Value::as_str)
                .cmp(&b.get("filename").and_then(serde_json::Value::as_str))
        });
        if files.len() > MAX_RETURNED {
            files.truncate(MAX_RETURNED);
            truncated = true;
        }
        serde_json::json!({ "downloads": files, "truncated": truncated })
    }

    /// The active page, mutably.
    pub fn active(&mut self) -> JxResult<&mut Page> {
        self.pages
            .get_mut(self.active_page)
            .ok_or_else(|| JxError::new(ErrorKind::NotFound, "session has no active page"))
    }

    /// Switch the active tab by id.
    pub fn focus_page(&mut self, id: &str) -> JxResult<()> {
        let idx = self
            .pages
            .iter()
            .position(|p| p.id.as_str() == id || p.target_id == id)
            .ok_or_else(|| JxError::not_found(format!("no tab {id} in session {}", self.id)))?;
        self.active_page = idx;
        self.touch();
        Ok(())
    }

    /// Close a tab (never the last one).
    pub fn close_page(&mut self, id: &str) -> JxResult<()> {
        if self.pages.len() == 1 {
            return Err(JxError::invalid_argument(
                "cannot close the last tab; close the session instead",
            ));
        }
        let idx = self
            .pages
            .iter()
            .position(|p| p.id.as_str() == id || p.target_id == id)
            .ok_or_else(|| JxError::not_found(format!("no tab {id}")))?;
        self.pages[idx]
            .conn
            .send_raw("Page.close", serde_json::json!({}))?;
        let mut closed = self.pages.remove(idx);
        self.retire_page_totals(&mut closed);
        self.record_tab_event(serde_json::json!({
            "type": "tab_closed",
            "tab_id": closed.id.to_string(),
            "source": "session",
        }));
        self.sync_watcher_state();
        if self.active_page >= self.pages.len() {
            self.active_page = self.pages.len() - 1;
        }
        self.touch();
        Ok(())
    }

    /// Mark the session as used now.
    pub fn touch(&mut self) {
        self.last_activity = Instant::now();
    }

    /// Suspend: stop the whole browser process group (SIGSTOP). The
    /// authentication state and browsing context survive; the next
    /// authorized access resumes it automatically (see `Browser::get`).
    /// On platforms without process suspension this is a no-op that does
    /// not claim the session is suspended.
    pub fn suspend(&mut self) -> JxResult<()> {
        // An active page-change watch is polling this browser;
        // SIGSTOP would freeze the probe (and the page) until the
        // watch errored out. Watching counts as activity.
        if self.watches.iter().any(|w| w.is_active()) {
            return Ok(());
        }
        if self.suspended || self.process.is_shared() {
            // SIGSTOP would freeze every context in the shared process.
            return Ok(());
        }
        match jx_platform::process_control::signal_group(self.process.pid(), true) {
            Ok(()) => {
                self.suspended = true;
                Ok(())
            }
            Err(e) if cfg!(not(unix)) => {
                let _ = e;
                Ok(())
            }
            Err(e) => Err(JxError::io(format!(
                "failed to suspend browser {}: {e}",
                self.process.pid()
            ))),
        }
    }

    /// Resume a suspended session.
    pub fn resume(&mut self) -> JxResult<()> {
        if !self.suspended {
            return Ok(());
        }
        jx_platform::process_control::signal_group(self.process.pid(), false)
            .map_err(|e| JxError::io(format!("failed to resume browser: {e}")))?;
        self.suspended = false;
        self.touch();
        Ok(())
    }

    /// Usage snapshot for the resource controller.
    pub fn usage(&self) -> ResourceUsage {
        let rss = self.process.metrics().map(|m| m.rss_mb()).unwrap_or(0.0);
        ResourceUsage {
            rss_mb: rss,
            // Active watches are background activity: the session
            // is not idle while one is polling.
            idle: if self.watches.iter().any(|w| w.is_active()) {
                Duration::ZERO
            } else {
                self.last_activity.elapsed()
            },
            suspended: self.suspended,
        }
    }

    /// Apply one controller plan entry to this session.
    pub fn apply_recommendation(&mut self, rec: jx_resource::Recommendation) -> JxResult<()> {
        match rec {
            jx_resource::Recommendation::Keep => {}
            jx_resource::Recommendation::Suspend => self.suspend()?,
            jx_resource::Recommendation::Close => {
                self.close(Duration::from_secs(5))?;
            }
        }
        Ok(())
    }

    /// Fold a closing tab's network totals into the session's
    /// retired totals.
    pub(crate) fn retire_page_totals(&mut self, page: &mut Page) {
        let t = page.network_totals();
        let r = &mut self.retired_network;
        r.requests = r.requests.saturating_add(t.requests);
        r.responses = r.responses.saturating_add(t.responses);
        r.failed = r.failed.saturating_add(t.failed);
        r.bytes_in = r.bytes_in.saturating_add(t.bytes_in);
        r.bytes_out = r.bytes_out.saturating_add(t.bytes_out);
    }

    /// Gate + count one operation. Called by the manager after
    /// authorization, before the operation runs. Status/usage and
    /// session management are exempt (never counted, never
    /// quota-blocked — a quota-exhausted session must stay
    /// inspectable and closable). Quota refusals count as errors,
    /// not actions.
    pub fn begin_action(&mut self, op: jx_permission::guard::Operation) -> JxResult<()> {
        use jx_permission::guard::Operation::*;
        // Status/usage reads and takeover wait/state polling are
        // never counted or quota-blocked: an agent that exhausted
        // its quota must still be able to wait for its human.
        // (RequestHuman itself is a counted INTERACT action.)
        if matches!(op, GetStatus | ManageSession | GetTakeover | GetWatches) {
            return Ok(());
        }
        let quota = self.counters.quota;
        if let Some(max) = quota.max_actions {
            if self.counters.actions_total >= max {
                self.counters.errors_total = self.counters.errors_total.saturating_add(1);
                return Err(JxError::new(
                    ErrorKind::ResourceExhausted,
                    format!(
                        "session action quota reached ({max} actions); close the session or raise max_actions_per_session"
                    ),
                ));
            }
        }
        if matches!(
            op,
            GetDom
                | GetAccessibilityTree
                | GetInteractiveElements
                | GetCompactPage
                | GetText
                | A11yAudit
                | Extract
        ) {
            if let Some(max) = quota.max_snapshot_bytes {
                let used = self
                    .counters
                    .snapshot_bytes
                    .saturating_add(self.counters.compact_bytes);
                if used >= max {
                    self.counters.errors_total = self.counters.errors_total.saturating_add(1);
                    return Err(JxError::new(
                        ErrorKind::ResourceExhausted,
                        format!(
                            "session snapshot-byte quota reached ({used}/{max} bytes returned); close the session or raise max_snapshot_bytes_per_session"
                        ),
                    ));
                }
            }
        }
        self.counters.actions_total = self.counters.actions_total.saturating_add(1);
        *self
            .counters
            .actions_by_type
            .entry(op.name().to_string())
            .or_default() += 1;
        let tabs = self.pages.len() as u64;
        if tabs > self.counters.tabs_peak {
            self.counters.tabs_peak = tabs;
        }
        Ok(())
    }

    /// Record returned-payload bytes by class. `kind` is one of
    /// `snapshot`, `compact`, `screenshot`, `pdf`. Sizes only.
    pub fn record_returned_bytes(&mut self, kind: &str, bytes: u64) {
        let slot = match kind {
            "snapshot" => &mut self.counters.snapshot_bytes,
            "compact" => &mut self.counters.compact_bytes,
            "screenshot" => &mut self.counters.screenshot_bytes,
            "pdf" => &mut self.counters.pdf_bytes,
            _ => return,
        };
        *slot = slot.saturating_add(bytes);
    }

    /// Record one failed operation.
    pub fn record_error(&mut self) {
        self.counters.errors_total = self.counters.errors_total.saturating_add(1);
    }

    /// Full usage snapshot: stored counters merged with live
    /// network totals (all tabs + retired), duration and tabs.
    pub fn usage_counters(&mut self) -> SessionUsage {
        let mut out = self.counters.clone();
        let mut net = self.retired_network;
        for page in &mut self.pages {
            let t = page.network_totals();
            net.requests = net.requests.saturating_add(t.requests);
            net.responses = net.responses.saturating_add(t.responses);
            net.failed = net.failed.saturating_add(t.failed);
            net.bytes_in = net.bytes_in.saturating_add(t.bytes_in);
            net.bytes_out = net.bytes_out.saturating_add(t.bytes_out);
        }
        out.network_requests = net.requests;
        out.network_responses = net.responses;
        out.network_failed = net.failed;
        out.network_bytes_in = net.bytes_in;
        out.network_bytes_out = net.bytes_out;
        out.duration_ms = self.created_at.elapsed().as_millis() as u64;
        out.tabs_current = self.pages.len() as u64;
        if out.tabs_current > out.tabs_peak {
            out.tabs_peak = out.tabs_current;
            self.counters.tabs_peak = out.tabs_peak;
        }
        out
    }

    /// Reset counters and set a new quota (warm-pool checkout: the
    /// session is re-owned, so its accounting starts fresh).
    pub fn reset_usage(&mut self, quota: UsageQuota) {
        self.counters = SessionUsage {
            quota,
            tabs_peak: self.pages.len() as u64,
            ..SessionUsage::default()
        };
        self.retired_network = Default::default();
        for page in &mut self.pages {
            page.clear_network_log();
        }
    }

    /// Metadata for listing.
    pub fn info(&mut self) -> SessionInfo {
        // Adopt popups / drop page-closed tabs so listings are true.
        self.sync_tabs();
        let tabs = self
            .pages
            .iter_mut()
            .enumerate()
            .map(|(i, p)| {
                let (title, url) = p.title_and_url().unwrap_or_default();
                TabInfo {
                    id: p.id.to_string(),
                    // Session listings are visible to every token holder;
                    // never leak credential-bearing URLs through them.
                    url: jx_network::redact::redact_url(&url),
                    title,
                    is_active: i == self.active_page,
                }
            })
            .collect();
        SessionInfo {
            id: self.id.to_string(),
            owner: self.owner.clone(),
            mode: self.mode,
            isolation: if self.process.is_shared() {
                "context".into()
            } else {
                "process".into()
            },
            transport: self.process.transport().as_str().into(),
            created_at_ms: self
                .created_at
                .elapsed()
                .as_millis()
                .try_into()
                .ok()
                .and_then(|elapsed: u64| now_ms().checked_sub(elapsed))
                .unwrap_or(0),
            tabs,
            suspended: self.suspended,
            usage: self.usage_counters(),
            takeover: self.takeover.info().0,
        }
    }

    /// Capture cookies + current-origin localStorage as a value.
    /// The value is a credential: it restores a logged-in session.
    /// localStorage is captured for the active page's origin only;
    /// cookies are captured for all domains.
    pub fn capture_storage_state(&mut self) -> JxResult<serde_json::Value> {
        let page = self.active()?;
        let cookies = page
            .conn
            .call("Network.getAllCookies", serde_json::json!({}))?
            .get("cookies")
            .cloned()
            .unwrap_or(serde_json::json!([]));
        let origin_state = jx_dom::dom::evaluate(
            &mut page.conn,
            "(() => { const items = {}; try { for (let i = 0; i < localStorage.length; i++) { const k = localStorage.key(i); items[k] = localStorage.getItem(k); } } catch (e) {} return { origin: location.origin, items }; })()",
        )
        .unwrap_or(serde_json::json!({ "origin": null, "items": {} }));
        let mut origins = Vec::new();
        if origin_state
            .get("origin")
            .and_then(serde_json::Value::as_str)
            .is_some_and(|o| o.starts_with("http"))
        {
            origins.push(origin_state);
        }
        Ok(serde_json::json!({
            "version": 1,
            "cookies": cookies,
            "origins": origins,
        }))
    }

    /// Save cookies + current-origin localStorage to `path` (0600).
    pub fn save_storage_state(&mut self, path: &std::path::Path) -> JxResult<()> {
        let state = self.capture_storage_state()?;
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent)?;
            jx_platform::restrict_permissions(parent);
        }
        std::fs::write(path, serde_json::to_string(&state)?)?;
        jx_platform::restrict_file_permissions(path);
        Ok(())
    }

    /// Restore a state file written by [`Session::save_storage_state`].
    pub fn restore_storage_state(&mut self, path: &std::path::Path) -> JxResult<()> {
        let raw = std::fs::read_to_string(path)?;
        let state: serde_json::Value = serde_json::from_str(&raw)
            .map_err(|e| JxError::invalid_argument(format!("invalid auth profile: {e}")))?;
        self.restore_storage_state_value(&state)
    }

    /// Restore a captured storage-state value: cookies immediately,
    /// localStorage via an init script that applies on navigation to
    /// each saved origin.
    pub fn restore_storage_state_value(&mut self, state: &serde_json::Value) -> JxResult<()> {
        let page = self.active()?;
        if let Some(cookies) = state.get("cookies").and_then(serde_json::Value::as_array) {
            // Network.setCookies wants url or domain per cookie; getAllCookies
            // output already carries domain/path. Drop fields it rejects.
            let cleaned: Vec<serde_json::Value> = cookies
                .iter()
                .map(|c| {
                    let mut out = serde_json::Map::new();
                    for k in [
                        "name", "value", "domain", "path", "secure", "httpOnly", "sameSite",
                        "expires",
                    ] {
                        if let Some(v) = c.get(k) {
                            out.insert(k.to_string(), v.clone());
                        }
                    }
                    serde_json::Value::Object(out)
                })
                .collect();
            if !cleaned.is_empty() {
                page.conn.call(
                    "Network.setCookies",
                    serde_json::json!({ "cookies": cleaned }),
                )?;
            }
        }
        if let Some(origins) = state.get("origins").and_then(serde_json::Value::as_array) {
            for entry in origins {
                let Some(origin) = entry.get("origin").and_then(serde_json::Value::as_str) else {
                    continue;
                };
                let items = entry.get("items").cloned().unwrap_or(serde_json::json!({}));
                let script = format!(
                    "(() => {{ if (location.origin !== {}) return; try {{ const items = {}; for (const [k, v] of Object.entries(items)) localStorage.setItem(k, v); }} catch (e) {{}} }})()",
                    serde_json::to_string(origin)?,
                    serde_json::to_string(&items)?,
                );
                page.conn.call(
                    "Page.addScriptToEvaluateOnNewDocument",
                    serde_json::json!({ "source": script }),
                )?;
            }
        }
        Ok(())
    }

    /// Shut the browser down and release resources.
    pub fn close(&mut self, grace: Duration) -> JxResult<()> {
        // A stopped (suspended) process cannot act on SIGTERM; resume the
        // group first so shutdown is graceful instead of grace+SIGKILL.
        let _ = self.resume();
        for watch in &self.watches {
            watch.stop();
        }
        self.stop_tab_watcher();
        for p in &mut self.pages {
            p.conn.close();
        }
        self.pages.clear();
        match &mut self.process {
            SessionProcess::Own(p) => p.shutdown(grace),
            SessionProcess::Shared { context_id, .. } => {
                let context_id = context_id.clone();
                if let Ok(mut conn) = self.browser_conn() {
                    let _ = conn.call(
                        "Target.disposeBrowserContext",
                        serde_json::json!({ "browserContextId": context_id }),
                    );
                }
                Ok(())
            }
        }
    }
}

/// How long session creation waits for Chromium's initial page target
/// to be listed after DevTools starts answering.
const PAGE_TARGET_TIMEOUT: Duration = Duration::from_secs(10);

/// Poll `probe` until it yields a page target or `timeout` passes.
/// Chromium's DevTools endpoint can answer before its first page
/// target is listed, and that gap widens when many browsers start in
/// parallel, so a single listing races startup. Bounded, with the
/// same backoff shape as the DevTools readiness poll in jx-process.
fn wait_for_page_target<T>(
    timeout: Duration,
    mut probe: impl FnMut() -> JxResult<Option<T>>,
) -> JxResult<T> {
    let deadline = Instant::now() + timeout;
    let mut poll = Duration::from_millis(5);
    loop {
        if let Some(target) = probe()? {
            return Ok(target);
        }
        let now = Instant::now();
        if now >= deadline {
            return Err(JxError::new(
                ErrorKind::BrowserUnavailable,
                "browser has no page target",
            ));
        }
        std::thread::sleep(poll.min(deadline - now));
        poll = (poll * 2).min(Duration::from_millis(50));
    }
}

fn now_ms() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

/// Plan recommendations for a set of sessions with one controller.
pub fn plan_sessions(
    controller: &AdaptiveController,
    sessions: &[&Session],
) -> Vec<jx_resource::Recommendation> {
    let usages: Vec<ResourceUsage> = sessions.iter().map(|s| s.usage()).collect();
    controller.plan(&usages)
}

#[cfg(test)]
mod page_target_tests {
    use super::*;

    #[test]
    fn waits_for_a_late_page_target() {
        let mut calls = 0;
        let target = wait_for_page_target(Duration::from_secs(5), || {
            calls += 1;
            Ok(if calls < 4 { None } else { Some("page-1") })
        })
        .expect("late target is found");
        assert_eq!(target, "page-1");
        assert_eq!(calls, 4);
    }

    #[test]
    fn gives_up_bounded_without_a_page_target() {
        let started = Instant::now();
        let err = wait_for_page_target::<()>(Duration::from_millis(60), || Ok(None))
            .expect_err("no target ever appears");
        assert_eq!(err.kind, ErrorKind::BrowserUnavailable);
        assert!(started.elapsed() >= Duration::from_millis(60));
        assert!(started.elapsed() < Duration::from_secs(2));
    }

    #[test]
    fn probe_errors_propagate_immediately() {
        let mut calls = 0;
        let err = wait_for_page_target::<()>(Duration::from_secs(5), || {
            calls += 1;
            Err(JxError::new(ErrorKind::Protocol, "boom"))
        })
        .expect_err("probe error surfaces");
        assert_eq!(err.kind, ErrorKind::Protocol);
        assert_eq!(calls, 1);
    }
}
