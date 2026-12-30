/**
 * Wire types for the JX Browser SDK.
 *
 * Bundled into the SDK so the published package has zero runtime
 * dependencies. Canonical copy: packages/shared-types/src/index.ts —
 * keep the two in sync (CI diffs them).
 */

/** Execution profile for a browser session. */
export type BrowserMode = "lightweight" | "full" | "headed";

/** Permission levels an agent can hold on a session. Cumulative. */
export type Permission = "READ" | "INTERACT" | "DOWNLOAD" | "NETWORK" | "ADMIN";

/** Classified type of an interactive element. */
export type ElementType =
  | "button"
  | "link"
  | "input"
  | "textarea"
  | "select"
  | "checkbox"
  | "radio"
  | "dialog"
  | "navigation"
  | "form"
  | "custom"
  | "other";

/** Axis-aligned rectangle in CSS pixels relative to the viewport. */
export interface BoundingBox {
  x: number;
  y: number;
  width: number;
  height: number;
}

/** Structured description of one interactive element. */
export interface ElementInfo {
  /** Stable reference for this page snapshot (e.g. "e3"). */
  ref: string;
  element_type: ElementType;
  tag: string;
  text?: string;
  role?: string;
  accessible_name?: string;
  label?: string;
  placeholder?: string;
  name_attr?: string;
  input_type?: string;
  href?: string;
  selector?: string;
  visible: boolean;
  enabled: boolean;
  bounding_box?: BoundingBox;
}

/**
 * A way to find an element. Set at least one strategy field. When several
 * are set the engine tries them in a fixed fallback order, except
 * role+accessible_name (or role+text), which match together. Matching is
 * strict: more than one visible match is an ambiguous_locator error
 * unless `nth` picks one.
 */
export interface Locator {
  css?: string;
  xpath?: string;
  text?: string;
  role?: string;
  accessible_name?: string;
  label?: string;
  placeholder?: string;
  test_id?: string;
  /** Element ref from a previous snapshot. */
  ref?: string;
  /** Viewport coordinates [x, y]. */
  coordinates?: [number, number];
  /** Whole-string case-sensitive match for text/accessible_name/label/
   * placeholder (default: case-insensitive substring). */
  exact?: boolean;
  /** Pick the nth match (0-based) instead of erroring on ambiguity. */
  nth?: number;
}

/** Compact ARIA snapshot (indented role/name/state text). */
export interface AriaSnapshot {
  snapshot: string;
  nodes: number;
  truncated: number;
}

/** Filters for getInteractiveElements. */
export interface InteractiveQuery {
  element_type?: ElementType;
  text?: string;
  visible_only?: boolean;
  limit?: number;
  /** List elements inside this frame instead of the main frame. */
  frame_id?: string;
}

/** A resolved element plus the strategy that matched it. */
export interface LocatorOutcome {
  element: ElementInfo;
  strategy: string;
}

/** Structured-extraction field type. */
export type ExtractFieldType =
  | "text"
  | "number"
  | "bool"
  | "url"
  | "attr"
  | "html"
  | "table"
  | "object"
  | "list";

/**
 * One declarative extraction field. Locators use the usual
 * strategies, scoped to the enclosing object/list item, piercing
 * open shadow roots; hidden elements match; no locator reads the
 * scope element itself. Single fields are strict (>1 match is an
 * ambiguous field error unless `nth` is set in the locator).
 */
export interface ExtractField {
  name: string;
  /** CSS shorthand for `locator: { css }` (give one, not both). */
  css?: string;
  locator?: Locator;
  /** Default "text". */
  type?: ExtractFieldType;
  /** Scalar item type for type "list" without `fields`. */
  item_type?: Exclude<ExtractFieldType, "object" | "list">;
  /** Attribute name for type/item_type "attr". */
  attr?: string;
  required?: boolean;
  /** Collect every match as a list of scalars (scalar/table types). */
  multiple?: boolean;
  /** List/table cap, 1..=1000 (default 100; table rows default 1000). */
  max_items?: number;
  /** Subfields for type "object", or object items for type "list". */
  fields?: ExtractField[];
}

/** One per-field extraction problem; never fails the whole call. */
export interface ExtractError {
  /** JSON path, e.g. "products[2].price". */
  path: string;
  code:
    | "missing_required"
    | "type_error"
    | "ambiguous"
    | "invalid_locator"
    | "truncated"
    | "sensitive_value";
  message: string;
}

/** Structured extraction result: data plus per-field errors. */
export interface ExtractResult {
  data: Record<string, unknown>;
  errors: ExtractError[];
}

/** One option of a select/radio/checkbox-group form field. */
export interface FormFieldOption {
  value: string;
  label: string | null;
  selected?: boolean;
  checked?: boolean;
  disabled: boolean;
}

/** One fillable form field from form-schema discovery. Current
 * values are never included. */
export interface FormFieldSchema {
  label: string | null;
  name: string | null;
  id: string | null;
  /** Input type, or "select" | "textarea" | "contenteditable". */
  type: string;
  required: boolean;
  disabled: boolean;
  readonly: boolean;
  multiple: boolean;
  form_index: number | null;
  visible: boolean | null;
  constraints: Record<string, string | number>;
  options?: FormFieldOption[];
  options_truncated?: number;
  /** Single checkbox only. */
  checked?: boolean;
}

/** Form-schema discovery result. */
export interface FormSchema {
  forms: {
    index: number;
    id: string | null;
    name: string | null;
    method: string;
    /** Origin + path only (query redacted). */
    action: string | null;
    field_count: number;
  }[];
  fields: FormFieldSchema[];
  total_fields: number;
  truncated: boolean;
  note: string;
}

/** One per-field form-fill problem; values are never echoed. */
export interface FormFillError {
  key: string;
  code:
    | "not_found"
    | "ambiguous"
    | "disabled"
    | "readonly"
    | "required"
    | "type_error"
    | "constraint"
    | "invalid_option"
    | "invalid_file"
    | "permission_denied"
    | "no_form";
  message: string;
}

/** A field targeted by a fill (planned or filled). */
export interface FormFillFieldRef {
  key: string;
  label: string | null;
  name: string | null;
  type: string;
  form_index: number | null;
}

/** Multi-field form-fill result. Any validation error means
 * nothing was filled. */
export interface FormFillResult {
  ok: boolean;
  dry_run: boolean;
  planned: FormFillFieldRef[];
  filled: FormFillFieldRef[];
  errors: FormFillError[];
  submitted: boolean;
  form: { index: number | null; id: string | null; name: string | null } | null;
}

/** Options for fillForm. */
export interface FillFormOptions {
  dry_run?: boolean;
  /** Explicit opt-in: requestSubmit() after filling. */
  submit?: boolean;
  form_index?: number;
  frame_id?: string;
}

/** One accessibility-audit finding. */
export interface A11yFinding {
  check: string;
  severity: "serious" | "moderate" | "minor" | "info";
  /** "accessibility_tree" (unnamed interactive) or "dom" (composed tree). */
  source: string;
  selector: string | null;
  message: string;
  role?: string;
  snippet?: string;
  /** Contrast findings only. */
  ratio?: number;
  threshold?: number;
}

/**
 * Accessibility audit result: a labelled subset of checks, NOT a
 * WCAG conformance verdict. Totals count everything found;
 * `findings` is capped (see `truncated`).
 */
export interface A11yAuditResult {
  findings: A11yFinding[];
  total: number;
  returned: number;
  truncated: number;
  by_severity: Record<string, number>;
  by_check: Record<string, number>;
  checks_run: string[];
  scanned: {
    elements: number;
    images: number;
    controls: number;
    headings: number;
    contrast_checked: number;
    contrast_skipped_unknown: number;
  };
  scan_truncated: boolean;
  /** Null when auditing a frame (AX tree covers the whole page). */
  accessibility_tree: {
    nodes: number;
    interactive: number;
    unnamed_interactive: number;
  } | null;
  note: string;
}

/** One console-ring entry. Text is bounded, URLs scrubbed. */
export interface ConsoleLogEntry {
  seq: number;
  level: "log" | "info" | "warning" | "error" | "debug";
  /** Original console method (log, warn->warning type stays "warning", table, ...). */
  type: string;
  text: string;
  source: string | null;
  line: number | null;
  column: number | null;
  timestamp: number | null;
}

/** Console ring query result. */
export interface ConsoleLogsResult {
  logs: ConsoleLogEntry[];
  /** Entries dropped because the 500-entry ring was full. */
  dropped: number;
  total: number;
  next_seq: number;
}

/** Clipboard read result (ADMIN). Content is never logged server-side. */
export interface ClipboardReadResult {
  text: string;
  chars: number;
  truncated: boolean;
}

/** Clipboard write result (INTERACT). */
export interface ClipboardWriteResult {
  written: boolean;
  chars: number;
}

export type ScreenshotFormat = "png" | "jpeg";

export interface BoundingBox {
  x: number;
  y: number;
  width: number;
  height: number;
}

export interface ScreenshotOptions {
  format?: ScreenshotFormat;
  /** JPEG quality, 0-100. Ignored for PNG. */
  quality?: number;
  full_page?: boolean;
  /** CSS selector; captures the element box instead of the page. */
  element?: string;
  /** Element locator; captures its bounding box (auto-waited). */
  locator?: Locator;
  /** Clip region in CSS pixels (bounded). */
  clip?: BoundingBox;
}

/** PDF generation options; dimensions in inches. */
export interface PdfOptions {
  landscape?: boolean;
  print_background?: boolean;
  /** 0.1-2, default 1. */
  scale?: number;
  /** Default 8.5 (US Letter). */
  paper_width?: number;
  /** Default 11 (US Letter). */
  paper_height?: number;
  margin_top?: number;
  margin_bottom?: number;
  margin_left?: number;
  margin_right?: number;
}

/** An MCP content block. */
export type ContentBlock =
  | { type: "text"; text: string }
  | { type: "image"; data: string; mimeType: string };

export interface TabInfo {
  id: string;
  url: string;
  title: string;
  is_active: boolean;
}

/** How page-opened popup tabs are handled. Default: "allow". */
export type PopupPolicy = "allow" | "auto_close";

/** One popup tab the page opened (target=_blank / window.open).
 * Popups are Fetch-SSRF-intercepted before their first navigation. */
export interface PopupInfo {
  seq: number;
  target_id: string;
  opener_target_id: string | null;
  opener_tab_id: string | null;
  /** Redacted URL the popup was opened with. */
  url: string;
  state: "pending" | "adopted" | "auto_closed" | "closed_limit" | "closed";
  /** Session tab id once adopted (focus it with focusTab). */
  tab_id: string | null;
}

export interface PopupsResult {
  policy: PopupPolicy;
  popups: PopupInfo[];
}

export interface WaitForPopupOptions {
  /** Only popups with seq greater than this. */
  since_seq?: number;
  /** Substring, or `*`-glob; matched against the redacted URL. */
  url_pattern?: string;
  timeout_ms?: number;
}

/** One tab lifecycle event. */
export interface TabEvent {
  type:
    | "tab_opened"
    | "tab_closed"
    | "tab_navigated"
    | "tab_crashed"
    | "popup_opened"
    | "popup_auto_closed"
    | "popup_closed_limit";
  tab_id?: string | null;
  target_id?: string;
  opener_target_id?: string | null;
  opener_tab_id?: string | null;
  source?: string;
  /** Redacted URL where relevant. */
  url?: string;
  at_ms: number;
}

export interface TabEventsResult {
  events: TabEvent[];
  dropped: number;
}

/** Browser permission setting (Browser.setPermission). */
export type PermissionSetting = "granted" | "denied" | "prompt";

/** One DevTools-set browser permission for an origin. */
export interface BrowserPermission {
  origin: string;
  /** CDP PermissionType name (e.g. "geolocation", "videoCapture"). */
  permission: string;
  setting: PermissionSetting;
}

export interface PermissionsResult {
  permissions: BrowserPermission[];
}

export interface ResetPermissionsResult {
  reset: true;
  /** True when active geolocation emulation re-applied its grant. */
  emulation_geolocation_regranted: boolean;
}

/** Per-session usage quota; absent field = unlimited. */
export interface UsageQuota {
  max_actions?: number;
  max_snapshot_bytes?: number;
}

/**
 * Cumulative per-session usage counters. Counts and byte sizes
 * only, never content. snapshot_bytes covers DOM/accessibility/
 * aria/elements/text payloads returned; compact_bytes the compact
 * page; screenshot/pdf decoded binary size. network_bytes_in is
 * wire bytes (encodedDataLength); network_bytes_out is
 * request-body bytes only.
 */
export interface SessionUsage {
  actions_total: number;
  actions_by_type?: Record<string, number>;
  errors_total: number;
  snapshot_bytes: number;
  compact_bytes: number;
  screenshot_bytes: number;
  pdf_bytes: number;
  network_requests: number;
  network_responses: number;
  network_failed: number;
  network_bytes_in: number;
  network_bytes_out: number;
  duration_ms: number;
  tabs_current: number;
  tabs_peak: number;
  quota: UsageQuota;
}

export interface SessionInfo {
  id: string;
  owner: string;
  mode: BrowserMode;
  /** "process" (dedicated Chromium) or "context" (shared process). */
  isolation?: string;
  /** "tcp" (loopback DevTools port) or "pipe" (no DevTools listener). */
  transport?: string;
  created_at_ms: number;
  tabs: TabInfo[];
  suspended: boolean;
  /** Cumulative usage counters (counts/bytes only). */
  usage: SessionUsage;
  takeover?: TakeoverInfo;
}

/** Why a human is being asked to take over. */
export type TakeoverReason = "captcha" | "login" | "2fa" | "other";

/** Human-in-the-loop takeover state. Carries who/when/reason only —
 * never input content. */
export interface TakeoverInfo {
  status: "idle" | "awaiting_human" | "done" | "cancelled" | "timeout";
  seq: number;
  reason?: TakeoverReason;
  message?: string;
  requested_by?: string;
  requested_at_ms?: number;
  expires_at_ms?: number;
  completed_by?: string;
  completed_at_ms?: number;
  input_events: number;
}

export interface TakeoverResult {
  takeover: TakeoverInfo;
}

export interface TakeoverAuditEntry {
  seq: number;
  reason: TakeoverReason;
  requested_by: string;
  requested_at_ms: number;
  status: string;
  completed_by?: string;
  completed_at_ms?: number;
  input_events: number;
}

export interface TakeoverStateResult {
  takeover: TakeoverInfo;
  audit: TakeoverAuditEntry[];
}

export interface RequestHumanOptions {
  message?: string;
  /** Request lifetime, 1..=1800000 (default 300000). */
  timeout_ms?: number;
}

export interface NetworkEvent {
  event: string;
  request_id: string;
  url: string;
  method?: string;
  status?: number;
  content_type?: string;
  duration_ms?: number;
  resource_type?: string;
  failed: boolean;
  headers?: Record<string, string>;
  /** Captured response body; only when body capture was explicitly
   * enabled (off by default) and the content type is allowlisted.
   * Can contain secrets the page received. */
  body?: string;
  body_encoding?: "utf-8" | "base64";
  body_truncated?: boolean;
  body_bytes?: number;
}

/** Opt-in response-body capture state for a session. */
export interface BodyCaptureState {
  enabled: boolean;
  max_body_bytes: number;
  max_total_body_bytes: number;
}

/** Outcome of uploadFiles: the file input plus how many files were set. */
export interface UploadOutcome extends LocatorOutcome {
  files: number;
}

/** Outcome of dragAndDrop: both resolved elements. */
export interface DragOutcome {
  source: ElementInfo;
  target: ElementInfo;
}

/** Element state waitForSelector can await. */
export type SelectorState = "visible" | "hidden" | "attached" | "detached";

/** Page lifecycle state waitForLoadState can await. */
export type LoadState = "domcontentloaded" | "load" | "networkidle";

/**
 * Result of a wait that matched (timeouts throw instead, naming what
 * was awaited and the last observed state). Extra fields depend on
 * the wait kind: selector/tag, text_length, url, or
 * ready_state/inflight/idle_ms.
 */
export interface WaitResult {
  matched: true;
  awaited: string;
  state: string;
  elapsed_ms: number;
  timeout_ms: number;
  selector?: string;
  tag?: string | null;
  text_length?: number | null;
  url?: string;
  ready_state?: string;
  inflight?: number;
  idle_ms?: number;
  frame?: FrameInfo;
}

/** One frame (main frame or iframe) of the active tab. */
export interface FrameInfo {
  /** CDP frame id; pass as frame_id to act/read inside this frame.
   * Changes when the frame navigates or is removed — re-list then. */
  id: string;
  parent_id: string | null;
  name: string;
  /** Redacted URL. */
  url: string;
  main: boolean;
  depth: number;
}

export interface FramesResult {
  frames: FrameInfo[];
  /** Frames past the listing cap that were not returned. */
  truncated: number;
}

export interface WaitForFrameOptions {
  frame_id?: string;
  /** Substring, or `*`-glob; matched against the redacted URL. */
  url_pattern?: string;
  timeout_ms?: number;
}

export interface WaitForSelectorOptions {
  state?: SelectorState;
  /** 1–120000; defaults to the session action timeout. */
  timeout_ms?: number;
}

export interface WaitForTextOptions {
  /** Scope the search to this CSS selector. */
  selector?: string;
  case_sensitive?: boolean;
  timeout_ms?: number;
}

export interface WaitOptions {
  timeout_ms?: number;
}

/** How JavaScript dialogs are answered. Default: "dismiss". */
export type DialogPolicy = "accept" | "dismiss";

/** One answered JavaScript dialog (message truncated, URL redacted). */
export interface DialogRecord {
  type: string;
  message: string;
  default_prompt: string | null;
  url: string;
  action: DialogPolicy;
  at_ms: number;
  tab_id: string;
}

export interface DialogsResult {
  policy: DialogPolicy;
  prompt_text_set: boolean;
  dialogs: DialogRecord[];
  dropped: number;
}

export interface DialogPolicyResult {
  policy: DialogPolicy;
  /** The prompt text itself is never echoed back. */
  prompt_text_set: boolean;
}

/** One download in the session directory. Paths are never exposed. */
export interface DownloadInfo {
  filename: string;
  bytes: number;
  state: "in_progress" | "completed";
}

export interface DownloadsResult {
  downloads: DownloadInfo[];
  truncated: boolean;
}

/** Viewport/device metrics override (test emulation). */
export interface EmulationViewport {
  /** 100–8192 px per side. */
  width: number;
  height: number;
  /** 0.1–5, default 1. */
  device_scale_factor?: number;
  mobile?: boolean;
  touch?: boolean;
}

/** Geolocation override (test coordinates supplied by the caller). */
export interface EmulationGeolocation {
  latitude: number;
  longitude: number;
  /** Metres, default 1. */
  accuracy?: number;
}

/**
 * Partial test-emulation update: present fields merge into the
 * session state, new tabs inherit it, `clear: true` resets every
 * override (and cannot combine with other fields). For testing your
 * own sites at other sizes/locales — not anti-detection.
 */
export interface EmulationOptions {
  viewport?: EmulationViewport;
  /** BCP 47 tag, e.g. "de-DE". */
  locale?: string;
  /** IANA name, e.g. "Europe/Berlin". */
  timezone?: string;
  geolocation?: EmulationGeolocation;
  user_agent?: string;
  clear?: boolean;
}

/** Stored emulation state after an update; null means no override. */
export interface EmulationState {
  viewport: Required<EmulationViewport> | null;
  locale: string | null;
  timezone: string | null;
  geolocation: Required<EmulationGeolocation> | null;
  user_agent: string | null;
}

/** A cookie as returned by the engine. Values are credentials. */
export interface Cookie {
  name: string;
  value: string;
  domain: string;
  path: string;
  /** Epoch seconds; -1 for session cookies. */
  expires: number;
  size: number;
  http_only: boolean;
  secure: boolean;
  session: boolean;
  same_site?: string | null;
}

export interface CookiesResult {
  cookies: Cookie[];
  truncated: boolean;
}

/** One cookie to set. Without url/domain the active page's URL is used. */
export interface CookieSpec {
  name: string;
  value: string;
  url?: string;
  domain?: string;
  path?: string;
  secure?: boolean;
  http_only?: boolean;
  same_site?: "Strict" | "Lax" | "None";
  /** Epoch seconds. */
  expires?: number;
}

export interface ClearStorageResult {
  cleared_origin: string;
}

/** One cookie in a Playwright storage state. Values are credentials. */
export interface StorageStateCookie {
  name: string;
  value: string;
  domain: string;
  path: string;
  /** Epoch seconds; -1 for session cookies. */
  expires: number;
  httpOnly: boolean;
  secure: boolean;
  sameSite: "Strict" | "Lax" | "None";
}

export interface StorageStateLocalStorageEntry {
  name: string;
  value: string;
}

export interface StorageStateOrigin {
  /** Canonical serialized origin, e.g. "https://example.com". */
  origin: string;
  localStorage: StorageStateLocalStorageEntry[];
}

/**
 * Playwright `context.storageState()` shape: cookies plus per-origin
 * localStorage. sessionStorage and IndexedDB are never included.
 * Treat the whole document as a credential.
 */
export interface StorageState {
  cookies: StorageStateCookie[];
  origins: StorageStateOrigin[];
}

/** Counts from a storage-state import; values are never echoed. */
export interface StorageStateImportResult {
  cookies: number;
  origins: number;
  local_storage_entries: number;
}

export interface HarImportOptions {
  /** Anchored URL glob; only matching HAR entries are imported. */
  urlPattern?: string;
  /** Unmatched requests: "fallback" (default, still SSRF-checked) or "abort". */
  notFound?: "fallback" | "abort";
}

/** Counts from a HAR import; URLs, headers, and bodies are not echoed. */
export interface HarImportResult {
  imported: number;
  skipped: number;
  skipped_reasons: Record<string, number>;
  headers_dropped: number;
  body_bytes: number;
  rule_ids: number[];
}

/** What a matching route rule does with the request. */
export type RouteAction = "fulfill" | "abort" | "continue";

/**
 * A per-session request routing rule. `pattern` is an anchored URL
 * glob (`*`/`?`); first match wins. Fulfill/abort answer locally
 * without network access; continue is still SSRF-policy-checked and
 * cannot allowlist private addresses.
 */
export interface RouteRuleInput {
  pattern: string;
  action: RouteAction;
  /** Fulfill only: HTTP status, default 200. */
  status?: number;
  /** Fulfill only. */
  headers?: Record<string, string> | { name: string; value: string }[];
  /** Fulfill only: sets Content-Type unless headers already do. */
  content_type?: string;
  /** Fulfill only: response body, max 256 KiB. */
  body?: string;
  /** Abort only: a CDP Fetch.ErrorReason, default "Aborted". */
  error_reason?: string;
}

/** A stored route rule. Bodies are not echoed, only their size. */
export interface RouteRule {
  id: number;
  pattern: string;
  action: RouteAction;
  status?: number;
  headers?: Record<string, string>;
  body_bytes?: number;
  error_reason?: string;
}

export interface ClearRouteRulesResult {
  /** Count cleared, or (single-rule removal) whether it existed. */
  removed: number | boolean;
  rule_id?: number;
}

/** One captured page error (message truncated, URLs redacted). */
export interface PageError {
  level: "error";
  message: string;
  source: string | null;
  line: number | null;
  column: number | null;
  timestamp: number | null;
}

export interface PageErrorsResult {
  errors: PageError[];
  /** Errors dropped because the bounded ring was full. */
  dropped: number;
}

/** Outcome of download: the clicked element and the saved file. */
export interface DownloadOutcome {
  element: ElementInfo;
  /** Path of the downloaded file in the session download directory. */
  file: string;
  bytes: number;
}

/** One recorded, replayable step. Sensitive fields hold a
 * `{{placeholder}}` token, never the real value. */
export interface RecordedStep {
  action: string;
  locator?: Locator;
  source?: Locator;
  target?: Locator;
  url?: string;
  text?: string;
  key?: string;
  value?: string;
  files?: string;
  selector?: string | null;
  pattern?: string;
  state?: string;
  policy?: string;
  prompt_text?: string | null;
  case_sensitive?: boolean;
  dx?: number;
  dy?: number;
}

export interface RecordingPlaceholder {
  name: string;
  kind: string;
}

/** Recording export: JSON steps + generated SDK/Playwright code. */
export interface RecordingExport {
  version: number;
  steps: RecordedStep[];
  placeholders: RecordingPlaceholder[];
  typescript: string;
  python: string;
  /** @playwright/test test; wait steps become expect assertions. */
  playwright_typescript: string;
  /** Playwright Python sync-API script. */
  playwright_python: string;
  /** pytest-playwright test (page fixture). */
  pytest: string;
  notes: string;
}

export interface ReplayOptions {
  /** Placeholder values by name; upload_files takes string[]. */
  substitutions?: Record<string, string | string[]>;
  /** Per-step timeout, max 120000. Default: session action timeout. */
  step_timeout_ms?: number;
  /** Default true: first failure ends the replay. */
  stop_on_error?: boolean;
}

export interface ReplayStepResult {
  index: number;
  action: string;
  ok: boolean;
  duration_ms: number;
  error?: string;
  kind?: string;
}

export interface ReplayReport {
  steps_total: number;
  steps_run: number;
  failed_at: number | null;
  results: ReplayStepResult[];
}

export interface CaptureFramesOptions {
  /** 100..=30000, default 3000. */
  duration_ms?: number;
  /** 1..=300, default 60. */
  max_frames?: number;
  /** JPEG quality 1..=100, default 70. */
  quality?: number;
  max_width?: number;
  max_height?: number;
}

export interface CapturedFrame {
  index: number;
  /** Milliseconds since capture start. */
  at_ms: number;
  timestamp: number;
  width: number;
  height: number;
  mime_type: string;
  /** Base64 JPEG. */
  data: string;
}

/** Timed JPEG frame bundle — not an encoded video container. */
export interface FrameBundle {
  format: "jpeg-frame-bundle";
  duration_ms: number;
  frame_count: number;
  total_base64_bytes: number;
  truncated: boolean;
  frames: CapturedFrame[];
  notes: string;
}

/** Session checkpoint metadata (browser_checkpoint_session /
 * browser_list_checkpoints). Tab URLs are redacted; the checkpoint
 * file itself is a per-owner credential (cookies/storage). */
export interface CheckpointMeta {
  checkpoint_id: string;
  name: string | null;
  owner: string;
  created_at_ms: number;
  expires_at_ms: number;
  mode: BrowserMode;
  isolation: "process" | "context";
  tabs: { url: string }[];
  active_tab: number;
  route_rules: number;
  /** Fulfill rules whose bodies were dropped at capture (never persisted). */
  fulfill_bodies_dropped: number;
  bytes: number;
  /** Present only on corrupt entries in a checkpoint list. */
  corrupt?: boolean;
  error?: string;
}

export interface CheckpointList {
  owner: string;
  checkpoints: CheckpointMeta[];
}

export interface CheckpointOptions {
  /** Optional label [A-Za-z0-9._@-]{1,64}. */
  name?: string;
  /** 60..=2592000 (30 days). Default 7 days. */
  ttl_seconds?: number;
}

/** Result of restoring a checkpoint into a new session. */
export interface CheckpointRestoreReport {
  session_id: string;
  checkpoint_id: string;
  owner: string;
  mode: BrowserMode;
  isolation: "process" | "context";
  tabs_restored: number;
  /** Parts not restored exactly (dropped fulfill bodies, refused URLs). */
  warnings: string[];
}

/** Visual baseline metadata (browser_capture_baseline /
 * browser_list_baselines). Image data is never returned in lists;
 * the stored file is owner-scoped 0600 in the data dir. */
export interface BaselineMeta {
  name: string;
  owner: string;
  width: number;
  height: number;
  png_bytes: number;
  file_bytes: number;
  /** Redacted URL of the captured tab. */
  url: string;
  created_at_ms: number;
  updated_at_ms: number;
  /** Present only on corrupt entries in a baseline list. */
  corrupt?: boolean;
  error?: string;
}

export interface BaselineList {
  owner: string;
  baselines: BaselineMeta[];
}

export interface VisualDiffOptions {
  /** Per-channel tolerance 0..255 (default 16). */
  threshold?: number;
  /** Pass bound: passed = diff_ratio <= max_diff_ratio. */
  max_diff_ratio?: number;
  /** CSS selectors excluded from the comparison (max 32). */
  mask_selectors?: string[];
  /** Include a bounded diff PNG (changed pixels red). */
  include_diff_image?: boolean;
}

export interface VisualDiffRegion {
  x: number;
  y: number;
  width: number;
  height: number;
  changed_pixels: number;
}

/** Result of browser_visual_diff / POST .../visual-diff. */
export interface VisualDiffResult {
  name: string;
  owner: string;
  width: number;
  height: number;
  threshold: number;
  changed_pixels: number;
  compared_pixels: number;
  masked_pixels: number;
  diff_ratio: number;
  identical: boolean;
  max_diff_ratio?: number;
  passed?: boolean;
  regions: VisualDiffRegion[];
  regions_total: number;
  mask_not_found: string[];
  diff_image_base64?: string;
  diff_image_mime?: string;
  diff_image_dropped?: boolean;
}

/** One content-free audit record (browser_get_audit_log /
 * GET /v1/admin/audit): who/what/when/outcome only — never bodies,
 * headers, tokens, typed text, or raw URLs. */
export interface AuditEntry {
  seq: number;
  at_unix_ms: number;
  /** "rest" | "mcp" | "cdp" | "events" | "screencast" */
  surface: string;
  /** "operator", a scoped-token name, or "anonymous". */
  principal: string;
  /** HTTP method or MCP tool name. */
  action: string;
  /** Route template with ids replaced, or the tool name. */
  route: string;
  status: number;
  outcome: "ok" | "denied" | "rate_limited" | "error";
  session_id?: string;
  remote_ip?: string;
  duration_ms: number;
}

export interface AuditLogPage {
  entries: AuditEntry[];
  held: number;
  dropped: number;
  file_errors: number;
  next_seq: number;
}

/** Result of a live config reload (browser_reload_config /
 * POST /v1/admin/reload-config). Names only, never digests. */
export interface ReloadReport {
  applied: string[];
  tokens_before: number;
  tokens_after: number;
  revoked: string[];
  rotated: string[];
  added: string[];
  sessions_closed: number;
  requires_restart: string[];
}

/** What a page-change watch observes. */
export type WatchKind = "locator" | "text" | "url";

/** Page-change watch specification (browser_start_watch).
 * Baseline is captured at start; later changes become events.
 * webhook_url delivery requires the host to be in operator config
 * watch.webhook_allowed_hosts and is HMAC-SHA256 signed. */
export interface WatchSpec {
  kind: WatchKind;
  locator?: Locator;
  /** CSS scope (text) or CSS shorthand (locator). */
  selector?: string;
  /** kind=text: needle whose presence is watched. */
  text?: string;
  /** kind=url: substring or *-glob pattern. */
  url_pattern?: string;
  /** Poll interval, 250..=60000 (default 1000). */
  interval_ms?: number;
  /** Watch lifetime seconds, 10..=86400 (default 3600). */
  ttl_seconds?: number;
  webhook_url?: string;
  /** Include bounded (500 chars) observed text in events. */
  include_text?: boolean;
  tab_id?: string;
}

export interface WatchWebhookStatus {
  host: string;
  deliveries: number;
  failures: number;
  last_status: number | null;
  last_error: string | null;
}

export interface WatchEvent {
  type: "page.changed" | "watch.expired" | "watch.error";
  seq: number;
  watch_id: string;
  session_id: string;
  tab_id: string;
  kind: WatchKind;
  at_unix_ms: number;
  previous_hash?: string;
  hash: string;
  previous_state?: Record<string, unknown>;
  state: Record<string, unknown>;
  text?: string | null;
  error?: string | null;
}

export interface WatchInfo {
  watch_id: string;
  session_id: string;
  tab_id: string;
  kind: WatchKind;
  state: "active" | "stopped" | "expired" | "error";
  interval_ms: number;
  ttl_seconds: number;
  include_text: boolean;
  created_at_unix_ms: number;
  baseline_hash: string;
  last_hash: string;
  last_state: Record<string, unknown>;
  polls: number;
  events_dropped: number;
  next_seq: number;
  last_error: string | null;
  webhook: WatchWebhookStatus | null;
  events?: WatchEvent[];
}

export interface WatchResult {
  watch: WatchInfo;
}

export interface WatchListResult {
  watches: WatchInfo[];
  max_active: number;
}

export interface WaitForChangeResult {
  watch_id: string;
  state: WatchInfo["state"];
  timed_out: boolean;
  events: WatchEvent[];
  next_seq: number;
  events_dropped: number;
}
