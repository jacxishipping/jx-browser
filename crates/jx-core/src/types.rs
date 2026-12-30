//! Serializable domain types: modes, elements, locators, screenshots, network.
//!
//! These types are the contract between the Rust engine, the MCP server and the
//! SDKs. Field names are snake_case on the wire.

use serde::{Deserialize, Serialize};

/// Execution profile for a browser session.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum BrowserMode {
    /// Headless; optimized for agent browsing.
    #[default]
    Lightweight,
    /// Headless but with full feature set (WebGL, media, extensions...).
    Full,
    /// Headed Chromium for human observation.
    Headed,
}

impl BrowserMode {
    pub fn as_str(self) -> &'static str {
        match self {
            BrowserMode::Lightweight => "lightweight",
            BrowserMode::Full => "full",
            BrowserMode::Headed => "headed",
        }
    }

    pub fn parse(s: &str) -> Option<Self> {
        match s {
            "lightweight" => Some(Self::Lightweight),
            "full" => Some(Self::Full),
            "headed" => Some(Self::Headed),
            _ => None,
        }
    }

    pub fn headless(self) -> bool {
        !matches!(self, BrowserMode::Headed)
    }
}

/// Options accepted by `browser launch`.
#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct LaunchOptions {
    #[serde(default)]
    pub mode: BrowserMode,
    /// Explicit Chromium/Chrome executable. Falls back to discovery.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub executable: Option<String>,
    /// Extra Chromium command-line switches.
    #[serde(default)]
    pub args: Vec<String>,
    /// Run Chromium without its sandbox. Only for hosts where the kernel
    /// sandbox is unavailable (e.g. restricted containers); see security docs.
    #[serde(default)]
    pub no_sandbox: bool,
    /// Fixed remote debugging port; 0/None picks a free port.
    #[serde(default)]
    pub remote_debugging_port: Option<u16>,
}

/// Axis-aligned rectangle in CSS pixels relative to the viewport.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct BoundingBox {
    pub x: f64,
    pub y: f64,
    pub width: f64,
    pub height: f64,
}

/// Classified type of an interactive element.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ElementType {
    Button,
    Link,
    Input,
    Textarea,
    Select,
    Checkbox,
    Radio,
    Dialog,
    Navigation,
    Form,
    Custom,
    Other,
}

impl ElementType {
    pub fn parse(s: &str) -> Self {
        match s {
            "button" => Self::Button,
            "link" => Self::Link,
            "input" => Self::Input,
            "textarea" => Self::Textarea,
            "select" => Self::Select,
            "checkbox" => Self::Checkbox,
            "radio" => Self::Radio,
            "dialog" => Self::Dialog,
            "navigation" => Self::Navigation,
            "form" => Self::Form,
            "custom" => Self::Custom,
            _ => Self::Other,
        }
    }
}

/// Structured description of one interactive element.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ElementInfo {
    /// Stable reference for this page snapshot (`ref` attribute value).
    #[serde(rename = "ref")]
    pub reference: String,
    pub element_type: ElementType,
    pub tag: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub text: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub role: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub accessible_name: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub label: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub placeholder: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub name_attr: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub input_type: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub href: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub selector: Option<String>,
    pub visible: bool,
    pub enabled: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub bounding_box: Option<BoundingBox>,
}

/// Filters for `get_interactive_elements`.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct InteractiveQuery {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub element_type: Option<ElementType>,
    /// Case-insensitive substring match against text/accessible name.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub text: Option<String>,
    #[serde(default)]
    pub visible_only: bool,
    /// Max elements to return; server clamps to a sane maximum.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub limit: Option<usize>,
}

/// A way to find an element. Set at least one strategy field; when
/// several are set they are tried in a fixed fallback order, except
/// `role` combined with `accessible_name` (or `text`), which matches
/// role AND name together (getByRole semantics). Matching is strict:
/// more than one visible match is an `ambiguous_locator` error unless
/// `nth` picks one. `exact` switches text-like strategies (text,
/// accessible_name, label, placeholder) from case-insensitive
/// substring to whole-string case-sensitive matching.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct Locator {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub css: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub xpath: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub text: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub role: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub accessible_name: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub label: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub placeholder: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub test_id: Option<String>,
    /// Element reference from a previous snapshot.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reference: Option<String>,
    /// Viewport coordinates (only for coordinate clicks).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub coordinates: Option<(f64, f64)>,
    /// Whole-string case-sensitive match for text-like strategies
    /// (default: case-insensitive substring). Ignored by css/xpath/
    /// test_id/ref, which are always exact.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub exact: Option<bool>,
    /// Pick the nth match (0-based) instead of erroring on ambiguity.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub nth: Option<usize>,
}

impl Locator {
    pub fn css(selector: impl Into<String>) -> Self {
        Self {
            css: Some(selector.into()),
            ..Default::default()
        }
    }

    pub fn text(text: impl Into<String>) -> Self {
        Self {
            text: Some(text.into()),
            ..Default::default()
        }
    }

    /// Number of locator fields that are set.
    pub fn field_count(&self) -> usize {
        [
            self.css.is_some(),
            self.xpath.is_some(),
            self.text.is_some(),
            self.role.is_some(),
            self.accessible_name.is_some(),
            self.label.is_some(),
            self.placeholder.is_some(),
            self.test_id.is_some(),
            self.reference.is_some(),
            self.coordinates.is_some(),
        ]
        .iter()
        .filter(|x| **x)
        .count()
    }

    /// Human-readable description of the locator for error messages.
    pub fn describe(&self) -> String {
        let mut parts = Vec::new();
        if let Some(v) = &self.css {
            parts.push(format!("css={v}"));
        }
        if let Some(v) = &self.xpath {
            parts.push(format!("xpath={v}"));
        }
        if let Some(v) = &self.text {
            parts.push(format!("text={v}"));
        }
        if let Some(v) = &self.role {
            parts.push(format!("role={v}"));
        }
        if let Some(v) = &self.accessible_name {
            parts.push(format!("accessible_name={v}"));
        }
        if let Some(v) = &self.label {
            parts.push(format!("label={v}"));
        }
        if let Some(v) = &self.placeholder {
            parts.push(format!("placeholder={v}"));
        }
        if let Some(v) = &self.test_id {
            parts.push(format!("test_id={v}"));
        }
        if let Some(v) = &self.reference {
            parts.push(format!("ref={v}"));
        }
        if let Some((x, y)) = &self.coordinates {
            parts.push(format!("coordinates=({x},{y})"));
        }
        if self.exact == Some(true) {
            parts.push("exact=true".to_string());
        }
        if let Some(n) = self.nth {
            parts.push(format!("nth={n}"));
        }
        if parts.is_empty() {
            "empty locator".to_string()
        } else {
            parts.join(", ")
        }
    }
}

/// Image encoding for screenshots.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum ScreenshotFormat {
    #[default]
    Png,
    Jpeg,
}

impl ScreenshotFormat {
    pub fn mime(self) -> &'static str {
        match self {
            ScreenshotFormat::Png => "image/png",
            ScreenshotFormat::Jpeg => "image/jpeg",
        }
    }

    pub fn extension(self) -> &'static str {
        match self {
            ScreenshotFormat::Png => "png",
            ScreenshotFormat::Jpeg => "jpg",
        }
    }
}

/// Options for screenshots.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ScreenshotOptions {
    #[serde(default)]
    pub format: ScreenshotFormat,
    /// JPEG quality 0-100. Ignored for PNG.
    #[serde(default = "default_quality")]
    pub quality: u8,
    #[serde(default)]
    pub full_page: bool,
    /// Optional CSS selector; captures the element's box instead of the page.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub element: Option<String>,
    /// Clip region in CSS pixels.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub clip: Option<BoundingBox>,
    /// Element locator; captures that element's bounding box
    /// (auto-waited until visible and stable). Takes precedence
    /// over `element`/`clip`; mutually exclusive with `full_page`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub locator: Option<Locator>,
}

fn default_quality() -> u8 {
    80
}

/// Options for PDF generation (`Page.printToPDF`). Dimensions are
/// inches. Defaults match Chromium: US Letter portrait, 0.4in
/// margins, scale 1, no background graphics.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PdfOptions {
    #[serde(default)]
    pub landscape: bool,
    #[serde(default)]
    pub print_background: bool,
    #[serde(default = "default_pdf_scale")]
    pub scale: f64,
    #[serde(default = "default_paper_width")]
    pub paper_width: f64,
    #[serde(default = "default_paper_height")]
    pub paper_height: f64,
    #[serde(default = "default_margin")]
    pub margin_top: f64,
    #[serde(default = "default_margin")]
    pub margin_bottom: f64,
    #[serde(default = "default_margin")]
    pub margin_left: f64,
    #[serde(default = "default_margin")]
    pub margin_right: f64,
}

fn default_pdf_scale() -> f64 {
    1.0
}
fn default_paper_width() -> f64 {
    8.5
}
fn default_paper_height() -> f64 {
    11.0
}
fn default_margin() -> f64 {
    0.4
}

impl Default for PdfOptions {
    fn default() -> Self {
        Self {
            landscape: false,
            print_background: false,
            scale: default_pdf_scale(),
            paper_width: default_paper_width(),
            paper_height: default_paper_height(),
            margin_top: default_margin(),
            margin_bottom: default_margin(),
            margin_left: default_margin(),
            margin_right: default_margin(),
        }
    }
}

impl PdfOptions {
    /// Fail-closed bounds: every dimension finite and in range, and
    /// margins must leave a printable area.
    pub fn validate(&self) -> crate::JxResult<()> {
        let bad = |msg: &str| crate::JxError::invalid_argument(msg.to_string());
        if !self.scale.is_finite() || !(0.1..=2.0).contains(&self.scale) {
            return Err(bad("pdf scale must be between 0.1 and 2"));
        }
        for (name, v) in [
            ("paper_width", self.paper_width),
            ("paper_height", self.paper_height),
        ] {
            if !v.is_finite() || !(1.0..=100.0).contains(&v) {
                return Err(bad(&format!("pdf {name} must be between 1 and 100 inches")));
            }
        }
        for (name, v) in [
            ("margin_top", self.margin_top),
            ("margin_bottom", self.margin_bottom),
            ("margin_left", self.margin_left),
            ("margin_right", self.margin_right),
        ] {
            if !v.is_finite() || !(0.0..=10.0).contains(&v) {
                return Err(bad(&format!("pdf {name} must be between 0 and 10 inches")));
            }
        }
        if self.margin_left + self.margin_right >= self.paper_width
            || self.margin_top + self.margin_bottom >= self.paper_height
        {
            return Err(bad("pdf margins must leave a printable area"));
        }
        Ok(())
    }
}

impl Default for ScreenshotOptions {
    fn default() -> Self {
        Self {
            format: ScreenshotFormat::Png,
            quality: 80,
            full_page: false,
            element: None,
            clip: None,
            locator: None,
        }
    }
}

/// Permission levels an agent can hold on a session.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "UPPERCASE")]
pub enum Permission {
    Read,
    Interact,
    Download,
    Network,
    Admin,
}

impl Permission {
    pub fn parse(s: &str) -> Option<Self> {
        match s.to_ascii_uppercase().as_str() {
            "READ" => Some(Self::Read),
            "INTERACT" => Some(Self::Interact),
            "DOWNLOAD" => Some(Self::Download),
            "NETWORK" => Some(Self::Network),
            "ADMIN" => Some(Self::Admin),
            _ => None,
        }
    }
}

/// Policy for downloads.
#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct DownloadPolicy {
    /// Downloads are denied unless explicitly allowed.
    #[serde(default)]
    pub allowed: bool,
    /// Directory files are written to. Must exist or be creatable.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub directory: Option<String>,
    /// Reject files larger than this many bytes.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_bytes: Option<u64>,
    /// Reject files whose extension is not in this list (when non-empty).
    #[serde(default)]
    pub allowed_extensions: Vec<String>,
}

/// Information about an open tab.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TabInfo {
    pub id: String,
    pub url: String,
    pub title: String,
    pub is_active: bool,
}

/// Per-session usage quota. `None` = unlimited for that dimension.
/// Quotas are checked before an action runs: `max_actions` blocks
/// further countable operations once reached, and
/// `max_snapshot_bytes` blocks further snapshot-class reads
/// (DOM/accessibility/elements/compact/text) once the returned
/// snapshot+compact bytes reach it. A single response may cross the
/// byte quota; the next snapshot read is then refused. Status,
/// usage and close are never quota-blocked.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct UsageQuota {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_actions: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_snapshot_bytes: Option<u64>,
}

impl UsageQuota {
    /// The stricter of two quotas, per dimension.
    pub fn intersect(self, other: UsageQuota) -> UsageQuota {
        fn min(a: Option<u64>, b: Option<u64>) -> Option<u64> {
            match (a, b) {
                (Some(x), Some(y)) => Some(x.min(y)),
                (x, None) => x,
                (None, y) => y,
            }
        }
        UsageQuota {
            max_actions: min(self.max_actions, other.max_actions),
            max_snapshot_bytes: min(self.max_snapshot_bytes, other.max_snapshot_bytes),
        }
    }
    pub fn is_unlimited(&self) -> bool {
        self.max_actions.is_none() && self.max_snapshot_bytes.is_none()
    }
}

/// Cumulative per-session usage counters. Counts and byte sizes
/// only — never content (no URLs, text, headers or bodies).
/// Byte fields measure what was returned to the caller:
/// `snapshot_bytes` = DOM/accessibility/aria/elements/text payloads,
/// `compact_bytes` = compact-page payloads (JSON or markdown as
/// rendered), `screenshot_bytes`/`pdf_bytes` = decoded binary size.
/// Network bytes are what the recorder observed: `network_bytes_in`
/// is CDP `encodedDataLength` summed over finished loads (wire
/// bytes incl. headers); `network_bytes_out` is request-body
/// (`postData`) bytes only, the part CDP reports — request headers
/// are not counted.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct SessionUsage {
    pub actions_total: u64,
    #[serde(default, skip_serializing_if = "std::collections::BTreeMap::is_empty")]
    pub actions_by_type: std::collections::BTreeMap<String, u64>,
    pub errors_total: u64,
    pub snapshot_bytes: u64,
    pub compact_bytes: u64,
    pub screenshot_bytes: u64,
    pub pdf_bytes: u64,
    pub network_requests: u64,
    pub network_responses: u64,
    pub network_failed: u64,
    pub network_bytes_in: u64,
    pub network_bytes_out: u64,
    /// Milliseconds since the session was created (at read time).
    pub duration_ms: u64,
    pub tabs_current: u64,
    pub tabs_peak: u64,
    #[serde(default)]
    pub quota: UsageQuota,
}

/// Human-in-the-loop takeover state for a session. `status` is
/// `idle` (never requested), `awaiting_human`, `done`, `cancelled`
/// or `timeout`. Carries who/when/reason only — never input content.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TakeoverInfo {
    pub status: String,
    #[serde(default)]
    pub seq: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub message: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub requested_by: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub requested_at_ms: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub expires_at_ms: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub completed_by: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub completed_at_ms: Option<u64>,
    #[serde(default)]
    pub input_events: u64,
}

impl Default for TakeoverInfo {
    fn default() -> Self {
        Self {
            status: "idle".into(),
            seq: 0,
            reason: None,
            message: None,
            requested_by: None,
            requested_at_ms: None,
            expires_at_ms: None,
            completed_by: None,
            completed_at_ms: None,
            input_events: 0,
        }
    }
}

/// Information about an open session.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SessionInfo {
    pub id: String,
    pub owner: String,
    pub mode: BrowserMode,
    /// `process` (dedicated Chromium) or `context` (shared process).
    #[serde(default = "default_isolation")]
    pub isolation: String,
    /// `tcp` (loopback DevTools port) or `pipe`
    /// (`--remote-debugging-pipe`, no listening socket).
    #[serde(default = "default_transport")]
    pub transport: String,
    pub created_at_ms: u64,
    pub tabs: Vec<TabInfo>,
    pub suspended: bool,
    /// Cumulative usage counters (counts/bytes only, no content).
    #[serde(default)]
    pub usage: SessionUsage,
    /// Human-in-the-loop takeover state (idle unless requested).
    #[serde(default)]
    pub takeover: TakeoverInfo,
}

fn default_isolation() -> String {
    "process".into()
}

fn default_transport() -> String {
    "tcp".into()
}

/// One network event captured by the network engine.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct NetworkEvent {
    /// `request` or `response`.
    pub event: String,
    pub request_id: String,
    pub url: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub method: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub status: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub content_type: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub duration_ms: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub resource_type: Option<String>,
    #[serde(default)]
    pub failed: bool,
    /// Redacted headers, safe to log.
    #[serde(default, skip_serializing_if = "std::collections::BTreeMap::is_empty")]
    pub headers: std::collections::BTreeMap<String, String>,
    /// Captured response body. Only present when body capture was
    /// explicitly enabled for the session (off by default) and the
    /// content type is on the capture allowlist. Bodies can contain
    /// secrets the page received; treat like cookie values.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub body: Option<String>,
    /// `utf-8` or `base64` for `body`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub body_encoding: Option<String>,
    /// True when `body` was truncated to the per-body cap, or evicted
    /// by the recorder's total body budget (then `body` is absent).
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub body_truncated: bool,
    /// Original body size in bytes when known (encoded length from
    /// `Network.loadingFinished`, or the decoded length).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub body_bytes: Option<u64>,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn locator_counts_fields() {
        let l = Locator::css("#a");
        assert_eq!(l.field_count(), 1);
        assert_eq!(l.describe(), "css=#a");
        assert_eq!(Locator::default().field_count(), 0);
        assert_eq!(Locator::default().describe(), "empty locator");
    }

    #[test]
    fn mode_roundtrip() {
        for m in [
            BrowserMode::Lightweight,
            BrowserMode::Full,
            BrowserMode::Headed,
        ] {
            assert_eq!(BrowserMode::parse(m.as_str()), Some(m));
        }
        assert!(!BrowserMode::Headed.headless());
    }

    #[test]
    fn snapshot_serde_wire_format() {
        let el = ElementInfo {
            reference: "e1".into(),
            element_type: ElementType::Button,
            tag: "button".into(),
            text: Some("Sign in".into()),
            role: Some("button".into()),
            accessible_name: Some("Sign in".into()),
            label: None,
            placeholder: None,
            name_attr: None,
            input_type: None,
            href: None,
            selector: Some("button.login".into()),
            visible: true,
            enabled: true,
            bounding_box: Some(BoundingBox {
                x: 100.0,
                y: 200.0,
                width: 120.0,
                height: 40.0,
            }),
        };
        let v = serde_json::to_value(&el).unwrap();
        assert_eq!(v["ref"], "e1");
        assert_eq!(v["element_type"], "button");
        assert_eq!(v["bounding_box"]["width"], 120.0);
        assert!(v.get("label").is_none(), "None fields are omitted");
        let back: ElementInfo = serde_json::from_value(v).unwrap();
        assert_eq!(back, el);
    }

    #[test]
    fn pdf_options_bounds() {
        assert!(PdfOptions::default().validate().is_ok());
        assert!(PdfOptions {
            scale: f64::NAN,
            ..Default::default()
        }
        .validate()
        .is_err());
        assert!(PdfOptions {
            paper_width: 0.5,
            ..Default::default()
        }
        .validate()
        .is_err());
        assert!(PdfOptions {
            margin_top: 6.0,
            margin_bottom: 6.0,
            ..Default::default()
        }
        .validate()
        .is_err());
    }
}
