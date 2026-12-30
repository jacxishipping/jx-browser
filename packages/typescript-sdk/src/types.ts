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

export interface SessionInfo {
  id: string;
  owner: string;
  mode: BrowserMode;
  /** "process" (dedicated Chromium) or "context" (shared process). */
  isolation?: string;
  created_at_ms: number;
  tabs: TabInfo[];
  suspended: boolean;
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
