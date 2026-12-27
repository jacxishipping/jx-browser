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
 * A way to find an element. Set at least one field. When several are set the
 * engine tries them in a fixed fallback order and reports which one matched.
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
}

/** Filters for getInteractiveElements. */
export interface InteractiveQuery {
  element_type?: ElementType;
  text?: string;
  visible_only?: boolean;
  limit?: number;
}

/** A resolved element plus the strategy that matched it. */
export interface LocatorOutcome {
  element: ElementInfo;
  strategy: string;
}

export type ScreenshotFormat = "png" | "jpeg";

export interface ScreenshotOptions {
  format?: ScreenshotFormat;
  /** JPEG quality, 0-100. Ignored for PNG. */
  quality?: number;
  full_page?: boolean;
  /** CSS selector; captures the element box instead of the page. */
  element?: string;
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
}
