//! Browser configuration. Every limit is explicit and configurable.

use serde::{Deserialize, Serialize};
use std::path::PathBuf;

fn default_idle_timeout() -> u64 {
    300
}
fn default_max_sessions() -> usize {
    10
}
fn default_memory_budget() -> u64 {
    2048
}
fn default_nav_timeout() -> u64 {
    30_000
}
fn default_action_timeout() -> u64 {
    10_000
}
fn default_true() -> bool {
    true
}

/// Resource-optimization settings.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct OptimizationConfig {
    /// Master switch for resource optimization: idle suspension, memory
    /// pressure eviction and the warm pool. Dead-session eviction and the
    /// session TTL always run.
    #[serde(default = "default_true")]
    pub enabled: bool,
    /// Seconds idle before suspension. `0` disables idle suspension.
    #[serde(default = "default_idle_timeout")]
    pub idle_session_timeout: u64,
    #[serde(default = "default_max_sessions")]
    pub max_concurrent_sessions: usize,
    /// Soft budget across all browser processes on this runtime.
    #[serde(default = "default_memory_budget")]
    pub memory_budget_mb: u64,
    #[serde(default = "default_true")]
    pub suspend_idle_sessions: bool,
    /// `enabled` or `disabled` (Chromium `--blink-settings=imagesEnabled`).
    /// Disabling images is a compatibility tradeoff; the default keeps
    /// them on.
    #[serde(default = "default_images")]
    pub image_loading: String,
    /// JavaScript is always `enabled` in supported configurations; kept for
    /// forward compatibility and validated at startup.
    #[serde(default = "default_enabled")]
    pub javascript: String,
    /// Disk cache on/off (`--disk-cache-size`). Off is a 1-byte cache.
    #[serde(default = "default_true")]
    pub cache: bool,
    /// Disk cache limit in MB for each browser process.
    #[serde(default)]
    pub cache_max_mb: Option<u64>,
    /// Pre-spawned spare sessions kept ready so `new_session` does not wait
    /// for Chromium startup. Each warm session is a full browser process
    /// with its own fresh profile (roughly 60-80 MB PSS for the headless
    /// shell), held in addition to `max_concurrent_sessions` live ones.
    /// `0` (default) disables the pool; long-lived servers (MCP, REST)
    /// benefit most, one-shot CLI runs should leave it off.
    #[serde(default)]
    pub warm_pool_size: usize,
    /// Hard lifetime cap for a session in seconds, enforced by the
    /// manager's reaper regardless of activity. `0` (default) disables it;
    /// set it on shared servers so a forgotten session cannot hold a
    /// browser process and profile forever.
    #[serde(default)]
    pub session_ttl_seconds: u64,
}

fn default_images() -> String {
    "enabled".into()
}
fn default_enabled() -> String {
    "enabled".into()
}

impl Default for OptimizationConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            idle_session_timeout: default_idle_timeout(),
            max_concurrent_sessions: default_max_sessions(),
            memory_budget_mb: default_memory_budget(),
            suspend_idle_sessions: true,
            image_loading: default_images(),
            javascript: default_enabled(),
            cache: true,
            cache_max_mb: None,
            warm_pool_size: 0,
            session_ttl_seconds: 0,
        }
    }
}

/// Network security policy applied to navigations.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct NetworkPolicy {
    /// Refuse requests to private/loopback/link-local IPs and metadata hosts.
    #[serde(default = "default_true")]
    pub block_private_addresses: bool,
    /// Allowlist of domain suffixes. When non-empty, everything else is blocked.
    #[serde(default)]
    pub allowed_domains: Vec<String>,
    /// Denylist of domain suffixes.
    #[serde(default)]
    pub blocked_domains: Vec<String>,
    /// Extra URLs that may reach private addresses (explicit opt-in).
    #[serde(default)]
    pub allow_private_urls: Vec<String>,
    /// Forward-proxy URL Chromium should use (`--proxy-server`). When set,
    /// the SSRF policy becomes proxy-aware: the proxy resolves hostnames,
    /// so local DNS answers (often synthetic behind a proxy) are not
    /// trusted for the private-address check. Literal private IPs,
    /// metadata hosts, localhost/internal names, the blocklist and the
    /// allowlist are still enforced. Also auto-detected from a
    /// `--proxy-server` extra_arg.
    #[serde(default)]
    pub proxy_url: Option<String>,
}

impl Default for NetworkPolicy {
    fn default() -> Self {
        Self {
            block_private_addresses: true,
            allowed_domains: Vec::new(),
            blocked_domains: Vec::new(),
            allow_private_urls: Vec::new(),
            proxy_url: None,
        }
    }
}

/// One scoped API token for `serve` (multi-tenancy). The token itself
/// is never stored: config carries its SHA-256 hex digest, so a leaked
/// config does not leak usable credentials. Generate with
/// `printf %s "$TOKEN" | sha256sum`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ApiTokenConfig {
    /// Principal name; becomes the session owner for this token.
    pub name: String,
    /// SHA-256 hex digest (64 chars) of the bearer token.
    pub token_sha256: String,
    /// Permission ceiling for sessions this token creates.
    #[serde(default = "default_ceiling")]
    pub permission: String,
    /// Max live sessions for this principal. `None` = global cap only.
    #[serde(default)]
    pub max_sessions: Option<usize>,
    /// Domain allowlist intersected with the global network policy.
    #[serde(default)]
    pub allowed_domains: Vec<String>,
    /// Per-session TTL cap in seconds for this principal.
    #[serde(default)]
    pub session_ttl_seconds: Option<u64>,
    /// Per-session countable-action quota for this principal.
    /// Intersected with the global `max_actions_per_session`.
    #[serde(default)]
    pub max_actions_per_session: Option<u64>,
    /// Per-session snapshot+compact returned-bytes quota for this
    /// principal. Intersected with the global
    /// `max_snapshot_bytes_per_session`.
    #[serde(default)]
    pub max_snapshot_bytes_per_session: Option<u64>,
    /// Per-principal REST request rate (token bucket refill).
    /// Intersected with the global `rate_limit.requests_per_minute`
    /// (stricter wins). `None` = global only.
    #[serde(default)]
    pub rate_limit_per_minute: Option<u64>,
    /// Per-principal burst capacity. Intersected with the global
    /// `rate_limit.burst`. `None` = global only.
    #[serde(default)]
    pub rate_limit_burst: Option<u64>,
}

fn default_ceiling() -> String {
    "INTERACT".into()
}

/// An authenticated principal on the network surfaces (REST and
/// remote MCP). The legacy single token (and no-token loopback mode)
/// is the unrestricted operator; a scoped token is confined to its
/// name, ceiling, quota, domains and TTL on every surface — remote
/// MCP must not exceed REST privileges.
#[derive(Debug, Clone, PartialEq)]
pub enum Principal {
    Operator,
    Scoped(ApiTokenConfig),
}

impl Principal {
    pub fn is_operator(&self) -> bool {
        matches!(self, Principal::Operator)
    }

    /// Audit/owner name: `operator` or the scoped token's name.
    pub fn name(&self) -> &str {
        match self {
            Principal::Operator => "operator",
            Principal::Scoped(t) => &t.name,
        }
    }

    /// Permission ceiling for sessions this principal creates.
    pub fn ceiling(&self) -> crate::Permission {
        match self {
            Principal::Operator => crate::Permission::Admin,
            Principal::Scoped(t) => {
                crate::Permission::parse(&t.permission).unwrap_or(crate::Permission::Interact)
            }
        }
    }

    /// Operator token, or a scoped token with an ADMIN ceiling: the
    /// admin/human surface (audit log, config reload, takeover
    /// input/completion).
    pub fn is_admin(&self) -> bool {
        self.is_operator() || self.ceiling() == crate::Permission::Admin
    }
}

/// Owner/agent names end up in listings, the viewer and path
/// components; keep them to a boring charset and length so they can
/// never carry markup, log injection or path traversal, whatever
/// the client sends.
pub fn validate_owner(owner: &str) -> crate::JxResult<()> {
    if owner.is_empty()
        || owner.len() > 64
        || !owner
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-' | '@'))
    {
        return Err(crate::JxError::invalid_argument(
            "owner must be 1-64 chars of [A-Za-z0-9._@-]",
        ));
    }
    Ok(())
}

/// REST rate limiting (token buckets). Defaults are flood brakes,
/// not tight quotas: a busy agent loop stays well under them, while
/// a runaway client or credential-stuffing source hits an explicit
/// `429` with `Retry-After` instead of unbounded threads/sessions.
/// `0` disables that bucket (explicit operator choice).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RateLimitConfig {
    /// Sustained requests/minute per authenticated principal
    /// (operator counts as one principal). Default 3000 (50/s).
    #[serde(default = "default_rate_per_minute")]
    pub requests_per_minute: u64,
    /// Burst capacity per principal. Default 300.
    #[serde(default = "default_rate_burst")]
    pub burst: u64,
    /// Sustained requests/minute per client IP (after trusted-proxy
    /// resolution). Default 6000.
    #[serde(default = "default_ip_rate_per_minute")]
    pub per_ip_requests_per_minute: u64,
    /// Burst capacity per client IP. Default 600.
    #[serde(default = "default_ip_rate_burst")]
    pub per_ip_burst: u64,
    /// Failed-auth attempts/minute per client IP before further
    /// failures answer `429` instead of `403`. Default 30.
    #[serde(default = "default_auth_failures_per_minute")]
    pub auth_failures_per_minute: u64,
    /// Burst capacity for failed auth. Default 10.
    #[serde(default = "default_auth_failure_burst")]
    pub auth_failure_burst: u64,
}

fn default_rate_per_minute() -> u64 {
    3000
}
fn default_rate_burst() -> u64 {
    300
}
fn default_ip_rate_per_minute() -> u64 {
    6000
}
fn default_ip_rate_burst() -> u64 {
    600
}
fn default_auth_failures_per_minute() -> u64 {
    30
}
fn default_auth_failure_burst() -> u64 {
    10
}

impl Default for RateLimitConfig {
    fn default() -> Self {
        Self {
            requests_per_minute: default_rate_per_minute(),
            burst: default_rate_burst(),
            per_ip_requests_per_minute: default_ip_rate_per_minute(),
            per_ip_burst: default_ip_rate_burst(),
            auth_failures_per_minute: default_auth_failures_per_minute(),
            auth_failure_burst: default_auth_failure_burst(),
        }
    }
}

/// Audit log: who/what/when/outcome for REST and MCP calls, never
/// content (no bodies, headers, tokens, typed text, raw URLs).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AuditConfig {
    /// Record audit entries. Default on; the ring is small and the
    /// entries are content-free.
    #[serde(default = "default_true")]
    pub enabled: bool,
    /// In-memory ring capacity (oldest rotated out, counted).
    /// Default 1000, max 100000.
    #[serde(default = "default_audit_capacity")]
    pub capacity: usize,
    /// Optional append-only JSONL file sink (`0600` on Unix).
    #[serde(default)]
    pub file: Option<PathBuf>,
    /// Rotate the file to `<file>.1` past this size. Default
    /// 16 MiB; `0` disables rotation (operator-managed).
    #[serde(default = "default_audit_file_max_bytes")]
    pub file_max_bytes: u64,
}

fn default_audit_capacity() -> usize {
    1000
}
fn default_audit_file_max_bytes() -> u64 {
    16 * 1024 * 1024
}

impl Default for AuditConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            capacity: default_audit_capacity(),
            file: None,
            file_max_bytes: default_audit_file_max_bytes(),
        }
    }
}

/// Page change watching + webhook delivery.
///
/// Watches poll a locator/text/URL condition in the background and
/// record change events (hashes, never page content unless the
/// caller explicitly opted into bounded text). Webhook delivery is
/// an egress surface, so it is operator-gated twice over: the
/// destination host must match `webhook_allowed_hosts`, and payloads
/// are HMAC-SHA256 signed with a secret read from the environment
/// variable named by `webhook_secret_env` (the secret itself never
/// lives in config, logs, or API responses). With no allowlist
/// entries, webhook watches are refused outright.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct WatchConfig {
    /// Hosts a watch webhook may POST to. Entries are `host`,
    /// `host:port`, `*.example.com`, or `*.example.com:port`
    /// (wildcard matches subdomains, not the apex). An exact entry
    /// is also the explicit opt-in that lets a destination resolve
    /// to a private/loopback address (e.g. `"127.0.0.1:8123"` for a
    /// local receiver); wildcard entries never waive the
    /// private-address block, and cloud metadata destinations are
    /// always refused. Empty (default) = webhooks disabled.
    #[serde(default)]
    pub webhook_allowed_hosts: Vec<String>,
    /// Environment variable holding the webhook HMAC secret
    /// (at least 16 chars when a webhook watch starts). Read at
    /// delivery time, so rotating the variable rotates signing.
    #[serde(default = "default_webhook_secret_env")]
    pub webhook_secret_env: String,
    /// Per-attempt webhook delivery timeout. Default 5000 ms.
    #[serde(default = "default_webhook_timeout_ms")]
    pub webhook_timeout_ms: u64,
}

fn default_webhook_secret_env() -> String {
    "JX_WATCH_WEBHOOK_SECRET".into()
}
fn default_webhook_timeout_ms() -> u64 {
    5000
}

impl Default for WatchConfig {
    fn default() -> Self {
        Self {
            webhook_allowed_hosts: Vec::new(),
            webhook_secret_env: default_webhook_secret_env(),
            webhook_timeout_ms: default_webhook_timeout_ms(),
        }
    }
}

/// How JX Browser talks CDP to Chromium.
///
/// `tcp` (default): Chromium listens on an unauthenticated loopback
/// DevTools port; any same-user local process that finds the port
/// controls the session. `pipe`: Chromium is spawned with
/// `--remote-debugging-pipe` and CDP runs over inherited file
/// descriptors 3/4 — no listening socket at all, so there is no port
/// for another local process to connect to. Pipe mode is Unix-only
/// and incompatible with the raw CDP endpoint (which proxies the TCP
/// DevTools socket to external Puppeteer/Playwright clients).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum CdpTransport {
    #[default]
    Tcp,
    Pipe,
}

impl CdpTransport {
    pub fn as_str(&self) -> &'static str {
        match self {
            CdpTransport::Tcp => "tcp",
            CdpTransport::Pipe => "pipe",
        }
    }
    pub fn parse(s: &str) -> Option<Self> {
        match s {
            "tcp" => Some(CdpTransport::Tcp),
            "pipe" => Some(CdpTransport::Pipe),
            _ => None,
        }
    }
}

/// Top-level configuration, serializable to `jx-browser.json`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct BrowserConfig {
    #[serde(default)]
    pub optimization: OptimizationConfig,
    #[serde(default)]
    pub network: NetworkPolicy,
    /// Explicit Chromium executable. Discovery is used when absent.
    #[serde(default)]
    pub executable: Option<PathBuf>,
    #[serde(default)]
    pub no_sandbox: bool,
    #[serde(default = "default_nav_timeout")]
    pub navigation_timeout_ms: u64,
    #[serde(default = "default_action_timeout")]
    pub action_timeout_ms: u64,
    /// Root directory for profiles, downloads and session metadata.
    #[serde(default)]
    pub data_dir: Option<PathBuf>,
    /// Extra Chromium switches.
    #[serde(default)]
    pub extra_args: Vec<String>,
    /// Expose the Browserless-compatible raw CDP endpoint (`/cdp`,
    /// `/json/version`, `/v1/sessions/{id}/cdp`) on the REST server.
    /// Default off: a raw CDP client has full control of its session
    /// and the SSRF Fetch interception is disabled for that session
    /// while attached, so this is an explicit operator opt-in for
    /// trusted Puppeteer/Playwright clients.
    #[serde(default)]
    pub cdp_endpoint_enabled: bool,
    /// CDP transport: `tcp` (default, loopback DevTools port) or
    /// `pipe` (`--remote-debugging-pipe`, no listening socket;
    /// Unix-only, incompatible with `cdp_endpoint_enabled`).
    #[serde(default)]
    pub cdp_transport: CdpTransport,
    /// Serve remote MCP (Streamable HTTP) at `POST /mcp` on the
    /// REST server (`serve`, and the MCP viewer's HTTP surface).
    /// Default on: the endpoint is behind exactly the REST auth
    /// (operator/scoped bearer tokens, rate limits, audit), and a
    /// scoped token gets no more privilege over MCP than over REST.
    /// Set false to expose REST only. Live-reloadable.
    #[serde(default = "default_true")]
    pub mcp_http_enabled: bool,
    /// Scoped per-agent API tokens for `serve`. When non-empty, a token
    /// matching one of these authenticates as that principal (owner
    /// forced to its name, ceiling/quota/domains/TTL enforced); the
    /// legacy single token (env/CLI) remains an unrestricted operator
    /// credential. Revoke by removing the entry and restarting.
    #[serde(default)]
    pub api_tokens: Vec<ApiTokenConfig>,
    /// Global per-session countable-action quota (all surfaces).
    /// `None` = unlimited. Scoped-token quotas intersect with this.
    #[serde(default)]
    pub max_actions_per_session: Option<u64>,
    /// Global per-session snapshot+compact returned-bytes quota.
    /// `None` = unlimited. Scoped-token quotas intersect with this.
    #[serde(default)]
    pub max_snapshot_bytes_per_session: Option<u64>,
    /// REST rate limiting (token buckets per principal and per IP).
    #[serde(default)]
    pub rate_limit: RateLimitConfig,
    /// Audit log settings (ring + optional JSONL file).
    #[serde(default)]
    pub audit: AuditConfig,
    /// Reverse proxies whose `X-Forwarded-For` / `X-Forwarded-Proto`
    /// headers may be believed, as IPs or CIDRs (e.g. `"127.0.0.1"`,
    /// `"10.0.0.0/8"`). Empty (default) = forwarded headers are
    /// always ignored, so clients cannot spoof their source IP.
    /// Only list proxies that overwrite (not append-trust) these
    /// headers. Native TLS is deliberately not implemented; see
    /// docs/deployment for the reverse-proxy setup.
    #[serde(default)]
    pub trusted_proxies: Vec<String>,
    /// When true, requests arriving via a trusted proxy must carry
    /// `X-Forwarded-Proto: https` or they are refused. Direct
    /// (non-proxy) requests are unaffected. Default false.
    #[serde(default)]
    pub require_forwarded_https: bool,
    /// Page change watching + webhook allowlist/signing.
    #[serde(default)]
    pub watch: WatchConfig,
}

impl Default for BrowserConfig {
    fn default() -> Self {
        Self {
            optimization: OptimizationConfig::default(),
            network: NetworkPolicy::default(),
            executable: None,
            no_sandbox: false,
            navigation_timeout_ms: default_nav_timeout(),
            action_timeout_ms: default_action_timeout(),
            data_dir: None,
            extra_args: Vec::new(),
            cdp_endpoint_enabled: false,
            cdp_transport: CdpTransport::Tcp,
            mcp_http_enabled: true,
            api_tokens: Vec::new(),
            max_actions_per_session: None,
            max_snapshot_bytes_per_session: None,
            rate_limit: RateLimitConfig::default(),
            audit: AuditConfig::default(),
            trusted_proxies: Vec::new(),
            require_forwarded_https: false,
            watch: WatchConfig::default(),
        }
    }
}

/// One `watch.webhook_allowed_hosts` entry: `host`, `host:port`,
/// `*.suffix`, or `*.suffix:port`. Hosts are bare names or IP
/// literals (IPv6 in brackets, e.g. `[::1]:8123`).
fn valid_webhook_host_entry(entry: &str) -> bool {
    let entry = entry.trim();
    if entry.is_empty() || entry.len() > 320 || entry.contains(char::is_whitespace) {
        return false;
    }
    let (host, port) = if let Some(rest) = entry.strip_prefix('[') {
        let Some((ip, tail)) = rest.split_once(']') else {
            return false;
        };
        if ip.parse::<std::net::Ipv6Addr>().is_err() {
            return false;
        }
        match tail.strip_prefix(':') {
            Some(p) => (ip, Some(p)),
            None if tail.is_empty() => (ip, None),
            None => return false,
        }
    } else {
        match entry.rsplit_once(':') {
            Some((h, p)) if !h.contains(':') => (h, Some(p)),
            _ => (entry, None),
        }
    };
    if let Some(p) = port {
        if p.parse::<u16>().map(|n| n == 0).unwrap_or(true) {
            return false;
        }
    }
    let host = host.strip_prefix("*.").unwrap_or(host);
    if host.is_empty()
        || host.starts_with('.')
        || host.ends_with('.')
        || host.contains("..")
        || host.contains('/')
        || host.contains('@')
        || host.contains('*')
    {
        return false;
    }
    host.chars()
        .all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '-' | '_' | ':'))
}

impl ApiTokenConfig {
    /// This token's per-session usage quota.
    pub fn usage_quota(&self) -> crate::UsageQuota {
        crate::UsageQuota {
            max_actions: self.max_actions_per_session,
            max_snapshot_bytes: self.max_snapshot_bytes_per_session,
        }
    }
}

impl BrowserConfig {
    /// The global per-session usage quota from config.
    pub fn usage_quota(&self) -> crate::UsageQuota {
        crate::UsageQuota {
            max_actions: self.max_actions_per_session,
            max_snapshot_bytes: self.max_snapshot_bytes_per_session,
        }
    }

    /// Validate cross-field invariants. Returns a human-readable error.
    pub fn validate(&self) -> Result<(), String> {
        let o = &self.optimization;
        if o.max_concurrent_sessions == 0 {
            return Err("optimization.max_concurrent_sessions must be >= 1".into());
        }
        if o.memory_budget_mb < 64 {
            return Err("optimization.memory_budget_mb must be >= 64".into());
        }
        if o.javascript != "enabled" {
            return Err(
                "optimization.javascript must be \"enabled\": JX Browser does not disable JavaScript"
                    .into(),
            );
        }
        if o.image_loading != "enabled" && o.image_loading != "disabled" {
            return Err("optimization.image_loading must be \"enabled\" or \"disabled\"".into());
        }
        if self.cdp_transport == CdpTransport::Pipe && self.cdp_endpoint_enabled {
            return Err(
                "cdp_transport=pipe is incompatible with cdp_endpoint_enabled: the raw CDP endpoint proxies Chromium's TCP DevTools socket, which pipe mode removes"
                    .into(),
            );
        }
        if self.navigation_timeout_ms == 0 || self.action_timeout_ms == 0 {
            return Err("timeouts must be > 0".into());
        }
        // Upper bounds: a config typo must not become a spawn storm or an
        // effectively unbounded wait. Generous, but finite.
        if o.max_concurrent_sessions > 256 {
            return Err("optimization.max_concurrent_sessions must be <= 256".into());
        }
        if o.warm_pool_size > 64 {
            return Err("optimization.warm_pool_size must be <= 64".into());
        }
        if o.idle_session_timeout > 86_400 {
            return Err("optimization.idle_session_timeout must be <= 86400 (24h)".into());
        }
        if o.session_ttl_seconds > 604_800 {
            return Err("optimization.session_ttl_seconds must be <= 604800 (7d)".into());
        }
        if o.memory_budget_mb > 1_048_576 {
            return Err("optimization.memory_budget_mb must be <= 1048576".into());
        }
        if self.navigation_timeout_ms > 600_000 || self.action_timeout_ms > 600_000 {
            return Err("timeouts must be <= 600000 ms (10 min)".into());
        }
        for (what, v, cap) in [
            (
                "max_actions_per_session",
                self.max_actions_per_session,
                10_000_000u64,
            ),
            (
                "max_snapshot_bytes_per_session",
                self.max_snapshot_bytes_per_session,
                1_099_511_627_776u64,
            ),
        ] {
            if v == Some(0) || v.is_some_and(|n| n > cap) {
                return Err(format!("{what} must be between 1 and {cap}"));
            }
        }
        for t in &self.api_tokens {
            if t.name.is_empty()
                || t.name.len() > 64
                || !t
                    .name
                    .chars()
                    .all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-' | '@'))
            {
                return Err(format!("invalid api_tokens name {:?}", t.name));
            }
            if t.token_sha256.len() != 64 || !t.token_sha256.chars().all(|c| c.is_ascii_hexdigit())
            {
                return Err(format!(
                    "api_tokens[{}].token_sha256 must be 64 hex chars (sha256 of the token)",
                    t.name
                ));
            }
            if crate::Permission::parse(&t.permission).is_none() {
                return Err(format!(
                    "api_tokens[{}].permission must be READ/INTERACT/DOWNLOAD/NETWORK/ADMIN",
                    t.name
                ));
            }
            for (what, v, cap) in [
                (
                    "rate_limit_per_minute",
                    t.rate_limit_per_minute,
                    1_000_000u64,
                ),
                ("rate_limit_burst", t.rate_limit_burst, 100_000),
            ] {
                if v == Some(0) || v.is_some_and(|n| n > cap) {
                    return Err(format!(
                        "api_tokens[{}].{what} must be between 1 and {cap}",
                        t.name
                    ));
                }
            }
            if t.max_sessions == Some(0) {
                return Err(format!("api_tokens[{}].max_sessions must be >= 1", t.name));
            }
            for (what, v, cap) in [
                (
                    "max_actions_per_session",
                    t.max_actions_per_session,
                    10_000_000u64,
                ),
                (
                    "max_snapshot_bytes_per_session",
                    t.max_snapshot_bytes_per_session,
                    1_099_511_627_776u64,
                ),
            ] {
                if v == Some(0) || v.is_some_and(|n| n > cap) {
                    return Err(format!(
                        "api_tokens[{}].{what} must be between 1 and {cap}",
                        t.name
                    ));
                }
            }
        }
        // Rate-limit bounds: 0 disables a bucket explicitly; anything
        // else must be finite and sane (a typo must not become a
        // self-DoS or an effectively-unlimited bucket).
        for (what, v, cap) in [
            (
                "rate_limit.requests_per_minute",
                self.rate_limit.requests_per_minute,
                1_000_000u64,
            ),
            ("rate_limit.burst", self.rate_limit.burst, 100_000),
            (
                "rate_limit.per_ip_requests_per_minute",
                self.rate_limit.per_ip_requests_per_minute,
                1_000_000,
            ),
            (
                "rate_limit.per_ip_burst",
                self.rate_limit.per_ip_burst,
                100_000,
            ),
            (
                "rate_limit.auth_failures_per_minute",
                self.rate_limit.auth_failures_per_minute,
                100_000,
            ),
            (
                "rate_limit.auth_failure_burst",
                self.rate_limit.auth_failure_burst,
                10_000,
            ),
        ] {
            if v > cap {
                return Err(format!("{what} must be <= {cap} (0 disables the bucket)"));
            }
        }
        if (self.rate_limit.requests_per_minute == 0) != (self.rate_limit.burst == 0)
            || (self.rate_limit.per_ip_requests_per_minute == 0)
                != (self.rate_limit.per_ip_burst == 0)
            || (self.rate_limit.auth_failures_per_minute == 0)
                != (self.rate_limit.auth_failure_burst == 0)
        {
            return Err(
                "rate_limit rate and burst must both be 0 (disabled) or both be >= 1".into(),
            );
        }
        if self.audit.capacity == 0 || self.audit.capacity > 100_000 {
            return Err("audit.capacity must be between 1 and 100000".into());
        }
        if self.audit.file_max_bytes > 1_099_511_627_776 {
            return Err("audit.file_max_bytes must be <= 1099511627776 (1 TiB)".into());
        }
        if self.trusted_proxies.len() > 64 {
            return Err("trusted_proxies must list at most 64 entries".into());
        }
        for proxy in &self.trusted_proxies {
            if crate::hardening::IpNet::parse(proxy).is_none() {
                return Err(format!(
                    "invalid trusted_proxies entry {proxy:?}: use an IP or CIDR like \"127.0.0.1\" or \"10.0.0.0/8\""
                ));
            }
        }
        if self.require_forwarded_https && self.trusted_proxies.is_empty() {
            return Err(
                "require_forwarded_https needs trusted_proxies: without a trusted proxy the forwarded proto cannot be believed"
                    .into(),
            );
        }
        {
            let mut names = std::collections::HashSet::new();
            let mut digests = std::collections::HashSet::new();
            for t in &self.api_tokens {
                if !names.insert(t.name.as_str()) {
                    return Err(format!("duplicate api_tokens name {:?}", t.name));
                }
                if !digests.insert(t.token_sha256.to_ascii_lowercase()) {
                    return Err(format!(
                        "api_tokens[{}].token_sha256 duplicates another token",
                        t.name
                    ));
                }
            }
            if self.api_tokens.len() > 256 {
                return Err("api_tokens must list at most 256 entries".into());
            }
        }
        for domain in self
            .network
            .allowed_domains
            .iter()
            .chain(self.network.blocked_domains.iter())
            .chain(
                self.api_tokens
                    .iter()
                    .flat_map(|t| t.allowed_domains.iter()),
            )
        {
            let d = domain.trim();
            if d.is_empty()
                || d.contains(char::is_whitespace)
                || d.contains('/')
                || d.contains(':')
                || d.starts_with('.')
                || d.ends_with('.')
                || d.contains("..")
            {
                return Err(format!(
                    "invalid domain entry {domain:?}: use a bare host suffix like \"example.com\""
                ));
            }
        }

        if self.watch.webhook_allowed_hosts.len() > 64 {
            return Err("watch.webhook_allowed_hosts must list at most 64 entries".into());
        }
        for entry in &self.watch.webhook_allowed_hosts {
            if !valid_webhook_host_entry(entry) {
                return Err(format!(
                    "invalid watch.webhook_allowed_hosts entry {entry:?}: use \"host\", \"host:port\", \"*.example.com\" or \"*.example.com:port\""
                ));
            }
        }
        if self.watch.webhook_secret_env.is_empty()
            || self.watch.webhook_secret_env.len() > 128
            || !self
                .watch
                .webhook_secret_env
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || c == '_')
        {
            return Err(
                "watch.webhook_secret_env must be an environment variable name (letters, digits, underscore)"
                    .into(),
            );
        }
        if self.watch.webhook_timeout_ms == 0 || self.watch.webhook_timeout_ms > 30_000 {
            return Err("watch.webhook_timeout_ms must be between 1 and 30000".into());
        }
        // extra_args is operator-supplied, but these switches would silently
        // undo the runtime's isolation guarantees (unauthenticated CDP on
        // the LAN, another user's real profile, web security off). The
        // manager sets them itself; refuse overrides rather than letting
        // Chromium's last-switch-wins decide.
        const DENIED: &[&str] = &[
            "--remote-debugging-address",
            "--remote-debugging-port",
            "--remote-debugging-pipe",
            "--user-data-dir",
            "--disable-web-security",
            "--allow-running-insecure-content",
            "--ignore-certificate-errors",
            "--no-sandbox",
            "--disable-setuid-sandbox",
            "--headless",
            "--load-extension",
            "--disable-extensions-except",
        ];
        for arg in &self.extra_args {
            let name = arg.split('=').next().unwrap_or(arg);
            if DENIED.contains(&name) {
                return Err(format!(
                    "extra_args may not set {name}: it would override JX Browser's isolation guarantees (use no_sandbox config for the sandbox)"
                ));
            }
            if !arg.starts_with("--") {
                return Err(format!(
                    "extra_args entries must be Chromium switches starting with --, got {arg:?}"
                ));
            }
        }
        Ok(())
    }

    /// Parse from JSON, rejecting unknown fields so typos are surfaced.
    pub fn from_json(json: &str) -> Result<Self, String> {
        let cfg: BrowserConfig =
            serde_json::from_str(json).map_err(|e| format!("invalid config: {e}"))?;
        cfg.validate().map(|_| cfg)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn usage_quota_config_validates_and_intersects() {
        let bad = BrowserConfig {
            max_actions_per_session: Some(0),
            ..BrowserConfig::default()
        };
        assert!(bad.validate().is_err());
        let c = BrowserConfig {
            max_actions_per_session: Some(100),
            max_snapshot_bytes_per_session: Some(1_000_000),
            ..BrowserConfig::default()
        };
        assert!(c.validate().is_ok());
        let global = c.usage_quota();
        let token = crate::UsageQuota {
            max_actions: Some(10),
            max_snapshot_bytes: None,
        };
        let merged = global.intersect(token);
        assert_eq!(merged.max_actions, Some(10));
        assert_eq!(merged.max_snapshot_bytes, Some(1_000_000));
        // Token quota fields parse from config JSON.
        let parsed: BrowserConfig = serde_json::from_str(
            r#"{"api_tokens":[{"name":"a","token_sha256":"aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa","max_actions_per_session":5}]}"#,
        )
        .unwrap();
        assert_eq!(parsed.api_tokens[0].usage_quota().max_actions, Some(5));
        assert!(parsed.validate().is_ok());
    }

    #[test]
    fn hardening_config_validates() {
        let c = BrowserConfig::default();
        assert_eq!(c.rate_limit.requests_per_minute, 3000);
        assert_eq!(c.rate_limit.auth_failure_burst, 10);
        assert!(c.audit.enabled);
        assert_eq!(c.audit.capacity, 1000);
        // Rate/burst must be paired; 0/0 disables explicitly.
        assert!(
            BrowserConfig::from_json(r#"{"rate_limit":{"requests_per_minute":0,"burst":0}}"#)
                .is_ok()
        );
        assert!(
            BrowserConfig::from_json(r#"{"rate_limit":{"requests_per_minute":0,"burst":5}}"#)
                .is_err()
        );
        assert!(BrowserConfig::from_json(r#"{"audit":{"capacity":0}}"#).is_err());
        assert!(BrowserConfig::from_json(r#"{"trusted_proxies":["bogus"]}"#).is_err());
        assert!(
            BrowserConfig::from_json(r#"{"trusted_proxies":["10.0.0.0/8","127.0.0.1"]}"#).is_ok()
        );
        // require_forwarded_https without a trusted proxy is a
        // contradiction (the header could never be believed).
        assert!(BrowserConfig::from_json(r#"{"require_forwarded_https":true}"#).is_err());
        // Duplicate token names/digests rejected (rotation safety).
        let digest = "a".repeat(64);
        let dup_name = format!(
            r#"{{"api_tokens":[{{"name":"a","token_sha256":"{digest}"}},{{"name":"a","token_sha256":"{}"}}]}}"#,
            "b".repeat(64)
        );
        assert!(BrowserConfig::from_json(&dup_name).is_err());
        let dup_digest = format!(
            r#"{{"api_tokens":[{{"name":"a","token_sha256":"{digest}"}},{{"name":"b","token_sha256":"{digest}"}}]}}"#
        );
        assert!(BrowserConfig::from_json(&dup_digest).is_err());
        // Per-token rate limits parse and validate.
        let ok = format!(
            r#"{{"api_tokens":[{{"name":"a","token_sha256":"{digest}","rate_limit_per_minute":60,"rate_limit_burst":5}}]}}"#
        );
        let parsed = BrowserConfig::from_json(&ok).unwrap();
        assert_eq!(parsed.api_tokens[0].rate_limit_burst, Some(5));
    }

    #[test]
    fn watch_config_validates() {
        let c = BrowserConfig::default();
        assert!(c.watch.webhook_allowed_hosts.is_empty());
        assert_eq!(c.watch.webhook_secret_env, "JX_WATCH_WEBHOOK_SECRET");
        assert!(BrowserConfig::from_json(
            r#"{"watch":{"webhook_allowed_hosts":["hooks.example.com","*.example.com:8443","127.0.0.1:8123","[::1]:8123"]}}"#
        )
        .is_ok());
        for bad in [
            r#"{"watch":{"webhook_allowed_hosts":["https://hooks.example.com"]}}"#,
            r#"{"watch":{"webhook_allowed_hosts":["hooks.example.com:0"]}}"#,
            r#"{"watch":{"webhook_allowed_hosts":["*."]}}"#,
            r#"{"watch":{"webhook_allowed_hosts":["user@hooks.example.com"]}}"#,
            r#"{"watch":{"webhook_secret_env":"not a name"}}"#,
            r#"{"watch":{"webhook_timeout_ms":0}}"#,
            r#"{"watch":{"webhook_timeout_ms":99999}}"#,
        ] {
            assert!(BrowserConfig::from_json(bad).is_err(), "{bad}");
        }
    }

    #[test]
    fn defaults_are_valid_and_match_spec() {
        let c = BrowserConfig::default();
        c.validate().unwrap();
        assert_eq!(c.optimization.idle_session_timeout, 300);
        assert_eq!(c.optimization.max_concurrent_sessions, 10);
        assert_eq!(c.optimization.memory_budget_mb, 2048);
        assert_eq!(c.optimization.warm_pool_size, 0);
        assert_eq!(c.optimization.image_loading, "enabled");
        assert!(c.network.block_private_addresses);
    }

    #[test]
    fn spec_json_roundtrips() {
        let json = r#"{
          "optimization": {
            "enabled": true,
            "idle_session_timeout": 120,
            "max_concurrent_sessions": 4,
            "memory_budget_mb": 1024,
            "suspend_idle_sessions": true,
            "image_loading": "disabled",
            "javascript": "enabled",
            "cache": true
          }
        }"#;
        let c = BrowserConfig::from_json(json).unwrap();
        assert_eq!(c.optimization.idle_session_timeout, 120);
        assert_eq!(c.optimization.image_loading, "disabled");
        // Unspecified sections fall back to defaults.
        assert!(c.network.block_private_addresses);
    }

    #[test]
    fn invalid_values_rejected() {
        assert!(BrowserConfig::from_json(r#"{"optimization":{"javascript":"disabled"}}"#).is_err());
        assert!(
            BrowserConfig::from_json(r#"{"optimization":{"max_concurrent_sessions":0}}"#).is_err()
        );
        assert!(BrowserConfig::from_json(r#"{"optimization":{"image_loading":"maybe"}}"#).is_err());
        assert!(BrowserConfig::from_json(r#"{"unknown_field":1}"#).is_err());
    }

    #[test]
    fn cdp_transport_defaults_tcp_and_pipe_conflicts_with_raw_endpoint() {
        assert_eq!(BrowserConfig::default().cdp_transport, CdpTransport::Tcp);
        let c = BrowserConfig::from_json(r#"{"cdp_transport":"pipe"}"#).unwrap();
        assert_eq!(c.cdp_transport, CdpTransport::Pipe);
        assert!(BrowserConfig::from_json(
            r#"{"cdp_transport":"pipe","cdp_endpoint_enabled":true}"#
        )
        .is_err());
        assert!(BrowserConfig::from_json(r#"{"cdp_transport":"carrier-pigeon"}"#).is_err());
    }

    #[test]
    fn bounds_and_dangerous_args_rejected() {
        assert!(BrowserConfig::from_json(r#"{"optimization":{"warm_pool_size":100000}}"#).is_err());
        assert!(
            BrowserConfig::from_json(r#"{"optimization":{"max_concurrent_sessions":10000}}"#)
                .is_err()
        );
        assert!(BrowserConfig::from_json(r#"{"navigation_timeout_ms":99999999}"#).is_err());
        assert!(BrowserConfig::from_json(
            r#"{"extra_args":["--remote-debugging-address=0.0.0.0"]}"#
        )
        .is_err());
        assert!(BrowserConfig::from_json(r#"{"extra_args":["--user-data-dir=/home/x"]}"#).is_err());
        assert!(BrowserConfig::from_json(r#"{"extra_args":["--mute-audio"]}"#).is_ok());
        assert!(BrowserConfig::from_json(r#"{"network":{"allowed_domains":[""]}}"#).is_err());
        assert!(
            BrowserConfig::from_json(r#"{"network":{"allowed_domains":["example.com"]}}"#).is_ok()
        );
    }
}
