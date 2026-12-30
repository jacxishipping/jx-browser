//! Session checkpoints: opt-in persistence/resume across server restarts.
//!
//! A checkpoint captures enough of a live session to recreate it in a
//! fresh session after the server (or the session) dies: tab URLs and
//! the active tab, cookies + current-origin localStorage (the same
//! storage-state auth profiles use), test emulation, dialog/popup
//! policy, and request-routing rules.
//!
//! Security contract:
//! - Checkpoint files are credentials (cookies, storage, tab URLs may
//!   carry tokens): `checkpoints/<owner>/<id>.json` under the data
//!   dir, directories `0700`, files `0600`, atomic write via a
//!   same-directory temp file + rename. They are never logged and
//!   list/create responses carry redacted URLs only.
//! - Owner isolation is structural: the owner is a validated path
//!   component, so one owner's checkpoints are unreachable from
//!   another owner's namespace (scoped tokens are forced to their own
//!   name by the REST layer, like auth profiles).
//! - Never persisted: typed/filled text, dialog prompt text,
//!   human-takeover state (restored sessions start `idle`), usage
//!   counters (restore starts at zero; quota is the caller's), browser
//!   permission grants (re-granting camera/mic/clipboard silently on
//!   restore would bypass the ADMIN decision), response-body capture
//!   (always off after restore), and route-rule *fulfill bodies and
//!   headers* — a planted mock body/header can carry test credentials,
//!   so fulfill rules restore with an empty body and only their
//!   `content-type` header; the drop is counted in the checkpoint
//!   metadata and named in the restore report. Abort/continue rules
//!   restore exactly. Continue rules still pass the full SSRF policy
//!   on restore; a checkpoint can never allowlist anything.
//! - Bounded: at most [`MAX_CHECKPOINTS_PER_OWNER`] per owner (create
//!   fails explicitly, nothing is silently evicted), at most
//!   [`MAX_CHECKPOINT_BYTES`] per file, TTL default 7 days (60 s to
//!   30 days), expired checkpoints are pruned on list/create/restore.
//! - The session permission level is not stored: restore takes the
//!   caller's permission like a fresh launch, so a checkpoint cannot
//!   smuggle privilege across a restart.

use crate::browser::{lock, Browser};
use crate::emulation::EmulationOptions;
use crate::page::DialogPolicy;
use crate::session::{Session, SessionOptions, MAX_TABS};
use crate::tabs::PopupPolicy;
use jx_core::{BrowserMode, CheckpointId, ErrorKind, JxError, JxResult, Permission, SessionId};
use jx_network::routing::{RouteAction, RouteRule, MAX_ROUTE_RULES};
use serde_json::{json, Value};
use std::path::{Path, PathBuf};
use std::time::Duration;

/// Maximum checkpoints kept per owner.
pub const MAX_CHECKPOINTS_PER_OWNER: usize = 32;
/// Maximum serialized checkpoint size (storage state dominates).
pub const MAX_CHECKPOINT_BYTES: usize = 8 * 1024 * 1024;
/// Default checkpoint lifetime: 7 days.
pub const DEFAULT_CHECKPOINT_TTL_SECONDS: u64 = 7 * 24 * 3600;
/// Longest accepted TTL: 30 days.
pub const MAX_CHECKPOINT_TTL_SECONDS: u64 = 30 * 24 * 3600;
const MAX_TAB_URL_BYTES: usize = 8192;

fn now_ms() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

/// Validate a value that becomes a path component (owner, label).
/// Same charset as auth profiles.
pub(crate) fn validate_component(what: &str, v: &str) -> JxResult<()> {
    if v.is_empty()
        || v.len() > 64
        || !v
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-' | '@'))
        || v.contains("..")
    {
        return Err(JxError::invalid_argument(format!(
            "{what} must be 1-64 chars of [A-Za-z0-9._@-]"
        )));
    }
    Ok(())
}

fn validate_checkpoint_id(id: &str) -> JxResult<()> {
    let ok =
        id.len() == 20 && id.starts_with("chk_") && id[4..].chars().all(|c| c.is_ascii_hexdigit());
    if !ok {
        return Err(JxError::invalid_argument(
            "checkpoint_id must be a chk_ id returned by checkpoint creation",
        ));
    }
    Ok(())
}

fn owner_dir(root: &Path, owner: &str) -> JxResult<PathBuf> {
    validate_component("owner", owner)?;
    Ok(root.join(owner))
}

fn checkpoint_path(root: &Path, owner: &str, id: &str) -> JxResult<PathBuf> {
    validate_checkpoint_id(id)?;
    Ok(owner_dir(root, owner)?.join(format!("{id}.json")))
}

/// Atomic credential-file write: temp file in the same directory
/// (created `0600` on Unix so there is no permissive window), fsync,
/// rename over the target.
fn write_atomic(path: &Path, bytes: &[u8]) -> JxResult<()> {
    let dir = path
        .parent()
        .ok_or_else(|| JxError::new(ErrorKind::Io, "checkpoint path has no parent directory"))?;
    std::fs::create_dir_all(dir)?;
    jx_platform::restrict_permissions(dir);
    let tmp = dir.join(format!(".tmp-{}-{}.json", std::process::id(), now_ms()));
    {
        let mut opts = std::fs::OpenOptions::new();
        opts.write(true).create_new(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            opts.mode(0o600);
        }
        let mut file = opts.open(&tmp)?;
        use std::io::Write;
        file.write_all(bytes)?;
        file.sync_all()?;
    }
    jx_platform::restrict_file_permissions(&tmp);
    if let Err(e) = std::fs::rename(&tmp, path) {
        let _ = std::fs::remove_file(&tmp);
        return Err(e.into());
    }
    jx_platform::restrict_file_permissions(path);
    Ok(())
}

/// Read + parse one checkpoint file, enforcing the size cap before
/// reading it whole. Corruption is an explicit error, never a
/// half-restore.
fn read_checkpoint(path: &Path) -> JxResult<Value> {
    let meta = std::fs::metadata(path)
        .map_err(|_| JxError::not_found("no such checkpoint for this owner"))?;
    if meta.len() as usize > MAX_CHECKPOINT_BYTES {
        return Err(JxError::invalid_argument(format!(
            "corrupt checkpoint: file exceeds {MAX_CHECKPOINT_BYTES} bytes"
        )));
    }
    let raw = std::fs::read_to_string(path)?;
    let value: Value = serde_json::from_str(&raw)
        .map_err(|e| JxError::invalid_argument(format!("corrupt checkpoint: {e}")))?;
    validate_checkpoint(&value)?;
    Ok(value)
}

fn corrupt(what: &str) -> JxError {
    JxError::invalid_argument(format!("corrupt checkpoint: {what}"))
}

/// Structural validation of a parsed checkpoint (bounds included), so
/// restore never acts on unbounded or malformed state.
fn validate_checkpoint(v: &Value) -> JxResult<()> {
    if v.get("version").and_then(Value::as_u64) != Some(1) {
        return Err(corrupt("unsupported version"));
    }
    let state = v.get("state").ok_or_else(|| corrupt("missing state"))?;
    let tabs = state
        .get("tabs")
        .and_then(Value::as_array)
        .ok_or_else(|| corrupt("missing tabs"))?;
    if tabs.is_empty() || tabs.len() > MAX_TABS {
        return Err(corrupt("tab count out of bounds"));
    }
    for tab in tabs {
        let url = tab
            .get("url")
            .and_then(Value::as_str)
            .ok_or_else(|| corrupt("tab without url"))?;
        if url.len() > MAX_TAB_URL_BYTES {
            return Err(corrupt("tab url too long"));
        }
    }
    let active = state.get("active_tab").and_then(Value::as_u64).unwrap_or(0) as usize;
    if active >= tabs.len() {
        return Err(corrupt("active_tab out of bounds"));
    }
    if let Some(emu) = state.get("emulation").filter(|e| !e.is_null()) {
        EmulationOptions::from_json(emu).map_err(|_| corrupt("invalid emulation"))?;
    }
    if let Some(s) = state.get("dialog_policy").and_then(Value::as_str) {
        if DialogPolicy::parse(s).is_none() {
            return Err(corrupt("invalid dialog_policy"));
        }
    }
    if let Some(s) = state.get("popup_policy").and_then(Value::as_str) {
        if PopupPolicy::parse(s).is_none() {
            return Err(corrupt("invalid popup_policy"));
        }
    }
    let routes = state
        .get("routes")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    if routes.len() > MAX_ROUTE_RULES {
        return Err(corrupt("too many route rules"));
    }
    for rule in &routes {
        let (pattern, action) = parse_route(rule).map_err(|_| corrupt("invalid route rule"))?;
        RouteRule::validate(&pattern, &action).map_err(|_| corrupt("invalid route rule"))?;
    }
    let storage = state.get("storage").cloned().unwrap_or(json!({}));
    if let Some(cookies) = storage.get("cookies") {
        if !cookies.is_array() || cookies.as_array().is_some_and(|c| c.len() > 5000) {
            return Err(corrupt("invalid cookies"));
        }
    }
    if let Some(origins) = storage.get("origins") {
        if !origins.is_array() || origins.as_array().is_some_and(|o| o.len() > 64) {
            return Err(corrupt("invalid origins"));
        }
    }
    Ok(())
}

/// Parse one stored route rule. Fulfill bodies/headers were dropped at
/// capture time; only `content-type` survives.
fn parse_route(rule: &Value) -> JxResult<(String, RouteAction)> {
    let pattern = rule
        .get("pattern")
        .and_then(Value::as_str)
        .ok_or_else(|| JxError::invalid_argument("route rule without pattern"))?
        .to_string();
    let action = match rule.get("action").and_then(Value::as_str) {
        Some("fulfill") => {
            let status = rule.get("status").and_then(Value::as_u64).unwrap_or(200) as u16;
            let mut headers = Vec::new();
            if let Some(ct) = rule
                .get("headers")
                .and_then(|h| h.get("content-type"))
                .and_then(Value::as_str)
            {
                headers.push(("content-type".to_string(), ct.to_string()));
            }
            RouteAction::Fulfill {
                status,
                headers,
                body: String::new(),
            }
        }
        Some("abort") => RouteAction::Abort {
            error_reason: rule
                .get("error_reason")
                .and_then(Value::as_str)
                .unwrap_or("Aborted")
                .to_string(),
        },
        Some("continue") => RouteAction::Continue,
        _ => return Err(JxError::invalid_argument("route rule with unknown action")),
    };
    Ok((pattern, action))
}

/// Public metadata view: redacted URLs, counts, no credential values.
fn meta_view(v: &Value, bytes: u64) -> Value {
    let state = v.get("state").cloned().unwrap_or(json!({}));
    let tabs: Vec<Value> = state
        .get("tabs")
        .and_then(Value::as_array)
        .map(|tabs| {
            tabs.iter()
                .map(|t| {
                    json!({
                        "url": jx_network::redact::redact_url(
                            t.get("url").and_then(Value::as_str).unwrap_or("")
                        ),
                    })
                })
                .collect()
        })
        .unwrap_or_default();
    json!({
        "checkpoint_id": v.get("id"),
        "name": v.get("name"),
        "owner": v.get("owner"),
        "created_at_ms": v.get("created_at_ms"),
        "expires_at_ms": v.get("expires_at_ms"),
        "mode": v.get("mode"),
        "isolation": v.get("isolation"),
        "tabs": tabs,
        "active_tab": state.get("active_tab"),
        "route_rules": state.get("routes").and_then(Value::as_array).map_or(0, Vec::len),
        "fulfill_bodies_dropped": state.get("fulfill_bodies_dropped").cloned().unwrap_or(json!(0)),
        "bytes": bytes,
    })
}

fn is_expired(v: &Value) -> bool {
    v.get("expires_at_ms")
        .and_then(Value::as_u64)
        .is_some_and(|exp| exp <= now_ms())
}

/// Scan an owner's checkpoint directory, pruning expired files.
/// Returns (id, path, parsed-or-corrupt) entries, bounded by the
/// per-owner cap plus slack for foreign files.
type ScannedCheckpoint = (String, PathBuf, Result<Value, JxError>);

fn scan_owner(root: &Path, owner: &str) -> JxResult<Vec<ScannedCheckpoint>> {
    let dir = owner_dir(root, owner)?;
    let mut out = Vec::new();
    let Ok(entries) = std::fs::read_dir(&dir) else {
        return Ok(out);
    };
    for entry in entries.flatten() {
        if out.len() >= MAX_CHECKPOINTS_PER_OWNER * 2 {
            break;
        }
        let name = entry.file_name().to_string_lossy().into_owned();
        let Some(id) = name.strip_suffix(".json") else {
            continue;
        };
        if validate_checkpoint_id(id).is_err() {
            continue;
        }
        let path = entry.path();
        match read_checkpoint(&path) {
            Ok(v) if is_expired(&v) => {
                let _ = std::fs::remove_file(&path);
            }
            parsed => out.push((id.to_string(), path, parsed)),
        }
    }
    out.sort_by(|a, b| a.0.cmp(&b.0));
    Ok(out)
}

impl Session {
    /// Capture checkpoint state (see module docs for what is and is
    /// not persisted). The returned value contains credentials.
    pub fn capture_checkpoint_state(&mut self) -> JxResult<Value> {
        self.sync_tabs();
        let mut tabs = Vec::new();
        for page in &mut self.pages {
            let (_, url) = page.title_and_url().unwrap_or_default();
            tabs.push(json!({ "url": url }));
        }
        if tabs.is_empty() {
            tabs.push(json!({ "url": "about:blank" }));
        }
        let storage = self.capture_storage_state()?;
        // Emulation wire form carries nulls; store only set fields so
        // the strict parser accepts it back.
        let mut emulation = self.emulation.to_json();
        if let Some(obj) = emulation.as_object_mut() {
            obj.retain(|_, v| !v.is_null());
        }
        let emulation = if emulation.as_object().is_some_and(|o| o.is_empty()) {
            Value::Null
        } else {
            emulation
        };
        let mut routes = Vec::new();
        let mut fulfill_bodies_dropped = 0u64;
        for rule in self.routes.list() {
            match &rule.action {
                RouteAction::Fulfill {
                    status,
                    headers,
                    body,
                } => {
                    // Bodies and headers can carry planted test
                    // credentials; only content-type is restored.
                    if !body.is_empty() {
                        fulfill_bodies_dropped += 1;
                    }
                    let mut kept = serde_json::Map::new();
                    for (name, value) in headers {
                        if name.eq_ignore_ascii_case("content-type") {
                            kept.insert("content-type".to_string(), json!(value));
                        }
                    }
                    routes.push(json!({
                        "pattern": rule.pattern,
                        "action": "fulfill",
                        "status": status,
                        "headers": kept,
                        "body_bytes": body.len(),
                    }));
                }
                RouteAction::Abort { error_reason } => routes.push(json!({
                    "pattern": rule.pattern,
                    "action": "abort",
                    "error_reason": error_reason,
                })),
                RouteAction::Continue => routes.push(json!({
                    "pattern": rule.pattern,
                    "action": "continue",
                })),
            }
        }
        Ok(json!({
            "tabs": tabs,
            "active_tab": self.active_page.min(tabs.len() - 1),
            "storage": storage,
            "emulation": emulation,
            "dialog_policy": self.dialog_policy.as_str(),
            "popup_policy": self.popup_policy.as_str(),
            "routes": routes,
            "fulfill_bodies_dropped": fulfill_bodies_dropped,
        }))
    }

    /// Apply checkpoint state to this (fresh) session. Returns
    /// warnings for parts that could not be restored exactly
    /// (dropped fulfill bodies, a tab URL the current policy
    /// refuses); hard failures (storage/emulation) are errors.
    /// Body capture and permission grants are never restored.
    pub fn apply_checkpoint_state(&mut self, state: &Value) -> JxResult<Vec<String>> {
        let mut warnings = Vec::new();
        if let Some(s) = state.get("dialog_policy").and_then(Value::as_str) {
            if let Some(policy) = DialogPolicy::parse(s) {
                // Prompt text is never persisted.
                self.set_dialog_policy(policy, None)?;
            }
        }
        if let Some(s) = state.get("popup_policy").and_then(Value::as_str) {
            if let Some(policy) = PopupPolicy::parse(s) {
                self.set_popup_policy(policy);
            }
        }
        if let Some(routes) = state.get("routes").and_then(Value::as_array) {
            for rule in routes {
                let (pattern, action) = parse_route(rule)?;
                self.routes.add(&pattern, action)?;
            }
        }
        let dropped = state
            .get("fulfill_bodies_dropped")
            .and_then(Value::as_u64)
            .unwrap_or(0);
        if dropped > 0 {
            warnings.push(format!(
                "{dropped} fulfill route rule(s) restored with empty bodies (bodies/headers are never persisted)"
            ));
        }
        if let Some(emu) = state.get("emulation").filter(|e| !e.is_null()) {
            let options = EmulationOptions::from_json(emu)?;
            if !options.is_empty() {
                self.set_emulation(&options)?;
            }
        }
        if let Some(storage) = state.get("storage") {
            self.restore_storage_state_value(storage)?;
        }
        // Tabs last: cookies/localStorage init scripts and route
        // rules must be in place before the first navigation.
        let tabs = state
            .get("tabs")
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default();
        let active = state.get("active_tab").and_then(Value::as_u64).unwrap_or(0) as usize;
        for (i, tab) in tabs.iter().enumerate() {
            let url = tab.get("url").and_then(Value::as_str).unwrap_or("");
            if i > 0 {
                let mut opts = SessionOptions::new(
                    self.owner.clone(),
                    PathBuf::new(),
                    std::env::temp_dir().join("jx-checkpoint-unused"),
                );
                opts.policy = self.policy.clone();
                opts.navigation_timeout = self.navigation_timeout;
                opts.action_timeout = self.action_timeout;
                if let Err(e) = self.new_page(&opts) {
                    warnings.push(format!("tab {} could not be opened: {e}", i + 1));
                    continue;
                }
            }
            if url.is_empty() || url == "about:blank" {
                continue;
            }
            let page = self.active()?;
            if let Err(e) = page.goto(url) {
                warnings.push(format!(
                    "tab {} url {} could not be restored: {e}",
                    i + 1,
                    jx_network::redact::redact_url(url)
                ));
            }
        }
        if active < self.pages.len() {
            self.active_page = active;
        }
        self.touch();
        Ok(warnings)
    }
}

impl Browser {
    fn checkpoints_root(&self) -> PathBuf {
        self.handle.paths.checkpoints.clone()
    }

    /// Checkpoint a live session for its owner. The caller authorizes
    /// the operation (ManageSession/ADMIN, like saving an auth
    /// profile); ownership is re-checked here.
    pub fn create_checkpoint(
        &self,
        id: &SessionId,
        owner: &str,
        name: Option<&str>,
        ttl_seconds: Option<u64>,
    ) -> JxResult<Value> {
        if let Some(name) = name {
            validate_component("checkpoint name", name)?;
        }
        let ttl = ttl_seconds.unwrap_or(DEFAULT_CHECKPOINT_TTL_SECONDS);
        if !(60..=MAX_CHECKPOINT_TTL_SECONDS).contains(&ttl) {
            return Err(JxError::invalid_argument(format!(
                "ttl_seconds must be 60..={MAX_CHECKPOINT_TTL_SECONDS}"
            )));
        }
        let root = self.checkpoints_root();
        // Prune expired, then enforce the cap explicitly.
        let existing = scan_owner(&root, owner)?;
        if existing.len() >= MAX_CHECKPOINTS_PER_OWNER {
            return Err(JxError::new(
                ErrorKind::ResourceExhausted,
                format!(
                    "checkpoint limit reached ({MAX_CHECKPOINTS_PER_OWNER} per owner); delete one first"
                ),
            ));
        }
        let handle = self
            .handle_of(id)
            .ok_or_else(|| JxError::not_found(format!("no session {id}")))?;
        let (state, mode, isolation) = {
            let mut session = lock(&handle);
            if session.owner != owner {
                return Err(JxError::permission_denied(format!(
                    "session {id} belongs to {}, not {owner}",
                    session.owner
                )));
            }
            let state = session.capture_checkpoint_state()?;
            let isolation = if session.process.is_shared() {
                "context"
            } else {
                "process"
            };
            (state, session.mode, isolation)
        };
        let checkpoint_id = CheckpointId::new().to_string();
        let created = now_ms();
        let value = json!({
            "version": 1,
            "id": checkpoint_id,
            "name": name,
            "owner": owner,
            "source_session_id": id.to_string(),
            "created_at_ms": created,
            "expires_at_ms": created + ttl * 1000,
            "mode": mode.as_str(),
            "isolation": isolation,
            "state": state,
        });
        let bytes = serde_json::to_vec(&value)?;
        if bytes.len() > MAX_CHECKPOINT_BYTES {
            return Err(JxError::new(
                ErrorKind::ResourceExhausted,
                format!("checkpoint state exceeds {MAX_CHECKPOINT_BYTES} bytes; not saved"),
            ));
        }
        let path = checkpoint_path(&root, owner, &checkpoint_id)?;
        write_atomic(&path, &bytes)?;
        Ok(meta_view(&value, bytes.len() as u64))
    }

    /// List an owner's checkpoints (metadata only, redacted URLs).
    /// Expired files are pruned; corrupt files are reported as such
    /// rather than silently hidden.
    pub fn list_checkpoints(&self, owner: &str) -> JxResult<Value> {
        let root = self.checkpoints_root();
        let mut checkpoints = Vec::new();
        for (id, path, parsed) in scan_owner(&root, owner)? {
            match parsed {
                Ok(v) => {
                    let bytes = std::fs::metadata(&path).map(|m| m.len()).unwrap_or(0);
                    checkpoints.push(meta_view(&v, bytes));
                }
                Err(e) => checkpoints.push(json!({
                    "checkpoint_id": id,
                    "owner": owner,
                    "corrupt": true,
                    "error": e.to_string(),
                })),
            }
        }
        Ok(json!({ "owner": owner, "checkpoints": checkpoints }))
    }

    /// Delete one of an owner's checkpoints.
    pub fn delete_checkpoint(&self, owner: &str, checkpoint_id: &str) -> JxResult<Value> {
        let path = checkpoint_path(&self.checkpoints_root(), owner, checkpoint_id)?;
        std::fs::remove_file(&path)
            .map_err(|_| JxError::not_found("no such checkpoint for this owner"))?;
        Ok(json!({ "deleted": checkpoint_id, "owner": owner }))
    }

    /// Restore a checkpoint into a new session for `owner`. Mode and
    /// isolation default to the checkpoint's; permission, domain
    /// allowlist, session TTL and usage quota come from the caller
    /// exactly like a
    /// fresh launch (never from the checkpoint). Returns the session
    /// handle and a restore report (warnings included).
    #[allow(clippy::too_many_arguments)]
    pub fn restore_checkpoint(
        &self,
        owner: &str,
        checkpoint_id: &str,
        mode: Option<BrowserMode>,
        permission: Permission,
        isolation: Option<&str>,
        allowed_domains: &[String],
        ttl_seconds: u64,
        quota: jx_core::UsageQuota,
    ) -> JxResult<(crate::browser::SessionHandle, Value)> {
        let root = self.checkpoints_root();
        // Prune expired first so an expired checkpoint reads as gone.
        let _ = scan_owner(&root, owner)?;
        let path = checkpoint_path(&root, owner, checkpoint_id)?;
        let value = read_checkpoint(&path)?;
        if value.get("owner").and_then(Value::as_str) != Some(owner) {
            return Err(JxError::permission_denied(
                "checkpoint belongs to another owner",
            ));
        }
        let mode = mode
            .or_else(|| {
                value
                    .get("mode")
                    .and_then(Value::as_str)
                    .and_then(BrowserMode::parse)
            })
            .unwrap_or(self.handle.default_mode);
        let context_mode =
            match isolation.or_else(|| value.get("isolation").and_then(Value::as_str)) {
                None | Some("process") => false,
                Some("context") => true,
                Some(other) => {
                    return Err(JxError::invalid_argument(format!(
                        "unknown isolation {other}: use process or context"
                    )))
                }
            };
        let handle = if context_mode {
            self.new_session_context_quota(
                owner,
                mode,
                permission,
                None,
                allowed_domains,
                ttl_seconds,
                quota,
            )?
        } else {
            self.new_session_scoped_quota(
                owner,
                mode,
                permission,
                None,
                allowed_domains,
                ttl_seconds,
                quota,
            )?
        };
        let state = value.get("state").cloned().unwrap_or(json!({}));
        let applied = {
            let mut session = lock(&handle);
            session.apply_checkpoint_state(&state)
        };
        let warnings = match applied {
            Ok(w) => w,
            Err(e) => {
                let id = lock(&handle).id.clone();
                let _ = self.close_session(&id, Duration::from_secs(5));
                return Err(e);
            }
        };
        let (session_id, tabs) = {
            let mut session = lock(&handle);
            let info = session.info();
            (info.id, info.tabs.len())
        };
        Ok((
            handle,
            json!({
                "session_id": session_id,
                "checkpoint_id": checkpoint_id,
                "owner": owner,
                "mode": mode.as_str(),
                "isolation": if context_mode { "context" } else { "process" },
                "tabs_restored": tabs,
                "warnings": warnings,
            }),
        ))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn checkpoint_id_validation() {
        assert!(validate_checkpoint_id("chk_0123456789abcdef").is_ok());
        assert!(validate_checkpoint_id("chk_../etc/passwd").is_err());
        assert!(validate_checkpoint_id("ses_0123456789abcdef").is_err());
        assert!(validate_checkpoint_id("chk_0123").is_err());
    }

    #[test]
    fn validate_rejects_corrupt_shapes() {
        let good = json!({
            "version": 1,
            "state": {
                "tabs": [{ "url": "https://example.com/" }],
                "active_tab": 0,
                "routes": [{ "pattern": "https://x.test/*", "action": "abort", "error_reason": "Aborted" }],
                "storage": { "cookies": [], "origins": [] }
            }
        });
        assert!(validate_checkpoint(&good).is_ok());
        let mut bad = good.clone();
        bad["state"]["tabs"] = json!([]);
        assert!(validate_checkpoint(&bad).is_err());
        let mut bad = good.clone();
        bad["state"]["routes"] = json!([{ "pattern": "", "action": "continue" }]);
        assert!(validate_checkpoint(&bad).is_err());
        let mut bad = good;
        bad["version"] = json!(2);
        assert!(validate_checkpoint(&bad).is_err());
    }

    #[test]
    fn fulfill_restore_drops_body_and_headers() {
        let (pattern, action) = parse_route(&json!({
            "pattern": "https://api.test/*",
            "action": "fulfill",
            "status": 201,
            "headers": { "content-type": "application/json", "authorization": "Bearer x" },
            "body_bytes": 42
        }))
        .unwrap();
        assert_eq!(pattern, "https://api.test/*");
        match action {
            RouteAction::Fulfill {
                status,
                headers,
                body,
            } => {
                assert_eq!(status, 201);
                assert_eq!(
                    headers,
                    vec![("content-type".to_string(), "application/json".to_string())]
                );
                assert!(body.is_empty());
            }
            other => panic!("unexpected {other:?}"),
        }
    }
}
