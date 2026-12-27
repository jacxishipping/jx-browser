//! Navigation security policy: SSRF and local-network protection.
//!
//! Rules are decided on the parsed URL *and* on every resolved address, so a
//! hostname that resolves to a private IP (DNS rebinding) is caught as well.
//!
//! Blocked unless explicitly allowed:
//! - loopback (127.0.0.0/8, ::1)
//! - private (10/8, 172.16/12, 192.168/16, fc00::/7)
//! - link-local (169.254/16, fe80::/10) including cloud metadata 169.254.169.254
//! - unspecified (0.0.0.0, ::), multicast, broadcast
//! - the metadata hostnames `metadata.google.internal`, `metadata`, and
//!   `169.254.169.254` even when written as a domain.

use jx_core::NetworkPolicy as PolicyConfig;
use std::collections::HashMap;
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, ToSocketAddrs};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

/// Result of a policy check.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CheckOutcome {
    Allow,
    Block(String),
}

impl CheckOutcome {
    pub fn is_allowed(&self) -> bool {
        matches!(self, CheckOutcome::Allow)
    }
}

/// A compiled navigation policy.
///
/// Clones share one DNS cache: with Fetch-domain interception every
/// subresource is checked, so resolution results are cached for 60 s
/// (bounded, per host) instead of hitting the resolver per request.
type DnsCache = HashMap<String, (Instant, Vec<IpAddr>)>;

#[derive(Debug, Clone)]
pub struct NavigationPolicy {
    config: PolicyConfig,
    dns_cache: Arc<Mutex<DnsCache>>,
    /// A forward proxy resolves hostnames for Chromium, so local DNS
    /// answers must not decide the private-address check (behind many
    /// proxies they are synthetic/fake IPs). Literal-IP, metadata,
    /// internal-name, blocklist and allowlist checks still apply.
    via_proxy: bool,
}

const DNS_CACHE_TTL: Duration = Duration::from_secs(60);
const DNS_CACHE_MAX: usize = 1024;
/// A resolver that hangs must not wedge the session lock forever.
const DNS_TIMEOUT: Duration = Duration::from_secs(5);

impl NavigationPolicy {
    pub fn new(config: PolicyConfig) -> Self {
        let via_proxy = config.proxy_url.is_some();
        Self {
            config,
            dns_cache: Arc::new(Mutex::new(HashMap::new())),
            via_proxy,
        }
    }

    /// Mark that Chromium reaches the network through a forward proxy
    /// (e.g. `--proxy-server` in extra_args). See `via_proxy`.
    pub fn set_via_proxy(&mut self, via_proxy: bool) {
        self.via_proxy = via_proxy;
    }

    pub fn via_proxy(&self) -> bool {
        self.via_proxy
    }

    /// Clone with `domains` intersected into the allowlist (per-token
    /// scoping): if the global policy already allowlists, only domains
    /// present in both survive; an empty intersection blocks everything
    /// rather than silently widening.
    pub fn with_allowed_domains(&self, domains: &[String]) -> Self {
        let mut config = self.config.clone();
        if !domains.is_empty() {
            if config.allowed_domains.is_empty() {
                config.allowed_domains = domains.to_vec();
            } else {
                config.allowed_domains.retain(|d| {
                    domains
                        .iter()
                        .any(|t| domain_matches(d, t) || domain_matches(t, d))
                });
                if config.allowed_domains.is_empty() {
                    // Sentinel that matches no host.
                    config.allowed_domains = vec!["none.invalid".to_string()];
                }
            }
        }
        Self {
            config,
            dns_cache: self.dns_cache.clone(),
            via_proxy: self.via_proxy,
        }
    }

    /// Init script guarding the page-context `WebSocket` constructor.
    ///
    /// Neither Fetch interception nor `Network.setBlockedURLs` pauses
    /// WebSocket handshakes in Chromium (verified against Chrome 159),
    /// so the constructor is wrapped before any page script runs and
    /// destinations the policy would block get a socket that errors
    /// and closes without connecting. Residuals, documented honestly:
    /// WebSockets created inside workers/service workers and public
    /// hostnames rebinding to private IPs are not caught by this
    /// guard; http/https for those paths remains Fetch-checked.
    pub fn websocket_guard_script(&self) -> Option<String> {
        if !self.config.block_private_addresses && self.config.allowed_domains.is_empty() {
            return None;
        }
        let allowed = serde_json::to_string(&self.config.allowed_domains).ok()?;
        let allow_private: Vec<String> = self
            .config
            .allow_private_urls
            .iter()
            .filter_map(|e| {
                ParsedUrl::parse(e).ok().map(|p| match p.port {
                    Some(port) => format!("{}:{}", p.host.to_ascii_lowercase(), port),
                    None => p.host.to_ascii_lowercase(),
                })
            })
            .collect();
        let allow_private = serde_json::to_string(&allow_private).ok()?;
        let block_private = self.config.block_private_addresses;
        Some(format!(
            r#"(() => {{
  const ALLOWED = {allowed};
  const ALLOW_PRIVATE = {allow_private};
  const BLOCK_PRIVATE = {block_private};
  const NativeWS = window.WebSocket;
  const isPrivateHost = (host) => {{
    host = host.toLowerCase().replace(/^\[|\]$/g, '');
    if (host === 'localhost' || host.endsWith('.localhost') || host.endsWith('.local') ||
        host.endsWith('.internal') || host === 'metadata.google.internal' || host === 'metadata') return true;
    if (host === '::1' || host.startsWith('fe80:') || host.startsWith('fc') || host.startsWith('fd')) return true;
    const m = /^(\d+)\.(\d+)\.(\d+)\.(\d+)$/.exec(host);
    if (!m) return false;
    const [a, b] = [parseInt(m[1], 10), parseInt(m[2], 10)];
    return a === 127 || a === 10 || a === 0 || (a === 192 && b === 168) ||
      (a === 172 && b >= 16 && b <= 31) || (a === 169 && b === 254) ||
      (a === 100 && b >= 64 && b <= 127) || (a === 198 && (b === 18 || b === 19));
  }};
  const allowedDomain = (host) =>
    ALLOWED.length === 0 || ALLOWED.some(d => host === d || host.endsWith('.' + d));
  function GuardedWebSocket(url, protocols) {{
    let parsed;
    try {{ parsed = new URL(url, location.href); }} catch (e) {{ return new NativeWS(url, protocols); }}
    const host = parsed.hostname.toLowerCase();
    const hostPort = parsed.port ? host + ':' + parsed.port : host;
    const privateAllowed = ALLOW_PRIVATE.includes(host) || ALLOW_PRIVATE.includes(hostPort);
    const blocked = (BLOCK_PRIVATE && isPrivateHost(host) && !privateAllowed) || !allowedDomain(host);
    if (!blocked) return new NativeWS(url, protocols);
    const fake = new EventTarget();
    fake.url = parsed.href;
    fake.readyState = 3;
    fake.bufferedAmount = 0;
    fake.extensions = '';
    fake.protocol = '';
    fake.binaryType = 'blob';
    fake.send = () => {{}};
    fake.close = () => {{}};
    fake.CONNECTING = 0; fake.OPEN = 1; fake.CLOSING = 2; fake.CLOSED = 3;
    setTimeout(() => {{
      const err = new Event('error');
      fake.dispatchEvent(err);
      if (typeof fake.onerror === 'function') fake.onerror(err);
      const close = new CloseEvent('close', {{ code: 1006, wasClean: false }});
      fake.dispatchEvent(close);
      if (typeof fake.onclose === 'function') fake.onclose(close);
    }}, 0);
    return fake;
  }}
  GuardedWebSocket.prototype = NativeWS.prototype;
  GuardedWebSocket.CONNECTING = 0; GuardedWebSocket.OPEN = 1;
  GuardedWebSocket.CLOSING = 2; GuardedWebSocket.CLOSED = 3;
  Object.defineProperty(window, 'WebSocket', {{ value: GuardedWebSocket, writable: true, configurable: true }});
}})()"#
        ))
    }

    /// Configured forward-proxy URL, if any.
    pub fn proxy_url(&self) -> Option<&str> {
        self.config.proxy_url.as_deref()
    }

    /// Check a URL including DNS resolution (cached, deadline-bounded,
    /// fail-closed on timeout).
    pub fn check(&self, url: &str) -> CheckOutcome {
        self.check_parts(url, |host, port| self.resolve_cached(host, port))
    }

    fn resolve_cached(&self, host: &str, port: u16) -> Vec<IpAddr> {
        {
            let cache = self.dns_cache.lock().unwrap_or_else(|e| e.into_inner());
            if let Some((at, addrs)) = cache.get(host) {
                if at.elapsed() < DNS_CACHE_TTL {
                    return addrs.clone();
                }
            }
        }
        let addrs = resolve_host_timeout(host, port, DNS_TIMEOUT);
        // Only cache successful resolutions: caching a failure would keep
        // blocking a host for the TTL after a transient resolver outage,
        // and fail-closed already covers the failure itself.
        if !addrs.is_empty() {
            let mut cache = self.dns_cache.lock().unwrap_or_else(|e| e.into_inner());
            if cache.len() >= DNS_CACHE_MAX {
                cache.retain(|_, (at, _)| at.elapsed() < DNS_CACHE_TTL);
            }
            if cache.len() < DNS_CACHE_MAX {
                cache.insert(host.to_string(), (Instant::now(), addrs.clone()));
            }
        }
        addrs
    }

    /// Check a URL with a caller-supplied resolver (tests, or cached DNS).
    pub fn check_parts(
        &self,
        url: &str,
        resolve: impl Fn(&str, u16) -> Vec<IpAddr>,
    ) -> CheckOutcome {
        let parsed = match ParsedUrl::parse(url) {
            Ok(p) => p,
            Err(e) => return CheckOutcome::Block(e),
        };
        // Non-web schemes allowed for browser internals.
        if matches!(
            parsed.scheme.as_str(),
            "about" | "data" | "blob" | "chrome" | "devtools"
        ) {
            return CheckOutcome::Allow;
        }
        if parsed.scheme != "http"
            && parsed.scheme != "https"
            && parsed.scheme != "ws"
            && parsed.scheme != "wss"
        {
            return CheckOutcome::Block(format!("scheme not allowed: {}", parsed.scheme));
        }
        let host = parsed
            .host
            .to_ascii_lowercase()
            .trim_end_matches('.')
            .to_string();
        if host.is_empty() {
            return CheckOutcome::Block("URL has no host".into());
        }
        // Order matters: the allowlist only waives the "not listed" block.
        // It must never waive metadata, blocklist, or private-address
        // checks — an allowlisted domain that rebinds to 10.0.0.1 stays
        // blocked, and reaching a private address requires the explicit
        // allow_private_urls opt-in.
        if is_metadata_host(&host) {
            return CheckOutcome::Block(format!("cloud metadata host blocked: {host}"));
        }
        for blocked in &self.config.blocked_domains {
            if domain_matches(&host, blocked) {
                return CheckOutcome::Block(format!("host {host} is in blocked_domains"));
            }
        }
        let private_opt_in = self
            .config
            .allow_private_urls
            .iter()
            .any(|entry| private_url_allowed(entry, &parsed));
        if self.config.block_private_addresses && !private_opt_in {
            // Literal IP in the URL.
            if let Ok(ip) = host.trim_matches(['[', ']']).parse::<IpAddr>() {
                if is_blocked_ip(&ip) {
                    return CheckOutcome::Block(format!("private/reserved address blocked: {ip}"));
                }
            }
            // Resolved addresses: block if ANY resolved address is private,
            // and fail closed when nothing resolves (except for public
            // literal IPs).
            let port =
                parsed
                    .port
                    .unwrap_or(if parsed.scheme == "https" || parsed.scheme == "wss" {
                        443
                    } else {
                        80
                    });
            let literal_public = host
                .trim_matches(['[', ']'])
                .parse::<IpAddr>()
                .map(|ip| !is_blocked_ip(&ip))
                .unwrap_or(false);
            if self.via_proxy {
                // The proxy resolves the name; local DNS is meaningless
                // (and often synthetic). What must never reach the proxy
                // is a name that means "inside" to the proxy itself.
                if host == "localhost"
                    || host.ends_with(".localhost")
                    || host.ends_with(".local")
                    || host.ends_with(".internal")
                    || host.ends_with(".intranet")
                    || host.ends_with(".home.arpa")
                {
                    return CheckOutcome::Block(format!(
                        "internal hostname blocked behind proxy: {host}"
                    ));
                }
                // Literal IPs were already checked above; skip resolution.
                return self.check_allowlist(&host);
            }
            let resolved = resolve(&host, port);
            for ip in &resolved {
                if is_blocked_ip(ip) {
                    return CheckOutcome::Block(format!(
                        "{host} resolves to private/reserved address {ip}"
                    ));
                }
            }
            if resolved.is_empty() && !literal_public {
                return CheckOutcome::Block(format!("{host} did not resolve to any address"));
            }
        }
        self.check_allowlist(&host)
    }

    fn check_allowlist(&self, host: &str) -> CheckOutcome {
        if !self.config.allowed_domains.is_empty()
            && !self
                .config
                .allowed_domains
                .iter()
                .any(|allowed| domain_matches(host, allowed))
        {
            return CheckOutcome::Block(format!("host {host} not in allowed_domains"));
        }
        CheckOutcome::Allow
    }
}

/// Resolve `host:port` to every address, deduplicated.
///
/// Fails closed: an empty result is treated as a resolution failure by the
/// policy, which blocks the URL unless the host was an allowlisted domain or
/// a literal public IP. Resolution errors are never treated as "public".
/// [`resolve_host`] with a deadline. `getaddrinfo` has no timeout of its
/// own and can block for minutes on a dead resolver, so it runs on a
/// helper thread; on timeout the result is empty (fail closed) and the
/// helper is left to finish on its own.
pub fn resolve_host_timeout(host: &str, port: u16, timeout: Duration) -> Vec<IpAddr> {
    let (tx, rx) = std::sync::mpsc::channel();
    let host = host.to_string();
    std::thread::spawn(move || {
        let _ = tx.send(resolve_host(&host, port));
    });
    rx.recv_timeout(timeout).unwrap_or_default()
}

pub fn resolve_host(host: &str, port: u16) -> Vec<IpAddr> {
    match (host, port).to_socket_addrs() {
        Ok(addrs) => {
            let mut out: Vec<IpAddr> = addrs.map(|a| a.ip()).collect();
            out.sort();
            out.dedup();
            out
        }
        Err(_) => Vec::new(),
    }
}

/// One-shot check with default policy.
pub fn check_url(url: &str, config: &PolicyConfig) -> CheckOutcome {
    NavigationPolicy::new(config.clone()).check(url)
}

fn domain_matches(host: &str, suffix: &str) -> bool {
    let s = suffix
        .trim()
        .trim_start_matches('.')
        .trim_end_matches('.')
        .to_ascii_lowercase();
    if s.is_empty() {
        return false;
    }
    host == s || host.ends_with(&format!(".{s}"))
}

/// Whether `entry` (from `allow_private_urls`) covers `target`.
///
/// An entry may be a full URL (`http://127.0.0.1:8099/`) or a bare host
/// (`127.0.0.1`, `localhost`). A URL entry matches the same scheme and host,
/// and the same port when one is given; a bare host matches on host alone.
fn private_url_allowed(entry: &str, target: &ParsedUrl) -> bool {
    let entry = entry.trim();
    if entry.is_empty() {
        return false;
    }
    match ParsedUrl::parse(entry) {
        Ok(parsed) if !parsed.host.is_empty() => {
            parsed.host.eq_ignore_ascii_case(&target.host)
                && parsed.scheme == target.scheme
                && parsed.port.is_none_or(|p| Some(p) == target.port)
        }
        // Not a URL: treat it as a bare host.
        _ => {
            let host = entry
                .trim_start_matches("//")
                .split('/')
                .next()
                .unwrap_or(entry);
            host.eq_ignore_ascii_case(&target.host)
        }
    }
}

fn is_metadata_host(host: &str) -> bool {
    matches!(
        host,
        "metadata.google.internal" | "metadata" | "169.254.169.254" | "fd00:ec2::254"
    )
}

/// Whether an IP is loopback, private, link-local, multicast, unspecified or
/// otherwise not a public unicast address.
pub fn is_blocked_ip(ip: &IpAddr) -> bool {
    match ip {
        IpAddr::V4(v4) => is_blocked_v4(v4),
        IpAddr::V6(v6) => is_blocked_v6(v6),
    }
}

fn is_blocked_v4(ip: &Ipv4Addr) -> bool {
    ip.is_loopback()
        || ip.is_private()
        || ip.is_link_local()
        || ip.is_unspecified()
        || ip.is_multicast()
        || ip.is_broadcast()
        || ip.octets()[0] == 0
        || (ip.octets()[0] == 100 && (ip.octets()[1] & 0xC0) == 64) // 100.64/10 CGNAT
        || (ip.octets()[0] == 192 && ip.octets()[1] == 0 && ip.octets()[2] == 0) // 192.0.0/24
        || (ip.octets()[0] == 198 && (ip.octets()[1] & 0xFE) == 18) // 198.18/15 benchmarking
}

fn is_blocked_v6(ip: &Ipv6Addr) -> bool {
    if let Some(v4) = ip.to_ipv4_mapped() {
        return is_blocked_v4(&v4);
    }
    ip.is_loopback()
        || ip.is_unspecified()
        || ip.is_multicast()
        || (ip.segments()[0] & 0xFE00) == 0xFC00 // unique local fc00::/7
        || (ip.segments()[0] & 0xFFC0) == 0xFE80 // link local fe80::/10
}

/// Minimal URL parser for policy purposes (scheme, host, port).
#[derive(Debug, Clone, PartialEq)]
struct ParsedUrl {
    scheme: String,
    host: String,
    port: Option<u16>,
}

impl ParsedUrl {
    fn parse(url: &str) -> Result<Self, String> {
        let url = url.trim();
        let Some((scheme, rest)) = url.split_once(':') else {
            return Err(format!("invalid URL (no scheme): {url}"));
        };
        let scheme = scheme.to_ascii_lowercase();
        if scheme == "about"
            || scheme == "data"
            || scheme == "blob"
            || scheme == "chrome"
            || scheme == "devtools"
        {
            return Ok(Self {
                scheme,
                host: String::new(),
                port: None,
            });
        }
        if !scheme
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '+' || c == '-' || c == '.')
        {
            return Err("invalid URL scheme".into());
        }
        let rest = rest.trim_start_matches("//");
        let authority_end = rest.find(['/', '?', '#']).unwrap_or(rest.len());
        let authority = &rest[..authority_end];
        let authority = authority.rsplit('@').next().unwrap_or(authority);
        let (host, port) = if let Some(stripped) = authority.strip_prefix('[') {
            // IPv6 literal.
            let end = stripped.find(']').ok_or("unterminated IPv6 literal")?;
            let host = &stripped[..end];
            let port = stripped[end + 1..]
                .strip_prefix(':')
                .and_then(|p| p.parse::<u16>().ok());
            (host.to_string(), port)
        } else if let Some((h, p)) = authority.rsplit_once(':') {
            if p.chars().all(|c| c.is_ascii_digit()) && !p.is_empty() {
                (
                    h.to_string(),
                    Some(p.parse::<u16>().map_err(|_| "invalid port")?),
                )
            } else {
                (authority.to_string(), None)
            }
        } else {
            (authority.to_string(), None)
        };
        Ok(Self { scheme, host, port })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::net::Ipv4Addr;

    fn no_dns(_: &str, _: u16) -> Vec<IpAddr> {
        Vec::new()
    }

    fn policy() -> NavigationPolicy {
        NavigationPolicy::new(PolicyConfig::default())
    }

    #[test]
    fn public_urls_allowed() {
        // Literal public IP needs no DNS; unresolvable names fail closed.
        assert!(policy()
            .check_parts("http://93.184.216.34/", no_dns)
            .is_allowed());
        assert!(policy().check_parts("about:blank", no_dns).is_allowed());
        assert!(policy()
            .check_parts("https://example.com/page", |_, _| vec![IpAddr::V4(
                Ipv4Addr::new(93, 184, 216, 34)
            )])
            .is_allowed());
    }

    #[test]
    fn unresolvable_host_fails_closed() {
        let out = policy().check_parts("https://does-not-exist.invalid/", no_dns);
        assert!(!out.is_allowed());
        assert!(matches!(out, CheckOutcome::Block(ref m) if m.contains("did not resolve")));
    }

    #[test]
    fn private_and_metadata_blocked() {
        for url in [
            "http://127.0.0.1:8080/",
            "http://localhost/",
            "http://10.0.0.5/",
            "http://192.168.1.1/",
            "http://172.16.0.1/",
            "http://169.254.169.254/latest/meta-data/",
            "http://[::1]/",
            "http://[fd00::1]/",
            "http://0.0.0.0/",
            "http://metadata.google.internal/",
        ] {
            let out = policy().check_parts(url, no_dns);
            assert!(!out.is_allowed(), "should block {url}, got {out:?}");
        }
    }

    #[test]
    fn localhost_blocked_through_real_resolution() {
        // Uses the system resolver: localhost maps to 127.0.0.1/::1 here.
        let out = policy().check("http://localhost:8080/");
        assert!(!out.is_allowed(), "localhost must be blocked, got {out:?}");
    }

    #[test]
    fn allow_private_urls_is_honored() {
        let cfg = PolicyConfig {
            allow_private_urls: vec!["http://127.0.0.1:8099/".into()],
            ..Default::default()
        };
        let p = NavigationPolicy::new(cfg);
        // The exact origin is allowed...
        assert!(p.check_parts("http://127.0.0.1:8099/", no_dns).is_allowed());
        assert!(p
            .check_parts("http://127.0.0.1:8099/v1/status?x=1", no_dns)
            .is_allowed());
        // ...but not another port, scheme or host.
        assert!(!p.check_parts("http://127.0.0.1:9999/", no_dns).is_allowed());
        assert!(!p
            .check_parts("https://127.0.0.1:8099/", no_dns)
            .is_allowed());
        assert!(!p.check_parts("http://10.0.0.1:8099/", no_dns).is_allowed());
        // Metadata hosts stay blocked even when explicitly listed.
        let cfg = PolicyConfig {
            allow_private_urls: vec!["http://169.254.169.254".into()],
            ..Default::default()
        };
        let p = NavigationPolicy::new(cfg);
        assert!(!p
            .check_parts("http://169.254.169.254/latest/meta-data/", no_dns)
            .is_allowed());
        // A bare host allows any port on it.
        let p = NavigationPolicy::new(PolicyConfig {
            allow_private_urls: vec!["localhost".into()],
            ..Default::default()
        });
        assert!(p.check_parts("http://localhost:1234/", no_dns).is_allowed());
    }

    #[test]
    fn dns_rebinding_to_private_ip_blocked() {
        let out = policy().check_parts("https://evil.example/", |_, _| {
            vec![IpAddr::V4(Ipv4Addr::new(10, 1, 2, 3))]
        });
        assert!(!out.is_allowed());
        let out = policy().check_parts("https://good.example/", |_, _| {
            vec![IpAddr::V4(Ipv4Addr::new(93, 184, 216, 34))]
        });
        assert!(out.is_allowed());
    }

    #[test]
    fn allowlist_never_waives_private_or_metadata_blocks() {
        let cfg = PolicyConfig {
            allowed_domains: vec!["example.com".into()],
            ..Default::default()
        };
        let p = NavigationPolicy::new(cfg);
        // Allowlisted but rebinding to a private address: still blocked.
        // Reaching private space requires allow_private_urls, explicitly.
        assert!(!p
            .check_parts("https://sub.example.com/", |_, _| vec![IpAddr::V4(
                Ipv4Addr::new(10, 0, 0, 1)
            )])
            .is_allowed());
        // Allowlisted and public: allowed.
        assert!(p
            .check_parts("https://sub.example.com/", |_, _| vec![IpAddr::V4(
                Ipv4Addr::new(93, 184, 216, 34)
            )])
            .is_allowed());
        // Even allowlisting the metadata host does not unblock it.
        let p = NavigationPolicy::new(PolicyConfig {
            allowed_domains: vec!["metadata.google.internal".into()],
            ..Default::default()
        });
        assert!(!p
            .check_parts("http://metadata.google.internal/", no_dns)
            .is_allowed());
        // An empty allowlist entry matches nothing.
        let p = NavigationPolicy::new(PolicyConfig {
            allowed_domains: vec![String::new()],
            ..Default::default()
        });
        assert!(!p
            .check_parts("https://example.com./", |_, _| vec![IpAddr::V4(
                Ipv4Addr::new(93, 184, 216, 34)
            )])
            .is_allowed());
        assert!(!p.check_parts("https://other.com/", no_dns).is_allowed());
        assert!(
            !p.check_parts("https://notexample.com/", no_dns)
                .is_allowed(),
            "suffix match must respect dot boundary"
        );
    }

    #[test]
    fn blocklist_wins_for_public_hosts() {
        let cfg = PolicyConfig {
            blocked_domains: vec!["ads.example".into()],
            ..Default::default()
        };
        let p = NavigationPolicy::new(cfg);
        assert!(!p.check_parts("https://ads.example/x", no_dns).is_allowed());
        assert!(p
            .check_parts("https://example.org/", |_, _| vec![IpAddr::V4(
                Ipv4Addr::new(93, 184, 216, 34)
            )])
            .is_allowed());
    }

    #[test]
    fn proxy_mode_skips_local_dns_but_blocks_internal_names() {
        let cfg = PolicyConfig {
            proxy_url: Some("http://127.0.0.1:18082".into()),
            ..Default::default()
        };
        let p = NavigationPolicy::new(cfg);
        assert!(p.via_proxy());
        // Synthetic/fake-IP local DNS (198.18/15) must not block a public
        // site when the proxy does the real resolution.
        assert!(p
            .check_parts("https://example.com/", |_, _| vec![IpAddr::V4(
                Ipv4Addr::new(198, 18, 0, 5)
            )])
            .is_allowed());
        // Unresolvable locally is fine too.
        assert!(p.check_parts("https://example.com/", no_dns).is_allowed());
        // Names that mean "inside" to the proxy stay blocked.
        for url in [
            "http://localhost:8080/",
            "http://printer.local/",
            "http://db.internal/",
            "http://10.0.0.5/",
            "http://169.254.169.254/",
            "http://metadata.google.internal/",
        ] {
            assert!(!p.check_parts(url, no_dns).is_allowed(), "{url}");
        }
        // Allowlist still applies behind a proxy.
        let p = NavigationPolicy::new(PolicyConfig {
            proxy_url: Some("http://127.0.0.1:18082".into()),
            allowed_domains: vec!["example.com".into()],
            ..Default::default()
        });
        assert!(!p.check_parts("https://other.com/", no_dns).is_allowed());
        assert!(p.check_parts("https://example.com/", no_dns).is_allowed());
    }

    #[test]
    fn scheme_rules() {
        assert!(!policy()
            .check_parts("file:///etc/passwd", no_dns)
            .is_allowed());
        assert!(!policy()
            .check_parts("javascript:alert(1)", no_dns)
            .is_allowed());
        assert!(policy()
            .check_parts("data:text/html,<b>x</b>", no_dns)
            .is_allowed());
    }

    #[test]
    fn cgnat_and_benchmark_ranges_blocked() {
        for ip in ["100.64.0.1", "198.18.0.1", "255.255.255.255", "224.0.0.1"] {
            let out = policy().check_parts(&format!("http://{ip}/"), no_dns);
            assert!(!out.is_allowed(), "{ip} should be blocked");
        }
    }
}
