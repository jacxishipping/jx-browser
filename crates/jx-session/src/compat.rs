//! Playwright compatibility: `storageState` import/export and HAR
//! route mocking.
//!
//! Storage state is a credential in both directions. Export therefore
//! sits at ADMIN (like saving an auth profile), import is treated as
//! untrusted input and validated strictly before Chromium sees any of
//! it, and neither direction logs or traces values.
//!
//! The wire shape is Playwright's:
//! `{cookies: [{name, value, domain, path, expires, httpOnly, secure,
//! sameSite}], origins: [{origin, localStorage: [{name, value}]}]}`.
//! Only cookies and localStorage exist in this shape. `sessionStorage`
//! and `indexedDB` keys are rejected explicitly rather than silently
//! dropped, so an import never claims state it did not restore.
//! Export captures every cookie in the session plus localStorage for
//! the origins of currently open top-level tabs; origins visited and
//! navigated away from are not retained (there is no origin history
//! to read back), and sessionStorage is never exported.
//!
//! HAR import converts recorded GET responses into exact-URL fulfill
//! route rules. It is deliberately narrower than Playwright's
//! `routeFromHAR`: route rules match URL only (not method, headers or
//! post data), so non-GET entries are skipped instead of mocking the
//! wrong request, and bodies must be UTF-8 text (plain or base64 in
//! the HAR). Sensitive response headers (Set-Cookie, Authorization,
//! token-like names, framing/hop-by-hop headers) are dropped, never
//! stored in a rule. The import report carries counts only — no URLs,
//! headers or bodies.

use crate::browser::{lock, Browser, SessionHandle};
use crate::session::Session;
use jx_core::{ErrorKind, JxError, JxResult};
use jx_network::redact::is_sensitive_header;
use jx_network::routing::{glob_match, RouteAction, MAX_FULFILL_BODY, MAX_ROUTE_RULES};
use serde_json::{json, Map, Value};
use std::collections::{BTreeMap, BTreeSet};

/// Serialized storage-state cap, both directions.
pub const MAX_STORAGE_STATE_BYTES: usize = 8 * 1024 * 1024;
const MAX_STATE_COOKIES: usize = 2000;
const MAX_STATE_ORIGINS: usize = 128;
const MAX_STORAGE_ENTRIES_PER_ORIGIN: usize = 2000;
const MAX_STORAGE_ENTRIES_TOTAL: usize = 10_000;
const MAX_STORAGE_KEY_BYTES: usize = 1024;
const MAX_STORAGE_VALUE_BYTES: usize = 256 * 1024;
const MAX_STORAGE_TOTAL_BYTES: usize = 4 * 1024 * 1024;
const MAX_COOKIE_NAME_BYTES: usize = 256;
const MAX_COOKIE_VALUE_BYTES: usize = 4096;
const MAX_COOKIE_DOMAIN_BYTES: usize = 253;
const MAX_COOKIE_PATH_BYTES: usize = 1024;
/// Largest accepted cookie expiry (9999-12-31T23:59:59Z).
const MAX_COOKIE_EXPIRES: f64 = 253_402_300_799.0;

/// Serialized HAR cap. The REST body cap is the same size; MCP input
/// is bounded here so a hostile document cannot grow rules unbounded.
pub const MAX_HAR_BYTES: usize = 8 * 1024 * 1024;
const MAX_HAR_ENTRIES: usize = 1000;
const MAX_HAR_HEADERS_PER_ENTRY: usize = 128;
const MAX_HAR_TOTAL_BODY_BYTES: usize = 4 * 1024 * 1024;

fn invalid(message: impl Into<String>) -> JxError {
    JxError::invalid_argument(message)
}

fn serialized_len(value: &Value) -> JxResult<usize> {
    Ok(serde_json::to_vec(value)?.len())
}

fn exact_keys(obj: &Map<String, Value>, allowed: &[&str], what: &str) -> JxResult<()> {
    for key in obj.keys() {
        if !allowed.contains(&key.as_str()) {
            return Err(invalid(format!("{what} has unsupported field {key:?}")));
        }
    }
    for key in allowed {
        if !obj.contains_key(*key) {
            return Err(invalid(format!("{what} is missing field {key:?}")));
        }
    }
    Ok(())
}

fn required_str<'a>(obj: &'a Map<String, Value>, key: &str, what: &str) -> JxResult<&'a str> {
    obj.get(key)
        .and_then(Value::as_str)
        .ok_or_else(|| invalid(format!("{what}.{key} must be a string")))
}

fn required_bool(obj: &Map<String, Value>, key: &str, what: &str) -> JxResult<bool> {
    obj.get(key)
        .and_then(Value::as_bool)
        .ok_or_else(|| invalid(format!("{what}.{key} must be a boolean")))
}

fn validate_cookie_name(name: &str) -> JxResult<()> {
    let ok = !name.is_empty()
        && name.len() <= MAX_COOKIE_NAME_BYTES
        && name.bytes().all(|b| {
            b.is_ascii_alphanumeric()
                || matches!(
                    b,
                    b'!' | b'#'
                        | b'$'
                        | b'%'
                        | b'&'
                        | b'\''
                        | b'*'
                        | b'+'
                        | b'-'
                        | b'.'
                        | b'^'
                        | b'_'
                        | b'`'
                        | b'|'
                        | b'~'
                )
        });
    if !ok {
        return Err(invalid(
            "storage state cookie name must be 1-256 RFC 6265 token characters",
        ));
    }
    Ok(())
}

/// Validate a cookie domain: optional leading dot, then a lowercase
/// hostname / IPv4 / localhost. No scheme, port, wildcard or userinfo
/// can hide in it.
fn validate_cookie_domain(domain: &str) -> JxResult<()> {
    let host = domain.strip_prefix('.').unwrap_or(domain);
    let ok = !host.is_empty()
        && domain.len() <= MAX_COOKIE_DOMAIN_BYTES
        && host == host.to_ascii_lowercase()
        && !host.starts_with('.')
        && !host.ends_with('.')
        && host.split('.').all(|label| {
            !label.is_empty()
                && label.len() <= 63
                && !label.starts_with('-')
                && !label.ends_with('-')
                && label
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_'))
        });
    if !ok {
        return Err(invalid(format!(
            "storage state cookie domain {domain:?} is not a valid cookie domain"
        )));
    }
    Ok(())
}

#[derive(Debug, Clone)]
struct StateCookie {
    name: String,
    value: String,
    domain: String,
    path: String,
    expires: f64,
    http_only: bool,
    secure: bool,
    same_site: String,
}

#[derive(Debug, Clone)]
struct StateOrigin {
    origin: String,
    entries: Vec<(String, String)>,
}

#[derive(Debug, Clone, Default)]
struct ParsedStorageState {
    cookies: Vec<StateCookie>,
    origins: Vec<StateOrigin>,
}

fn parse_cookie(value: &Value, index: usize) -> JxResult<StateCookie> {
    let what = format!("storage state cookies[{index}]");
    let obj = value
        .as_object()
        .ok_or_else(|| invalid(format!("{what} must be an object")))?;
    exact_keys(
        obj,
        &[
            "name", "value", "domain", "path", "expires", "httpOnly", "secure", "sameSite",
        ],
        &what,
    )?;
    let name = required_str(obj, "name", &what)?.to_string();
    validate_cookie_name(&name)?;
    let cookie_value = required_str(obj, "value", &what)?.to_string();
    if cookie_value.len() > MAX_COOKIE_VALUE_BYTES
        || cookie_value.chars().any(|c| c.is_control() || c == ';')
    {
        return Err(invalid(format!(
            "{what}.value must be at most {MAX_COOKIE_VALUE_BYTES} bytes without controls or ';'"
        )));
    }
    let domain = required_str(obj, "domain", &what)?.to_string();
    validate_cookie_domain(&domain)?;
    let path = required_str(obj, "path", &what)?.to_string();
    if !path.starts_with('/')
        || path.len() > MAX_COOKIE_PATH_BYTES
        || path.chars().any(|c| c.is_control() || c == ';')
    {
        return Err(invalid(format!(
            "{what}.path must start with / and be at most {MAX_COOKIE_PATH_BYTES} bytes"
        )));
    }
    let expires = obj
        .get("expires")
        .and_then(Value::as_f64)
        .ok_or_else(|| invalid(format!("{what}.expires must be epoch seconds or -1")))?;
    if !expires.is_finite()
        || !(expires == -1.0 || (0.0 < expires && expires <= MAX_COOKIE_EXPIRES))
    {
        return Err(invalid(format!(
            "{what}.expires must be -1 (session cookie) or a positive epoch time"
        )));
    }
    let http_only = required_bool(obj, "httpOnly", &what)?;
    let secure = required_bool(obj, "secure", &what)?;
    let same_site = required_str(obj, "sameSite", &what)?.to_string();
    if !matches!(same_site.as_str(), "Strict" | "Lax" | "None") {
        return Err(invalid(format!(
            "{what}.sameSite must be Strict, Lax or None"
        )));
    }
    // Combinations Chromium would silently reject or downgrade are
    // refused up front, so an import never half-applies by surprise.
    if same_site == "None" && !secure {
        return Err(invalid(format!(
            "{what} has sameSite None without secure; Chromium requires Secure for SameSite=None"
        )));
    }
    if name.starts_with("__Secure-") && !secure {
        return Err(invalid(format!(
            "{what} uses the __Secure- prefix without secure"
        )));
    }
    if name.starts_with("__Host-") && (!secure || path != "/" || domain.starts_with('.')) {
        return Err(invalid(format!(
            "{what} uses the __Host- prefix without secure, path / and a host-only domain"
        )));
    }
    Ok(StateCookie {
        name,
        value: cookie_value,
        domain,
        path,
        expires,
        http_only,
        secure,
        same_site,
    })
}

/// Canonical serialized origin: `http(s)://host[:port]`, lowercase
/// host, no userinfo/path/query/fragment, default port omitted.
/// Playwright emits exactly this form; anything else is rejected
/// rather than normalized into a different origin than intended.
fn validate_origin(origin: &str) -> JxResult<()> {
    let bad = || {
        invalid(format!(
            "storage state origin {origin:?} is not a canonical http(s) origin"
        ))
    };
    if origin.len() > 2048 || origin.chars().any(|c| c.is_control() || c == ' ') {
        return Err(bad());
    }
    let (scheme, rest) = origin.split_once("://").ok_or_else(bad)?;
    if !matches!(scheme, "http" | "https") {
        return Err(bad());
    }
    if rest.is_empty() || rest.contains(['/', '?', '#', '@']) {
        return Err(bad());
    }
    let (host, port) = if let Some(stripped) = rest.strip_prefix('[') {
        let (host, tail) = stripped.split_once(']').ok_or_else(bad)?;
        let port = match tail {
            "" => None,
            _ => Some(tail.strip_prefix(':').ok_or_else(bad)?),
        };
        (format!("[{host}]"), port)
    } else {
        match rest.rsplit_once(':') {
            Some((host, port)) if !port.is_empty() && port.bytes().all(|b| b.is_ascii_digit()) => {
                (host.to_string(), Some(port))
            }
            _ => (rest.to_string(), None),
        }
    };
    if let Some(port) = port {
        if port.len() > 5 || (port.len() > 1 && port.starts_with('0')) {
            return Err(bad());
        }
        let port: u32 = port.parse().map_err(|_| bad())?;
        if port == 0 || port > 65535 {
            return Err(bad());
        }
        let default_port = if scheme == "http" { 80 } else { 443 };
        if port == default_port {
            return Err(bad());
        }
    }
    if host.starts_with('[') {
        let inner = host.trim_start_matches('[').trim_end_matches(']');
        if inner.parse::<std::net::Ipv6Addr>().is_err() || inner != inner.to_ascii_lowercase() {
            return Err(bad());
        }
    } else {
        // Hostname / IPv4 / localhost, same label rules as cookie
        // domains but never a leading dot.
        validate_cookie_domain(&host).map_err(|_| bad())?;
        if host.starts_with('.') {
            return Err(bad());
        }
    }
    Ok(())
}

fn parse_storage_state(value: &Value) -> JxResult<ParsedStorageState> {
    if serialized_len(value)? > MAX_STORAGE_STATE_BYTES {
        return Err(JxError::new(
            ErrorKind::ResourceExhausted,
            format!("storage state exceeds {MAX_STORAGE_STATE_BYTES} bytes"),
        ));
    }
    let obj = value
        .as_object()
        .ok_or_else(|| invalid("storage state must be an object with cookies and origins"))?;
    for key in obj.keys() {
        match key.as_str() {
            "cookies" | "origins" => {}
            "sessionStorage" => {
                return Err(invalid(
                    "storage state sessionStorage is not supported and is never imported",
                ))
            }
            "indexedDB" => {
                return Err(invalid(
                    "storage state indexedDB is not supported and is never imported",
                ))
            }
            other => {
                return Err(invalid(format!(
                    "storage state has unsupported field {other:?}; only cookies and origins are imported"
                )))
            }
        }
    }
    let cookies_raw = obj
        .get("cookies")
        .and_then(Value::as_array)
        .ok_or_else(|| invalid("storage state cookies must be an array"))?;
    let origins_raw = obj
        .get("origins")
        .and_then(Value::as_array)
        .ok_or_else(|| invalid("storage state origins must be an array"))?;
    if cookies_raw.len() > MAX_STATE_COOKIES {
        return Err(JxError::new(
            ErrorKind::ResourceExhausted,
            format!("storage state has more than {MAX_STATE_COOKIES} cookies"),
        ));
    }
    if origins_raw.len() > MAX_STATE_ORIGINS {
        return Err(JxError::new(
            ErrorKind::ResourceExhausted,
            format!("storage state has more than {MAX_STATE_ORIGINS} origins"),
        ));
    }

    let mut cookies = Vec::with_capacity(cookies_raw.len());
    let mut cookie_ids = BTreeSet::new();
    for (index, raw) in cookies_raw.iter().enumerate() {
        let cookie = parse_cookie(raw, index)?;
        let id = (
            cookie.name.clone(),
            cookie.domain.clone(),
            cookie.path.clone(),
        );
        if !cookie_ids.insert(id) {
            return Err(invalid(format!(
                "storage state cookies[{index}] duplicates an earlier cookie (same name, domain and path)"
            )));
        }
        cookies.push(cookie);
    }

    let mut origins = Vec::with_capacity(origins_raw.len());
    let mut seen_origins = BTreeSet::new();
    let mut total_entries = 0usize;
    let mut total_bytes = 0usize;
    for (index, raw) in origins_raw.iter().enumerate() {
        let what = format!("storage state origins[{index}]");
        let entry = raw
            .as_object()
            .ok_or_else(|| invalid(format!("{what} must be an object")))?;
        for key in entry.keys() {
            match key.as_str() {
                "origin" | "localStorage" => {}
                "sessionStorage" => {
                    return Err(invalid(format!(
                        "{what}.sessionStorage is not supported and is never imported"
                    )))
                }
                "indexedDB" => {
                    return Err(invalid(format!(
                        "{what}.indexedDB is not supported and is never imported"
                    )))
                }
                other => {
                    return Err(invalid(format!(
                        "{what} has unsupported field {other:?}; only origin and localStorage are imported"
                    )))
                }
            }
        }
        let origin = required_str(entry, "origin", &what)?.to_string();
        validate_origin(&origin)?;
        if !seen_origins.insert(origin.clone()) {
            return Err(invalid(format!("{what} duplicates an earlier origin")));
        }
        let items = entry
            .get("localStorage")
            .and_then(Value::as_array)
            .ok_or_else(|| invalid(format!("{what}.localStorage must be an array")))?;
        if items.len() > MAX_STORAGE_ENTRIES_PER_ORIGIN {
            return Err(JxError::new(
                ErrorKind::ResourceExhausted,
                format!(
                    "{what}.localStorage has more than {MAX_STORAGE_ENTRIES_PER_ORIGIN} entries"
                ),
            ));
        }
        total_entries += items.len();
        if total_entries > MAX_STORAGE_ENTRIES_TOTAL {
            return Err(JxError::new(
                ErrorKind::ResourceExhausted,
                format!(
                    "storage state has more than {MAX_STORAGE_ENTRIES_TOTAL} localStorage entries"
                ),
            ));
        }
        let mut entries = Vec::with_capacity(items.len());
        let mut seen_keys = BTreeSet::new();
        for (item_index, item) in items.iter().enumerate() {
            let item_what = format!("{what}.localStorage[{item_index}]");
            let item_obj = item
                .as_object()
                .ok_or_else(|| invalid(format!("{item_what} must be an object")))?;
            exact_keys(item_obj, &["name", "value"], &item_what)?;
            let name = required_str(item_obj, "name", &item_what)?.to_string();
            let item_value = required_str(item_obj, "value", &item_what)?.to_string();
            if name.len() > MAX_STORAGE_KEY_BYTES {
                return Err(invalid(format!(
                    "{item_what}.name exceeds {MAX_STORAGE_KEY_BYTES} bytes"
                )));
            }
            if item_value.len() > MAX_STORAGE_VALUE_BYTES {
                return Err(JxError::new(
                    ErrorKind::ResourceExhausted,
                    format!("{item_what}.value exceeds {MAX_STORAGE_VALUE_BYTES} bytes"),
                ));
            }
            if !seen_keys.insert(name.clone()) {
                return Err(invalid(format!(
                    "{item_what} duplicates an earlier localStorage name for this origin"
                )));
            }
            total_bytes += name.len() + item_value.len();
            if total_bytes > MAX_STORAGE_TOTAL_BYTES {
                return Err(JxError::new(
                    ErrorKind::ResourceExhausted,
                    format!("storage state localStorage exceeds {MAX_STORAGE_TOTAL_BYTES} bytes"),
                ));
            }
            entries.push((name, item_value));
        }
        origins.push(StateOrigin { origin, entries });
    }
    Ok(ParsedStorageState { cookies, origins })
}

/// Validate a Playwright-shaped storage state without applying it.
/// Launch paths call this before spawning so a bad state never leaks
/// a session.
pub fn validate_storage_state(value: &Value) -> JxResult<()> {
    parse_storage_state(value).map(|_| ())
}

type ImportedLocalStorage = BTreeMap<String, Vec<(String, String)>>;

/// Init script applying one origin's imported localStorage. A key is
/// set only when absent or still holding the previously imported
/// value, so the app's own later changes survive reloads and new
/// tabs, while a re-import can still update its own values.
fn local_storage_script(
    origin: &str,
    entries: &[(String, String)],
    previous: Option<&Vec<(String, String)>>,
) -> JxResult<String> {
    let items: Vec<Value> = entries
        .iter()
        .map(|(name, value)| {
            let prev = previous
                .and_then(|prev| prev.iter().find(|(n, _)| n == name))
                .map(|(_, v)| json!(v))
                .unwrap_or(Value::Null);
            json!([name, value, prev])
        })
        .collect();
    Ok(format!(
        "(() => {{ if (location.origin !== {}) return; try {{ \
         for (const [name, value, previous] of {}) {{ \
           const current = localStorage.getItem(name); \
           if (current === null || current === previous) localStorage.setItem(name, value); \
         }} }} catch (e) {{}} }})()",
        serde_json::to_string(origin)?,
        serde_json::to_string(&items)?,
    ))
}

/// (Re)install imported-localStorage init scripts on one page and
/// mirror values into its current document when the origin matches.
fn apply_imported_local_storage(
    page: &mut crate::page::Page,
    imported: &ImportedLocalStorage,
    previous: &ImportedLocalStorage,
) -> JxResult<()> {
    for (origin, entries) in imported {
        if let Some(identifier) = page.storage_state_scripts.remove(origin) {
            let _ = page.conn.call(
                "Page.removeScriptToEvaluateOnNewDocument",
                json!({ "identifier": identifier }),
            );
        }
        let script = local_storage_script(origin, entries, previous.get(origin))?;
        let result = page.conn.call(
            "Page.addScriptToEvaluateOnNewDocument",
            json!({ "source": script }),
        )?;
        if let Some(identifier) = result.get("identifier").and_then(Value::as_str) {
            page.storage_state_scripts
                .insert(origin.clone(), identifier.to_string());
        }
    }
    let current = jx_dom::dom::evaluate(&mut page.conn, "location.origin")
        .ok()
        .and_then(|v| v.as_str().map(str::to_string));
    if let Some(entries) = current.as_ref().and_then(|origin| imported.get(origin)) {
        let items: Map<String, Value> =
            entries.iter().map(|(k, v)| (k.clone(), json!(v))).collect();
        let script = format!(
            "(() => {{ try {{ const items = {}; \
             for (const [k, v] of Object.entries(items)) localStorage.setItem(k, v); \
             return true; }} catch (e) {{ return false; }} }})()",
            serde_json::to_string(&items)?,
        );
        let _ = jx_dom::dom::evaluate(&mut page.conn, &script);
    }
    Ok(())
}

impl Session {
    /// Give a newly created/adopted tab the session's imported
    /// storage-state localStorage, like emulation inheritance.
    pub(crate) fn inherit_imported_local_storage(
        &self,
        page: &mut crate::page::Page,
    ) -> JxResult<()> {
        if self.imported_local_storage.is_empty() {
            return Ok(());
        }
        let imported = self.imported_local_storage.clone();
        apply_imported_local_storage(page, &imported, &imported)
    }

    /// Export Playwright-compatible storage state: every cookie in
    /// the session plus localStorage for the origins of open
    /// top-level tabs. The result is a credential; the caller
    /// authorizes it at ADMIN. sessionStorage is never included.
    /// Fails explicitly instead of truncating when a cap is exceeded.
    pub fn export_storage_state(&mut self) -> JxResult<Value> {
        self.sync_tabs();
        let page = self.active()?;
        let raw_cookies = page
            .conn
            .call("Network.getAllCookies", json!({}))?
            .get("cookies")
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default();
        if raw_cookies.len() > MAX_STATE_COOKIES {
            return Err(JxError::new(
                ErrorKind::ResourceExhausted,
                format!(
                    "session has more than {MAX_STATE_COOKIES} cookies; storage state export would exceed its cap"
                ),
            ));
        }
        let mut cookies = Vec::with_capacity(raw_cookies.len());
        for raw in &raw_cookies {
            let session_cookie = raw.get("session").and_then(Value::as_bool).unwrap_or(false);
            let expires = if session_cookie {
                -1.0
            } else {
                raw.get("expires").and_then(Value::as_f64).unwrap_or(-1.0)
            };
            cookies.push(json!({
                "name": raw.get("name").cloned().unwrap_or(Value::Null),
                "value": raw.get("value").cloned().unwrap_or(Value::Null),
                "domain": raw.get("domain").cloned().unwrap_or(Value::Null),
                "path": raw.get("path").cloned().unwrap_or(json!("/")),
                "expires": expires,
                "httpOnly": raw.get("httpOnly").and_then(Value::as_bool).unwrap_or(false),
                "secure": raw.get("secure").and_then(Value::as_bool).unwrap_or(false),
                // CDP omits sameSite when the cookie carries no
                // explicit attribute; Chromium's default is Lax.
                "sameSite": raw.get("sameSite").and_then(Value::as_str).unwrap_or("Lax"),
            }));
        }

        // localStorage per open top-level tab origin. The in-page
        // read is capped; truncation is an explicit export failure,
        // never a silently partial credential.
        let mut by_origin: BTreeMap<String, Vec<Value>> = BTreeMap::new();
        for page in &mut self.pages {
            let state = jx_dom::dom::evaluate(
                &mut page.conn,
                &format!(
                    "(() => {{ try {{ const entries = []; let bytes = 0; \
                     for (let i = 0; i < localStorage.length; i++) {{ \
                       if (entries.length >= {MAX_STORAGE_ENTRIES_PER_ORIGIN}) return {{ origin: location.origin, truncated: true }}; \
                       const name = localStorage.key(i); const value = localStorage.getItem(name); \
                       bytes += name.length + value.length; \
                       if (bytes > {MAX_STORAGE_TOTAL_BYTES}) return {{ origin: location.origin, truncated: true }}; \
                       entries.push({{ name, value }}); }} \
                     return {{ origin: location.origin, entries }}; }} catch (e) {{ return null; }} }})()"
                ),
            )
            .unwrap_or(Value::Null);
            let Some(origin) = state.get("origin").and_then(Value::as_str) else {
                continue;
            };
            if validate_origin(origin).is_err() {
                continue;
            }
            if state.get("truncated").and_then(Value::as_bool) == Some(true) {
                return Err(JxError::new(
                    ErrorKind::ResourceExhausted,
                    "localStorage for an open origin exceeds the storage state export cap",
                ));
            }
            let entries = state
                .get("entries")
                .and_then(Value::as_array)
                .cloned()
                .unwrap_or_default();
            by_origin.insert(origin.to_string(), entries);
        }
        if by_origin.len() > MAX_STATE_ORIGINS {
            return Err(JxError::new(
                ErrorKind::ResourceExhausted,
                format!("session has more than {MAX_STATE_ORIGINS} open origins"),
            ));
        }
        // Imported origins with no open tab still export from the
        // retained import, so launch-then-export round-trips; an
        // open tab's live storage always wins over the import.
        for (origin, entries) in &self.imported_local_storage {
            by_origin.entry(origin.clone()).or_insert_with(|| {
                entries
                    .iter()
                    .map(|(name, value)| json!({ "name": name, "value": value }))
                    .collect()
            });
        }
        let origins: Vec<Value> = by_origin
            .into_iter()
            .map(|(origin, entries)| json!({ "origin": origin, "localStorage": entries }))
            .collect();
        let state = json!({ "cookies": cookies, "origins": origins });
        // Round-trip through the import validator: export must never
        // emit a shape import would reject.
        parse_storage_state(&state)?;
        self.active()?.record(
            "export_storage_state",
            json!({
                "cookies": state["cookies"].as_array().map_or(0, Vec::len),
                "origins": state["origins"].as_array().map_or(0, Vec::len),
            }),
        );
        Ok(state)
    }

    /// Import a Playwright-shaped storage state into this session.
    /// The whole document is validated before anything is applied.
    /// Cookies are set immediately; localStorage is retained on the
    /// session and applied by init script on navigation to each
    /// origin (current and future tabs), mirrored into matching open
    /// tabs, and preserved against the app's own later changes.
    /// Returns counts only.
    pub fn import_storage_state(&mut self, value: &Value) -> JxResult<Value> {
        let state = parse_storage_state(value)?;
        let local_storage_entries: usize = state.origins.iter().map(|o| o.entries.len()).sum();

        // localStorage via per-origin init scripts retained on the
        // session, so current and future tabs apply it on navigation
        // to the origin (DOMStorage.setDOMStorageItem needs a live
        // frame for the origin, which an import must not require).
        // Merged state stays within the same caps as one document.
        if !state.origins.is_empty() {
            let previous = self.imported_local_storage.clone();
            let mut merged = previous.clone();
            for origin in &state.origins {
                let entries = merged.entry(origin.origin.clone()).or_default();
                for (name, value) in &origin.entries {
                    if let Some(existing) = entries.iter_mut().find(|(n, _)| n == name) {
                        existing.1 = value.clone();
                    } else {
                        entries.push((name.clone(), value.clone()));
                    }
                }
            }
            let total_entries: usize = merged.values().map(Vec::len).sum();
            let total_bytes: usize = merged
                .values()
                .flat_map(|entries| entries.iter())
                .map(|(name, value)| name.len() + value.len())
                .sum();
            if merged.len() > MAX_STATE_ORIGINS
                || total_entries > MAX_STORAGE_ENTRIES_TOTAL
                || total_bytes > MAX_STORAGE_TOTAL_BYTES
            {
                return Err(JxError::new(
                    ErrorKind::ResourceExhausted,
                    "merged imported localStorage would exceed the storage state caps",
                ));
            }
            for page in &mut self.pages {
                apply_imported_local_storage(page, &merged, &previous)?;
            }
            self.imported_local_storage = merged;
        }

        // Cookies in bounded chunks; session cookies omit expires.
        for chunk in state.cookies.chunks(100) {
            let cookies: Vec<Value> = chunk
                .iter()
                .map(|cookie| {
                    let mut out = json!({
                        "name": cookie.name,
                        "value": cookie.value,
                        "domain": cookie.domain,
                        "path": cookie.path,
                        "secure": cookie.secure,
                        "httpOnly": cookie.http_only,
                        "sameSite": cookie.same_site,
                    });
                    if cookie.expires != -1.0 {
                        out["expires"] = json!(cookie.expires);
                    }
                    out
                })
                .collect();
            self.active()?
                .conn
                .call("Network.setCookies", json!({ "cookies": cookies }))?;
        }
        // Network.setCookies has no per-cookie result; verify the
        // imported identities actually landed so a silent Chromium
        // rejection is an explicit error, not a logged-out surprise.
        if !state.cookies.is_empty() {
            let present = self
                .active()?
                .conn
                .call("Network.getAllCookies", json!({}))?
                .get("cookies")
                .and_then(Value::as_array)
                .cloned()
                .unwrap_or_default();
            for cookie in &state.cookies {
                let landed = present.iter().any(|raw| {
                    raw.get("name").and_then(Value::as_str) == Some(cookie.name.as_str())
                        && raw.get("value").and_then(Value::as_str) == Some(cookie.value.as_str())
                        && raw.get("domain").and_then(Value::as_str) == Some(cookie.domain.as_str())
                        && raw.get("path").and_then(Value::as_str) == Some(cookie.path.as_str())
                });
                if !landed {
                    return Err(invalid(format!(
                        "Chromium rejected storage state cookie {:?} for domain {:?}",
                        cookie.name, cookie.domain
                    )));
                }
            }
        }

        self.active()?.record(
            "import_storage_state",
            json!({
                "cookies": state.cookies.len(),
                "origins": state.origins.len(),
                "local_storage_entries": local_storage_entries,
            }),
        );
        self.touch();
        Ok(json!({
            "cookies": state.cookies.len(),
            "origins": state.origins.len(),
            "local_storage_entries": local_storage_entries,
        }))
    }

    /// Import a HAR document as exact-URL fulfill route rules.
    /// `options` may carry `url_pattern` (anchored glob filter) and
    /// `not_found` (`fallback` default, or `abort` to append an abort
    /// rule for the filtered pattern). Validation/conversion of the
    /// whole document happens before any rule is added, so a bad HAR
    /// never half-imports. Returns counts and rule ids only.
    pub fn import_har(&mut self, har: &Value, options: &Value) -> JxResult<Value> {
        let options = parse_har_options(options)?;
        let converted = convert_har(har, &options, &self.routes.list())?;
        let mut rules = converted.rules;
        if options.not_found_abort {
            rules.push((
                options
                    .url_pattern
                    .clone()
                    .unwrap_or_else(|| "*".to_string()),
                RouteAction::Abort {
                    error_reason: "BlockedByClient".to_string(),
                },
            ));
        }
        let rule_ids = self.routes.add_many(rules)?;
        let imported = converted.imported;
        self.active()?.record(
            "import_har",
            json!({
                "imported": imported,
                "skipped": converted.skipped,
                "headers_dropped": converted.headers_dropped,
            }),
        );
        self.touch();
        Ok(json!({
            "imported": imported,
            "skipped": converted.skipped,
            "skipped_reasons": converted.skipped_reasons,
            "headers_dropped": converted.headers_dropped,
            "body_bytes": converted.body_bytes,
            "rule_ids": rule_ids,
        }))
    }
}

impl Browser {
    /// Apply a validated storage state to a live session handle.
    /// Launch paths use this after spawn (closing the session on
    /// failure); ownership is the caller's responsibility, as with
    /// emulation applied at launch.
    pub fn import_storage_state_into(
        &self,
        handle: &SessionHandle,
        state: &Value,
    ) -> JxResult<Value> {
        let mut session = lock(handle);
        session.import_storage_state(state)
    }
}

#[derive(Debug, Default)]
struct HarOptions {
    url_pattern: Option<String>,
    not_found_abort: bool,
}

fn parse_har_options(value: &Value) -> JxResult<HarOptions> {
    if value.is_null() {
        return Ok(HarOptions::default());
    }
    let obj = value
        .as_object()
        .ok_or_else(|| invalid("HAR import options must be an object"))?;
    for key in obj.keys() {
        if !matches!(key.as_str(), "url_pattern" | "not_found") {
            return Err(invalid(format!(
                "HAR import options has unsupported field {key:?}"
            )));
        }
    }
    let url_pattern = match obj.get("url_pattern") {
        None | Some(Value::Null) => None,
        Some(Value::String(pattern)) => {
            if pattern.is_empty() || pattern.len() > 512 || pattern.chars().any(|c| c.is_control())
            {
                return Err(invalid(
                    "HAR import url_pattern must be 1..=512 bytes without controls",
                ));
            }
            Some(pattern.clone())
        }
        Some(_) => return Err(invalid("HAR import url_pattern must be a string")),
    };
    let not_found_abort = match obj.get("not_found") {
        None | Some(Value::Null) => false,
        Some(Value::String(v)) if v == "fallback" => false,
        Some(Value::String(v)) if v == "abort" => true,
        Some(_) => {
            return Err(invalid(
                "HAR import not_found must be \"fallback\" or \"abort\"",
            ))
        }
    };
    Ok(HarOptions {
        url_pattern,
        not_found_abort,
    })
}

struct ConvertedHar {
    rules: Vec<(String, RouteAction)>,
    imported: usize,
    skipped: usize,
    skipped_reasons: BTreeMap<String, usize>,
    headers_dropped: usize,
    body_bytes: usize,
}

/// Headers never stored in an imported rule: credentials (via the
/// shared sensitive-name rules) plus framing/hop-by-hop headers that
/// would desync the fulfilled response, and content-encoding (the
/// body handed to Chromium is already decoded text).
fn har_header_dropped(lower_name: &str) -> bool {
    is_sensitive_header(lower_name)
        || matches!(
            lower_name,
            "content-length"
                | "content-encoding"
                | "transfer-encoding"
                | "connection"
                | "keep-alive"
                | "proxy-connection"
                | "te"
                | "trailer"
                | "upgrade"
        )
}

fn convert_har(
    har: &Value,
    options: &HarOptions,
    existing: &[jx_network::routing::RouteRule],
) -> JxResult<ConvertedHar> {
    if serialized_len(har)? > MAX_HAR_BYTES {
        return Err(JxError::new(
            ErrorKind::ResourceExhausted,
            format!("HAR document exceeds {MAX_HAR_BYTES} bytes"),
        ));
    }
    let root = har
        .as_object()
        .ok_or_else(|| invalid("HAR document must be an object with a log field"))?;
    for key in root.keys() {
        if key != "log" {
            return Err(invalid(format!(
                "HAR document has unsupported field {key:?}; only log is imported"
            )));
        }
    }
    let log = root
        .get("log")
        .and_then(Value::as_object)
        .ok_or_else(|| invalid("HAR log must be an object"))?;
    if let Some(version) = log.get("version") {
        let version = version
            .as_str()
            .ok_or_else(|| invalid("HAR log.version must be a string"))?;
        if !matches!(version, "1.1" | "1.2") {
            return Err(invalid(format!(
                "unsupported HAR version {version:?}; use 1.1 or 1.2"
            )));
        }
    }
    let entries = log
        .get("entries")
        .and_then(Value::as_array)
        .ok_or_else(|| invalid("HAR log.entries must be an array"))?;
    if entries.len() > MAX_HAR_ENTRIES {
        return Err(JxError::new(
            ErrorKind::ResourceExhausted,
            format!("HAR document has more than {MAX_HAR_ENTRIES} entries"),
        ));
    }

    let mut out = ConvertedHar {
        rules: Vec::new(),
        imported: 0,
        skipped: 0,
        skipped_reasons: BTreeMap::new(),
        headers_dropped: 0,
        body_bytes: 0,
    };
    let skip = |out: &mut ConvertedHar, reason: &str| {
        out.skipped += 1;
        *out.skipped_reasons.entry(reason.to_string()).or_insert(0) += 1;
    };
    let mut seen_urls = BTreeSet::new();

    for (index, entry) in entries.iter().enumerate() {
        let what = format!("HAR entries[{index}]");
        let entry = entry
            .as_object()
            .ok_or_else(|| invalid(format!("{what} must be an object")))?;
        let request = entry
            .get("request")
            .and_then(Value::as_object)
            .ok_or_else(|| invalid(format!("{what}.request must be an object")))?;
        let response = entry
            .get("response")
            .and_then(Value::as_object)
            .ok_or_else(|| invalid(format!("{what}.response must be an object")))?;
        let method = request
            .get("method")
            .and_then(Value::as_str)
            .ok_or_else(|| invalid(format!("{what}.request.method must be a string")))?;
        let raw_url = request
            .get("url")
            .and_then(Value::as_str)
            .ok_or_else(|| invalid(format!("{what}.request.url must be a string")))?;
        let status = response
            .get("status")
            .and_then(Value::as_u64)
            .ok_or_else(|| invalid(format!("{what}.response.status must be an integer")))?;
        let content = response
            .get("content")
            .and_then(Value::as_object)
            .ok_or_else(|| invalid(format!("{what}.response.content must be an object")))?;
        if let Some(headers) = response.get("headers") {
            let headers = headers
                .as_array()
                .ok_or_else(|| invalid(format!("{what}.response.headers must be an array")))?;
            if headers.len() > MAX_HAR_HEADERS_PER_ENTRY {
                return Err(JxError::new(
                    ErrorKind::ResourceExhausted,
                    format!("{what}.response.headers exceeds {MAX_HAR_HEADERS_PER_ENTRY}"),
                ));
            }
            for header in headers {
                let header = header.as_object().ok_or_else(|| {
                    invalid(format!("{what}.response.headers entries must be objects"))
                })?;
                if header.get("name").and_then(Value::as_str).is_none()
                    || header.get("value").and_then(Value::as_str).is_none()
                {
                    return Err(invalid(format!(
                        "{what}.response.headers entries need string name and value"
                    )));
                }
            }
        }
        if let Some(text) = content.get("text") {
            if !text.is_string() {
                return Err(invalid(format!(
                    "{what}.response.content.text must be a string"
                )));
            }
        }
        if let Some(encoding) = content.get("encoding") {
            if !encoding.is_string() {
                return Err(invalid(format!(
                    "{what}.response.content.encoding must be a string"
                )));
            }
        }
        if let Some(mime) = content.get("mimeType") {
            if !mime.is_string() {
                return Err(invalid(format!(
                    "{what}.response.content.mimeType must be a string"
                )));
            }
        }

        // Semantic skips: well-formed HAR this runtime cannot mock
        // exactly. Counted with reasons, never silently imported as
        // something else.
        if method != "GET" {
            skip(&mut out, "non_get_method");
            continue;
        }
        // Fragments are never sent to the network; the Fetch domain
        // sees the URL without one.
        let url = raw_url.split('#').next().unwrap_or(raw_url);
        // Exact-URL pattern: glob metacharacters in the recorded URL
        // (query `?`, literal `*`, backslashes) are escaped so the
        // rule matches this URL and no other.
        let pattern: String = url
            .chars()
            .flat_map(|c| {
                if matches!(c, '*' | '?' | '\\') {
                    vec!['\\', c]
                } else {
                    vec![c]
                }
            })
            .collect();
        if !(url.starts_with("http://") || url.starts_with("https://"))
            || pattern.len() > 512
            || url.chars().any(|c| c.is_control() || c == ' ')
            || url
                .split("://")
                .nth(1)
                .is_some_and(|rest| rest.split('/').next().unwrap_or("").contains('@'))
        {
            // Userinfo would park credentials in a listed rule
            // pattern; over-long URLs exceed the pattern cap.
            skip(&mut out, "unsupported_url");
            continue;
        }
        if let Some(pattern) = &options.url_pattern {
            if !glob_match(pattern, url) {
                skip(&mut out, "url_pattern_mismatch");
                continue;
            }
        }
        if !(200..=599).contains(&status) {
            skip(&mut out, "unsupported_status");
            continue;
        }
        let Some(text) = content.get("text").and_then(Value::as_str) else {
            skip(&mut out, "missing_body");
            continue;
        };
        let body = match content.get("encoding").and_then(Value::as_str) {
            None => text.to_string(),
            Some("base64") => {
                let decoded = crate::page::base64_decode(text).map_err(|_| {
                    invalid(format!("{what}.response.content.text is not valid base64"))
                })?;
                match String::from_utf8(decoded) {
                    Ok(body) => body,
                    Err(_) => {
                        skip(&mut out, "non_utf8_body");
                        continue;
                    }
                }
            }
            Some(_) => {
                skip(&mut out, "unsupported_encoding");
                continue;
            }
        };
        if matches!(status, 204 | 205 | 304) && !body.is_empty() {
            skip(&mut out, "status_body_mismatch");
            continue;
        }
        if body.len() > MAX_FULFILL_BODY || out.body_bytes + body.len() > MAX_HAR_TOTAL_BODY_BYTES {
            skip(&mut out, "body_too_large");
            continue;
        }
        if !seen_urls.insert(url.to_string()) {
            // First recording wins; route rules cannot distinguish
            // later responses for the same URL.
            skip(&mut out, "duplicate_url");
            continue;
        }
        if existing.iter().any(|rule| glob_match(&rule.pattern, url)) {
            // An earlier rule already decides this URL; appending
            // would create an unreachable mock.
            skip(&mut out, "shadowed_by_existing_rule");
            continue;
        }

        let mut headers: Vec<(String, String)> = Vec::new();
        let mut headers_ok = true;
        if let Some(raw_headers) = response.get("headers").and_then(Value::as_array) {
            for header in raw_headers {
                let name = header["name"].as_str().unwrap_or_default();
                let value = header["value"].as_str().unwrap_or_default();
                let lower = name.to_ascii_lowercase();
                if har_header_dropped(&lower) {
                    out.headers_dropped += 1;
                    continue;
                }
                if lower == "content-type"
                    && headers
                        .iter()
                        .any(|(n, _)| n.eq_ignore_ascii_case("content-type"))
                {
                    out.headers_dropped += 1;
                    continue;
                }
                headers.push((name.to_string(), value.to_string()));
            }
        }
        if !headers
            .iter()
            .any(|(n, _)| n.eq_ignore_ascii_case("content-type"))
        {
            if let Some(mime) = content.get("mimeType").and_then(Value::as_str) {
                if !mime.is_empty() {
                    headers.push(("Content-Type".to_string(), mime.to_string()));
                }
            }
        }
        let action = RouteAction::Fulfill {
            status: status as u16,
            headers,
            body,
        };
        if jx_network::routing::RouteRule::validate(&pattern, &action).is_err() {
            headers_ok = false;
        }
        if !headers_ok {
            skip(&mut out, "invalid_headers");
            continue;
        }
        if let RouteAction::Fulfill { body, .. } = &action {
            out.body_bytes += body.len();
        }
        out.rules.push((pattern, action));
        out.imported += 1;
    }

    if existing.len() + out.rules.len() > MAX_ROUTE_RULES {
        return Err(JxError::new(
            ErrorKind::ResourceExhausted,
            format!(
                "HAR import would exceed the route rule limit ({MAX_ROUTE_RULES} per session); nothing was imported"
            ),
        ));
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn cookie() -> Value {
        json!({
            "name": "session", "value": "abc123", "domain": "127.0.0.1",
            "path": "/", "expires": -1, "httpOnly": true, "secure": false,
            "sameSite": "Lax"
        })
    }

    fn state() -> Value {
        json!({
            "cookies": [cookie()],
            "origins": [{
                "origin": "http://127.0.0.1:8080",
                "localStorage": [{ "name": "token", "value": "xyz" }]
            }]
        })
    }

    #[test]
    fn playwright_shaped_state_validates() {
        let parsed = parse_storage_state(&state()).unwrap();
        assert_eq!(parsed.cookies.len(), 1);
        assert_eq!(parsed.origins[0].entries[0].0, "token");
        // Empty state is valid Playwright output.
        assert!(validate_storage_state(&json!({ "cookies": [], "origins": [] })).is_ok());
    }

    #[test]
    fn malicious_storage_states_are_rejected() {
        let mut cases: Vec<Value> = Vec::new();
        // Unsupported state kinds must fail loudly, never drop.
        let mut v = state();
        v["sessionStorage"] = json!([]);
        cases.push(v);
        let mut v = state();
        v["origins"][0]["indexedDB"] = json!([]);
        cases.push(v);
        let mut v = state();
        v["version"] = json!(1);
        cases.push(v);
        // Cookie shape: extra/missing fields, bad types.
        let mut v = state();
        v["cookies"][0]["url"] = json!("http://127.0.0.1/");
        cases.push(v);
        let mut v = state();
        v["cookies"][0].as_object_mut().unwrap().remove("sameSite");
        cases.push(v);
        let mut v = state();
        v["cookies"][0]["expires"] = json!("tomorrow");
        cases.push(v);
        let mut v = state();
        v["cookies"][0]["expires"] = json!(0);
        cases.push(v);
        // Cookie semantics Chromium would reject/downgrade.
        let mut v = state();
        v["cookies"][0]["sameSite"] = json!("None");
        cases.push(v);
        let mut v = state();
        v["cookies"][0]["name"] = json!("__Host-session");
        cases.push(v);
        let mut v = state();
        v["cookies"][0]["domain"] = json!("https://evil.example");
        cases.push(v);
        let mut v = state();
        v["cookies"][0]["domain"] = json!("*.example.com");
        cases.push(v);
        let mut v = state();
        v["cookies"][0]["value"] = json!("a;b");
        cases.push(v);
        // Duplicates are ambiguous.
        let mut v = state();
        v["cookies"] = json!([cookie(), cookie()]);
        cases.push(v);
        let mut v = state();
        v["origins"][0]["localStorage"] = json!([
            { "name": "token", "value": "a" },
            { "name": "token", "value": "b" }
        ]);
        cases.push(v);
        // Origins must be canonical: no path/userinfo/default port.
        for origin in [
            "http://127.0.0.1:8080/app",
            "http://user:pass@127.0.0.1:8080",
            "http://example.com:80",
            "https://EXAMPLE.com",
            "file:///etc/passwd",
            "javascript:alert(1)",
        ] {
            let mut v = state();
            v["origins"][0]["origin"] = json!(origin);
            cases.push(v);
        }
        for (i, case) in cases.iter().enumerate() {
            assert!(
                validate_storage_state(case).is_err(),
                "case {i} must be rejected: {case}"
            );
        }
    }

    fn har(entries: Value) -> Value {
        json!({ "log": { "version": "1.2", "creator": { "name": "test" }, "entries": entries } })
    }

    fn entry(method: &str, url: &str, status: u64, text: Option<&str>) -> Value {
        let mut content = json!({ "size": 0, "mimeType": "application/json" });
        if let Some(text) = text {
            content["text"] = json!(text);
        }
        json!({
            "request": { "method": method, "url": url, "headers": [] },
            "response": {
                "status": status,
                "headers": [
                    { "name": "Content-Type", "value": "application/json" },
                    { "name": "Set-Cookie", "value": "session=secret" },
                    { "name": "X-Api-Key", "value": "secret" },
                    { "name": "Content-Length", "value": "999" }
                ],
                "content": content
            }
        })
    }

    #[test]
    fn har_conversion_drops_secrets_and_skips_unmockable() {
        let doc = har(json!([
            entry(
                "GET",
                "https://api.example.com/items",
                200,
                Some("{\"ok\":true}")
            ),
            entry("POST", "https://api.example.com/items", 200, Some("{}")),
            entry(
                "GET",
                "https://api.example.com/items",
                200,
                Some("{\"ok\":false}")
            ),
            entry("GET", "https://api.example.com/search?q=*", 200, Some("{}")),
            entry(
                "GET",
                "https://user:pass@api.example.com/private",
                200,
                Some("{}")
            ),
            entry("GET", "https://api.example.com/nobody", 200, None),
            entry("GET", "https://api.example.com/failed", 0, Some("")),
        ]));
        let converted = convert_har(&doc, &HarOptions::default(), &[]).unwrap();
        // The query-string entry imports too, with its `?`/`*`
        // escaped so the rule is exact.
        assert_eq!(converted.imported, 2);
        assert_eq!(converted.skipped, 5);
        assert_eq!(converted.headers_dropped, 6);
        assert_eq!(
            converted.rules[1].0,
            r"https://api.example.com/search\?q=\*"
        );
        let (pattern, action) = &converted.rules[0];
        assert_eq!(pattern, "https://api.example.com/items");
        let RouteAction::Fulfill { headers, body, .. } = action else {
            panic!("fulfill rule");
        };
        assert_eq!(body, "{\"ok\":true}");
        assert!(headers
            .iter()
            .all(|(n, v)| !v.contains("secret") && !n.eq_ignore_ascii_case("content-length")));
        // The list view never echoes the body and redacts headers.
        let listed = jx_network::routing::RouteRule {
            id: 1,
            pattern: pattern.clone(),
            action: action.clone(),
        }
        .to_json();
        assert!(!listed.to_string().contains("ok"));
        assert!(!listed.to_string().contains("secret"));
    }

    #[test]
    fn har_base64_and_malformed_documents() {
        let mut e = entry(
            "GET",
            "https://api.example.com/b64",
            201,
            Some("eyJvayI6dHJ1ZX0="),
        );
        e["response"]["content"]["encoding"] = json!("base64");
        let converted = convert_har(&har(json!([e])), &HarOptions::default(), &[]).unwrap();
        assert_eq!(converted.imported, 1);
        let RouteAction::Fulfill { status, body, .. } = &converted.rules[0].1 else {
            panic!("fulfill rule");
        };
        assert_eq!(*status, 201);
        assert_eq!(body, "{\"ok\":true}");

        assert!(convert_har(&json!({}), &HarOptions::default(), &[]).is_err());
        assert!(convert_har(
            &json!({ "log": { "version": "9.9", "entries": [] } }),
            &HarOptions::default(),
            &[]
        )
        .is_err());
        assert!(convert_har(
            &har(json!([{ "request": { "method": "GET" } }])),
            &HarOptions::default(),
            &[]
        )
        .is_err());
        assert!(parse_har_options(&json!({ "not_found": "explode" })).is_err());
        assert!(parse_har_options(&json!({ "update": true })).is_err());
    }
}
