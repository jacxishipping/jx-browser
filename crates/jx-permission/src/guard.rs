//! The permission guard: pure authorization decisions, no I/O.

use jx_core::Permission;
use std::collections::BTreeMap;
use std::collections::BTreeSet;

/// A browser operation, mapped to the minimum permission it needs.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Operation {
    // READ
    GetDom,
    GetAccessibilityTree,
    GetInteractiveElements,
    GetCompactPage,
    Screenshot,
    /// PDF of the page: same read-only output class as a screenshot.
    Pdf,
    GetText,
    /// Declarative structured extraction (fixed program, schema as
    /// data; not arbitrary JS, which stays ADMIN via Evaluate).
    Extract,
    GetStatus,
    Wait,
    GetDialogs,
    GetPopups,
    GetTabEvents,
    GetPermissions,
    /// Read takeover state / wait for the human (no page access).
    GetTakeover,
    /// Accessibility audit: fixed checks over the AX tree + composed
    /// DOM, same read-only class as the accessibility tree.
    A11yAudit,
    /// Read the bounded console-message ring.
    GetConsoleLogs,
    /// List page-change watches / wait for a change event.
    GetWatches,
    /// Form schema discovery: fixed scan, current values never
    /// returned. Same read-only class as extraction.
    GetFormSchema,
    /// Visual diff against a stored baseline: fixed in-page canvas
    /// program over two screenshots, read-only class.
    VisualDiff,
    // INTERACT
    Navigate,
    Click,
    Type,
    Fill,
    Press,
    Hover,
    Scroll,
    SelectOption,
    Check,
    DragAndDrop,
    SetDialogPolicy,
    SetPopupPolicy,
    Emulate,
    /// Replay a validated recorded step list. INTERACT for the
    /// step vocabulary itself; a replay containing upload_files
    /// additionally requires UploadFile (checked by the handler).
    Replay,
    /// Ask a human to take over (captcha/login/2FA). INTERACT: the
    /// agent only pauses itself; driving the page as the human is
    /// ADMIN (HumanInput/CompleteHuman) and never an agent surface.
    RequestHuman,
    /// Write text to the page clipboard. INTERACT: putting text on
    /// the clipboard is an action on the page; reading it back can
    /// exfiltrate whatever the user copied, so read is ADMIN.
    ClipboardWrite,
    /// Multi-field form fill (prevalidated). INTERACT like Fill;
    /// a fill targeting a file field additionally requires
    /// UploadFile (checked by the handler, refused in
    /// prevalidation before any mutation).
    FillForm,
    /// Capture/list/delete named visual baselines: writes/deletes
    /// owner-scoped files in the data dir, so INTERACT, not READ.
    ManageBaselines,
    // DOWNLOAD
    Download,
    /// Setting files on a file input exposes local files to the page,
    /// so it sits above INTERACT with downloads.
    UploadFile,
    // NETWORK
    GetNetworkLogs,
    InterceptNetwork,
    ManageCookies,
    /// Recording export carries URLs/locators like the trace bundle.
    ExportRecording,
    /// Start/stop a page-change watch. NETWORK: a watch polls in
    /// the background and may POST signed change events to an
    /// operator-allowlisted webhook host (egress), so it sits with
    /// the other network-surface operations, not READ.
    ManageWatches,
    // ADMIN
    /// Arbitrary JavaScript in the page: full page control (read
    /// non-HttpOnly cookies/storage, act as the logged-in user), so
    /// it sits with raw CDP at ADMIN, not INTERACT.
    Evaluate,
    /// Granting browser permissions (camera, microphone, clipboard,
    /// geolocation...) hands the page capabilities the user never
    /// approved in a prompt; same class as evaluate at ADMIN. (The
    /// narrower geolocation grant tied to test emulation stays
    /// INTERACT via `Emulate`.)
    ManageBrowserPermissions,
    /// Forward human mouse/keyboard input from the viewer. ADMIN:
    /// full page control as the logged-in user.
    HumanInput,
    /// Mark a takeover done/cancelled. ADMIN so a scoped agent token
    /// cannot self-approve its own request (operator token, or a
    /// scoped token whose ceiling is ADMIN, only).
    CompleteHuman,
    /// Read the clipboard: it may hold passwords/tokens the user
    /// copied outside the browser, so ADMIN like evaluate.
    ClipboardRead,
    ManageSession,
    ConfigureRuntime,
    ManagePermissions,
}

impl Operation {
    pub fn required(self) -> Permission {
        use Operation::*;
        match self {
            GetDom
            | GetAccessibilityTree
            | GetInteractiveElements
            | GetCompactPage
            | Screenshot
            | Pdf
            | GetText
            | Extract
            | GetStatus
            | Wait
            | GetDialogs
            | GetPopups
            | GetTabEvents
            | GetPermissions
            | GetTakeover
            | A11yAudit
            | GetConsoleLogs
            | GetWatches
            | GetFormSchema
            | VisualDiff => Permission::Read,
            Navigate | Click | Type | Fill | Press | Hover | Scroll | SelectOption | Check
            | DragAndDrop | SetDialogPolicy | SetPopupPolicy | Emulate | Replay | RequestHuman
            | ClipboardWrite | FillForm | ManageBaselines => Permission::Interact,
            Download | UploadFile => Permission::Download,
            GetNetworkLogs | InterceptNetwork | ManageCookies | ExportRecording | ManageWatches => {
                Permission::Network
            }
            Evaluate
            | ManageBrowserPermissions
            | HumanInput
            | CompleteHuman
            | ClipboardRead
            | ManageSession
            | ConfigureRuntime
            | ManagePermissions => Permission::Admin,
        }
    }

    pub fn name(self) -> &'static str {
        use Operation::*;
        match self {
            GetDom => "get_dom",
            GetAccessibilityTree => "get_accessibility_tree",
            GetInteractiveElements => "get_interactive_elements",
            GetCompactPage => "get_compact_page",
            Screenshot => "screenshot",
            Pdf => "pdf",
            GetText => "get_text",
            Extract => "extract",
            GetStatus => "get_status",
            Wait => "wait",
            GetDialogs => "get_dialogs",
            GetPopups => "get_popups",
            GetTabEvents => "get_tab_events",
            GetPermissions => "get_permissions",
            GetTakeover => "get_takeover",
            A11yAudit => "a11y_audit",
            GetConsoleLogs => "get_console_logs",
            GetWatches => "get_watches",
            GetFormSchema => "get_form_schema",
            VisualDiff => "visual_diff",
            Navigate => "navigate",
            Click => "click",
            Type => "type",
            Fill => "fill",
            Press => "press",
            Hover => "hover",
            Scroll => "scroll",
            SelectOption => "select_option",
            Check => "check",
            DragAndDrop => "drag_and_drop",
            UploadFile => "upload_file",
            SetDialogPolicy => "set_dialog_policy",
            SetPopupPolicy => "set_popup_policy",
            Emulate => "emulate",
            Replay => "replay",
            RequestHuman => "request_human",
            ClipboardWrite => "clipboard_write",
            FillForm => "fill_form",
            ManageBaselines => "manage_baselines",
            Download => "download",
            GetNetworkLogs => "get_network_logs",
            InterceptNetwork => "intercept_network",
            ManageCookies => "manage_cookies",
            ExportRecording => "export_recording",
            ManageWatches => "manage_watches",
            Evaluate => "evaluate",
            ManageBrowserPermissions => "manage_browser_permissions",
            HumanInput => "human_input",
            CompleteHuman => "complete_human",
            ClipboardRead => "clipboard_read",
            ManageSession => "manage_session",
            ConfigureRuntime => "configure_runtime",
            ManagePermissions => "manage_permissions",
        }
    }
}

/// One agent's grant on one session.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AgentGrant {
    pub agent: String,
    /// Highest level held. Cumulative.
    pub level: Permission,
}

impl AgentGrant {
    pub fn new(agent: impl Into<String>, level: Permission) -> Self {
        Self {
            agent: agent.into(),
            level,
        }
    }

    /// Whether this grant covers `op`.
    pub fn allows(&self, op: Operation) -> bool {
        self.level >= op.required()
    }
}

/// A request from an agent to perform an operation on a session.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AccessRequest<'a> {
    pub agent: &'a str,
    pub session_owner: &'a str,
    pub op: Operation,
}

/// Session-level access table: owner plus explicit grants.
#[derive(Debug, Clone, Default)]
pub struct Guard {
    grants: BTreeMap<String, BTreeSet<String>>, // session -> agents with access
}

impl Guard {
    pub fn new() -> Self {
        Self::default()
    }

    /// Record an explicit grant of session access to an agent.
    pub fn grant_access(&mut self, session: &str, agent: &str) {
        self.grants
            .entry(session.to_string())
            .or_default()
            .insert(agent.to_string());
    }

    /// Revoke an explicit grant.
    pub fn revoke_access(&mut self, session: &str, agent: &str) -> bool {
        self.grants
            .get_mut(session)
            .map(|set| set.remove(agent))
            .unwrap_or(false)
    }

    /// Whether `agent` may reach `session` at all.
    pub fn has_access(&self, session: &str, agent: &str, owner: &str) -> bool {
        agent == owner
            || self
                .grants
                .get(session)
                .map(|s| s.contains(agent))
                .unwrap_or(false)
    }

    /// Authorize a request. `grant` is the caller's permission level.
    pub fn authorize(
        &self,
        req: &AccessRequest,
        grant: &AgentGrant,
        session: &str,
    ) -> Result<(), jx_core::JxError> {
        if !self.has_access(session, req.agent, req.session_owner) {
            return Err(jx_core::JxError::permission_denied(format!(
                "agent {} has no access to session {session} (owner: {})",
                req.agent, req.session_owner
            )));
        }
        if !grant.allows(req.op) {
            return Err(jx_core::JxError::permission_denied(format!(
                "agent {} holds {:?} but {} requires {:?}",
                req.agent,
                grant.level,
                req.op.name(),
                req.op.required()
            )));
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn owner_with_interact_can_click_but_not_download() {
        let guard = Guard::new();
        let grant = AgentGrant::new("agent-a", Permission::Interact);
        let click = AccessRequest {
            agent: "agent-a",
            session_owner: "agent-a",
            op: Operation::Click,
        };
        assert!(guard.authorize(&click, &grant, "ses_1").is_ok());
        let dl = AccessRequest {
            agent: "agent-a",
            session_owner: "agent-a",
            op: Operation::Download,
        };
        assert!(guard.authorize(&dl, &grant, "ses_1").is_err());
    }

    #[test]
    fn interact_implies_read() {
        let g = AgentGrant::new("a", Permission::Interact);
        assert!(g.allows(Operation::GetDom));
        assert!(g.allows(Operation::Navigate));
        assert!(!g.allows(Operation::GetNetworkLogs));
        assert!(!g.allows(Operation::ManageSession));
    }

    #[test]
    fn admin_implies_all() {
        let g = AgentGrant::new("a", Permission::Admin);
        for op in [
            Operation::GetDom,
            Operation::Click,
            Operation::Download,
            Operation::GetNetworkLogs,
            Operation::ManageSession,
        ] {
            assert!(g.allows(op), "{op:?}");
        }
    }

    #[test]
    fn non_owner_without_grant_denied() {
        let guard = Guard::new();
        let grant = AgentGrant::new("agent-b", Permission::Admin);
        let req = AccessRequest {
            agent: "agent-b",
            session_owner: "agent-a",
            op: Operation::GetDom,
        };
        let err = guard.authorize(&req, &grant, "ses_1").unwrap_err();
        assert_eq!(err.kind, jx_core::ErrorKind::PermissionDenied);
    }

    #[test]
    fn explicit_grant_enables_cross_agent_access_and_can_be_revoked() {
        let mut guard = Guard::new();
        guard.grant_access("ses_1", "agent-b");
        let grant = AgentGrant::new("agent-b", Permission::Read);
        let req = AccessRequest {
            agent: "agent-b",
            session_owner: "agent-a",
            op: Operation::Screenshot,
        };
        assert!(guard.authorize(&req, &grant, "ses_1").is_ok());
        assert!(guard.revoke_access("ses_1", "agent-b"));
        assert!(guard.authorize(&req, &grant, "ses_1").is_err());
    }

    #[test]
    fn evaluate_is_admin_and_pdf_is_read() {
        assert_eq!(Operation::Evaluate.required(), Permission::Admin);
        assert_eq!(Operation::Pdf.required(), Permission::Read);
        assert_eq!(Operation::Evaluate.name(), "evaluate");
        assert_eq!(Operation::Pdf.name(), "pdf");
    }
}
