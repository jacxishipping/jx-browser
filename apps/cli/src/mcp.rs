//! MCP server over stdio: newline-delimited JSON-RPC 2.0.
//!
//! Implements the Model Context Protocol subset agents need:
//! `initialize`, `ping`, `tools/list`, `tools/call`.
//!
//! Every tool call is authorized against the session's permission level and
//! every result is plain JSON (images are returned as base64 content blocks).
//! Tool input schemas are declared in `tools()` and validated by the
//! individual tool handlers.

use jx_core::{
    BoundingBox, ElementType, InteractiveQuery, JxResult, Locator, PdfOptions, Permission,
    ScreenshotFormat, ScreenshotOptions,
};
use jx_permission::guard::Operation;
use jx_session::browser::Browser;
#[cfg(test)]
use jx_session::browser::BrowserHandle;
use serde_json::{json, Value};
use std::io::{BufRead, Write};
use std::time::Duration;

const PROTOCOL_VERSION: &str = "2025-06-18";

/// One MCP tool definition.
pub struct ToolDef {
    pub name: &'static str,
    pub description: &'static str,
    pub input_schema: Value,
}

fn obj(props: Value, required: &[&str]) -> Value {
    json!({ "type": "object", "properties": props, "required": required, "additionalProperties": false })
}

fn frame_id_prop() -> Value {
    json!({ "type": "string", "description": "Frame id from browser_list_frames; act/read inside that iframe instead of the main frame" })
}

fn session_id_prop() -> Value {
    json!({ "type": "string", "description": "Session id returned by browser_launch" })
}

/// The full tool catalog.
pub fn tools() -> Vec<ToolDef> {
    let sid = session_id_prop();
    vec![
        ToolDef {
            name: "browser_launch",
            description: "Launch a new isolated browser session for the calling agent.",
            input_schema: obj(json!({
                "mode": { "type": "string", "enum": ["lightweight", "full", "headed"], "description": "Execution profile" },
                "owner": { "type": "string", "description": "Agent id that owns the session" },
                "permission": { "type": "string", "enum": ["READ","INTERACT","DOWNLOAD","NETWORK","ADMIN"], "description": "Permission level granted to the owner" },
                "profile": { "type": "string", "description": "Saved auth profile to restore (cookies + localStorage); created by browser_save_profile. Missing profile starts logged out. Mutually exclusive with storage_state." },
                "storage_state": storage_state_schema(),
                "isolation": { "type": "string", "enum": ["process", "context"], "description": "process (default): dedicated Chromium. context: isolated browser context in a shared process — much denser, weaker isolation, trusted same-tenant only." },
                "emulation": emulation_schema()
            }), &[]),
        },
        ToolDef {
            name: "browser_save_profile",
            description: "Save this session's auth state (cookies + current-origin localStorage) under a named profile for its owner, to restore on a later browser_launch with profile. The saved file is a credential.",
            input_schema: obj(json!({ "session_id": session_id_prop(), "name": { "type": "string" } }), &["session_id", "name"]),
        },
        ToolDef {
            name: "browser_export_storage_state",
            description: "Export Playwright-compatible storageState JSON {cookies, origins:[{origin, localStorage:[{name, value}]}]} (ADMIN permission, like browser_save_profile). Captures every cookie plus localStorage for origins of open top-level tabs; sessionStorage and IndexedDB are never included, and origins navigated away from are not retained. The result is a credential that restores a logged-in session. Caps: 2000 cookies, 128 origins, 10000 localStorage entries, 8MiB; export fails explicitly instead of truncating.",
            input_schema: obj(json!({ "session_id": session_id_prop() }), &["session_id"]),
        },
        ToolDef {
            name: "browser_import_storage_state",
            description: "Import a Playwright storageState JSON document into this session (NETWORK permission). The whole document is strictly validated before anything applies: exact cookie/origin fields, canonical http(s) origins, caps (2000 cookies, 128 origins, 10000 entries, 8MiB), no duplicates; sessionStorage/indexedDB keys are rejected, never silently dropped. Cookies apply immediately; localStorage applies on navigation to each origin in current and future tabs (mirrored into matching open tabs, app changes preserved). Returns counts only. Also accepted as storage_state on browser_launch for a new session.",
            input_schema: obj(json!({ "session_id": session_id_prop(), "storage_state": storage_state_schema() }), &["session_id", "storage_state"]),
        },
        ToolDef {
            name: "browser_checkpoint_session",
            description: "Checkpoint this session for later resume after a server restart (ADMIN permission, like browser_save_profile). Captures tab URLs + active tab, cookies + current-origin localStorage, emulation, dialog/popup policy and route rules into a per-owner credential file (0600, atomic write, max 32 per owner, TTL default 7 days, ttl_seconds 60..=2592000). Never persisted: typed text, dialog prompt text, permission grants, body capture (off after restore), and fulfill route bodies/headers (restored empty, content-type only, counted in the result). Returns checkpoint metadata with redacted URLs.",
            input_schema: obj(json!({ "session_id": session_id_prop(), "name": { "type": "string", "description": "Optional label [A-Za-z0-9._@-]{1,64}" }, "ttl_seconds": { "type": "integer", "minimum": 60, "maximum": 2592000 } }), &["session_id"]),
        },
        ToolDef {
            name: "browser_list_checkpoints",
            description: "List an owner's session checkpoints (metadata only, redacted tab URLs; expired ones are pruned, corrupt ones flagged). Owner defaults to mcp-agent; checkpoints are per-owner and unreachable across owners.",
            input_schema: obj(json!({ "owner": { "type": "string" } }), &[]),
        },
        ToolDef {
            name: "browser_restore_checkpoint",
            description: "Restore a checkpoint into a NEW session (works after a server restart; the checkpoint file is the state). Owner must match the checkpoint's owner (default mcp-agent). Mode/isolation default to the checkpoint's; permission defaults to INTERACT and is never taken from the checkpoint. Tab URLs re-navigate under the current SSRF policy; the report lists warnings (e.g. dropped fulfill bodies, refused URLs).",
            input_schema: obj(json!({
                "checkpoint_id": { "type": "string" },
                "owner": { "type": "string" },
                "mode": { "type": "string", "enum": ["lightweight", "full", "headed"] },
                "permission": { "type": "string", "enum": ["READ","INTERACT","DOWNLOAD","NETWORK","ADMIN"] },
                "isolation": { "type": "string", "enum": ["process", "context"] }
            }), &["checkpoint_id"]),
        },
        ToolDef {
            name: "browser_delete_checkpoint",
            description: "Delete one of an owner's session checkpoints. Owner defaults to mcp-agent.",
            input_schema: obj(json!({ "checkpoint_id": { "type": "string" }, "owner": { "type": "string" } }), &["checkpoint_id"]),
        },
        ToolDef {
            name: "browser_get_audit_log",
            description: "Read the content-free audit log (who/what/when/outcome for REST and MCP calls; never bodies, headers, tokens, typed text or raw URLs). Operator surface: the MCP caller is the local operator. limit 1..1000 (default 100), since_seq pages forward.",
            input_schema: obj(json!({ "limit": { "type": "integer", "minimum": 1, "maximum": 1000 }, "since_seq": { "type": "integer", "minimum": 0 } }), &[]),
        },
        ToolDef {
            name: "browser_reload_config",
            description: "Live-reload the startup config file (JX_BROWSER_CONFIG) without restarting: scoped tokens (rotation/revocation — revoked principals' sessions are closed), rate limits, trusted proxies, audit and usage quotas apply atomically; a broken edit changes nothing. Sections needing restart are reported. Operator surface.",
            input_schema: obj(json!({}), &[]),
        },
        ToolDef {
            name: "browser_close",
            description: "Close a session and shut down its browser process.",
            input_schema: obj(json!({ "session_id": sid }), &["session_id"]),
        },
        ToolDef {
            name: "browser_navigate",
            description: "Navigate the active tab and wait for load.",
            input_schema: obj(json!({ "session_id": session_id_prop(), "url": { "type": "string" } }), &["session_id", "url"]),
        },
        ToolDef {
            name: "browser_back",
            description: "Go back in history.",
            input_schema: obj(json!({ "session_id": session_id_prop() }), &["session_id"]),
        },
        ToolDef {
            name: "browser_reload",
            description: "Reload the active tab and wait for load.",
            input_schema: obj(json!({ "session_id": session_id_prop() }), &["session_id"]),
        },
        ToolDef {
            name: "browser_forward",
            description: "Go forward in history.",
            input_schema: obj(json!({ "session_id": session_id_prop() }), &["session_id"]),
        },
        ToolDef {
            name: "browser_new_tab",
            description: "Open a new tab in the session.",
            input_schema: obj(json!({ "session_id": session_id_prop() }), &["session_id"]),
        },
        ToolDef {
            name: "browser_close_tab",
            description: "Close a tab (not the last one).",
            input_schema: obj(json!({ "session_id": session_id_prop(), "tab_id": { "type": "string" } }), &["session_id", "tab_id"]),
        },
        ToolDef {
            name: "browser_list_tabs",
            description: "List the session's tabs with url and title.",
            input_schema: obj(json!({ "session_id": session_id_prop() }), &["session_id"]),
        },
        ToolDef {
            name: "browser_focus_tab",
            description: "Make a tab (by tab_id from browser_list_tabs/browser_list_popups) the active tab.",
            input_schema: obj(json!({ "session_id": session_id_prop(), "tab_id": { "type": "string" } }), &["session_id", "tab_id"]),
        },
        ToolDef {
            name: "browser_list_frames",
            description: "List the active tab's frames (main + iframes): id, parent_id, name, redacted url, main flag, depth. Pass a frame id as frame_id to browser_click/browser_fill/browser_get_compact_page/browser_get_interactive_elements/browser_extract_text to work inside that iframe. Ids change when a frame navigates or is removed; re-list then.",
            input_schema: obj(json!({ "session_id": session_id_prop() }), &["session_id"]),
        },
        ToolDef {
            name: "browser_wait_for_frame",
            description: "Wait for a frame to exist and finish loading, optionally matching a URL pattern (substring, or *-glob; matched against the redacted URL). Give frame_id, url_pattern, or both (url_pattern alone waits for any matching frame).",
            input_schema: obj(json!({ "session_id": session_id_prop(), "frame_id": frame_id_prop(), "url_pattern": { "type": "string" }, "timeout_ms": { "type": "integer", "minimum": 1, "maximum": 120000 } }), &["session_id"]),
        },
        ToolDef {
            name: "browser_click",
            description: "Click an element. Provide at least one locator field. Pass frame_id (from browser_list_frames) to click inside an iframe.",
            input_schema: obj(json!({ "session_id": session_id_prop(), "locator": locator_schema(), "frame_id": frame_id_prop() }), &["session_id", "locator"]),
        },
        ToolDef {
            name: "browser_type",
            description: "Type text into an element without clearing it first.",
            input_schema: obj(json!({ "session_id": session_id_prop(), "locator": locator_schema(), "text": { "type": "string" } }), &["session_id", "locator", "text"]),
        },
        ToolDef {
            name: "browser_fill",
            description: "Clear an input and fill it with text. Pass frame_id to fill inside an iframe.",
            input_schema: obj(json!({ "session_id": session_id_prop(), "locator": locator_schema(), "text": { "type": "string" }, "frame_id": frame_id_prop() }), &["session_id", "locator", "text"]),
        },
        ToolDef {
            name: "browser_scroll",
            description: "Scroll the window by dx/dy pixels, or scroll an element into view.",
            input_schema: obj(json!({ "session_id": session_id_prop(), "selector": { "type": "string" }, "dx": { "type": "number" }, "dy": { "type": "number" } }), &["session_id"]),
        },
        ToolDef {
            name: "browser_press_key",
            description: "Press a key: Enter, Tab, Escape, ArrowDown, a single character...",
            input_schema: obj(json!({ "session_id": session_id_prop(), "key": { "type": "string" } }), &["session_id", "key"]),
        },
        ToolDef {
            name: "browser_hover",
            description: "Move the mouse over an element.",
            input_schema: obj(json!({ "session_id": session_id_prop(), "locator": locator_schema() }), &["session_id", "locator"]),
        },
        ToolDef {
            name: "browser_double_click",
            description: "Double-click an element. Provide at least one locator field.",
            input_schema: obj(json!({ "session_id": session_id_prop(), "locator": locator_schema() }), &["session_id", "locator"]),
        },
        ToolDef {
            name: "browser_select_option",
            description: "Select a <select> option by value or label, dispatching input/change events.",
            input_schema: obj(json!({ "session_id": session_id_prop(), "locator": locator_schema(), "value": { "type": "string" } }), &["session_id", "locator", "value"]),
        },
        ToolDef {
            name: "browser_check",
            description: "Check a checkbox or radio (no-op if already checked).",
            input_schema: obj(json!({ "session_id": session_id_prop(), "locator": locator_schema() }), &["session_id", "locator"]),
        },
        ToolDef {
            name: "browser_uncheck",
            description: "Uncheck a checkbox (no-op if already unchecked).",
            input_schema: obj(json!({ "session_id": session_id_prop(), "locator": locator_schema() }), &["session_id", "locator"]),
        },
        ToolDef {
            name: "browser_upload_files",
            description: "Set local files on an <input type=file> (may be hidden). Paths are on the machine running jx-browser; at most 32 regular files, 512 MiB each. Requires DOWNLOAD permission: uploading exposes local files to the page. Launch the session with permission DOWNLOAD or higher.",
            input_schema: obj(json!({ "session_id": session_id_prop(), "locator": locator_schema(), "files": { "type": "array", "items": { "type": "string" }, "minItems": 1, "maxItems": 32 } }), &["session_id", "locator", "files"]),
        },
        ToolDef {
            name: "browser_drag_and_drop",
            description: "Drag from the source element to the target element with real mouse events. Both must be visible in the viewport together.",
            input_schema: obj(json!({ "session_id": session_id_prop(), "source": locator_schema(), "target": locator_schema() }), &["session_id", "source", "target"]),
        },
        ToolDef {
            name: "browser_screenshot",
            description: "Capture the viewport, full page or an element. Returns a PNG/JPEG image content block.",
            input_schema: obj(json!({
                "session_id": session_id_prop(),
                "format": { "type": "string", "enum": ["png", "jpeg"] },
                "quality": { "type": "integer", "minimum": 0, "maximum": 100 },
                "full_page": { "type": "boolean" },
                "element": { "type": "string", "description": "CSS selector to capture" },
                "locator": locator_schema(),
                "clip": { "type": "object", "properties": { "x": { "type": "number" }, "y": { "type": "number" }, "width": { "type": "number" }, "height": { "type": "number" } }, "required": ["x", "y", "width", "height"], "additionalProperties": false, "description": "Clip region in CSS pixels (bounded)" }
            }), &["session_id"]),
        },
        ToolDef {
            name: "browser_capture_baseline",
            description: "Capture the active tab's viewport PNG as a named visual baseline for the session owner (INTERACT; overwrites same name). Stored owner-scoped in the data dir (0600, max 64 per owner, PNG max 16MiB, max 16M pixels). Viewport only, so later diffs have a stable coordinate space. Returns baseline metadata (dimensions, redacted URL), never image data.",
            input_schema: obj(json!({ "session_id": session_id_prop(), "name": { "type": "string", "description": "Baseline name [A-Za-z0-9._@-]{1,64}" } }), &["session_id", "name"]),
        },
        ToolDef {
            name: "browser_visual_diff",
            description: "Compare the active tab's current viewport against a named baseline (READ). Pixel diff runs in-page on a canvas (Chromium decodes both PNGs; no image leaves the machine). A pixel is changed when any RGBA channel differs by more than threshold (0-255, default 16). mask_selectors (CSS, open shadow pierced, max 32) exclude element rects from numerator and denominator; unmatched selectors are reported in mask_not_found. Returns changed/compared/masked pixels, diff_ratio, identical, changed-region boxes (32px grid cells merged, largest first, max 20), and passed when max_diff_ratio is given. Dimension mismatch fails explicitly. include_diff_image adds a bounded PNG (changed pixels red over dimmed current; dropped with diff_image_dropped past 8MiB base64).",
            input_schema: obj(json!({
                "session_id": session_id_prop(),
                "name": { "type": "string" },
                "threshold": { "type": "integer", "minimum": 0, "maximum": 255 },
                "max_diff_ratio": { "type": "number", "minimum": 0, "maximum": 1 },
                "mask_selectors": { "type": "array", "items": { "type": "string" }, "maxItems": 32 },
                "include_diff_image": { "type": "boolean" }
            }), &["session_id", "name"]),
        },
        ToolDef {
            name: "browser_list_baselines",
            description: "List an owner's visual baselines (metadata only, never image data; corrupt entries flagged). Owner defaults to mcp-agent; baselines are per-owner and unreachable across owners.",
            input_schema: obj(json!({ "owner": { "type": "string" } }), &[]),
        },
        ToolDef {
            name: "browser_delete_baseline",
            description: "Delete one of an owner's visual baselines. Owner defaults to mcp-agent.",
            input_schema: obj(json!({ "name": { "type": "string" }, "owner": { "type": "string" } }), &["name"]),
        },
        ToolDef {
            name: "browser_pdf",
            description: "Render the page to PDF (headless modes only). Returns JSON {mime_type, bytes, data} with base64 data. Dimensions in inches; defaults US Letter, 0.4in margins, scale 1.",
            input_schema: obj(json!({
                "session_id": session_id_prop(),
                "landscape": { "type": "boolean" },
                "print_background": { "type": "boolean" },
                "scale": { "type": "number", "minimum": 0.1, "maximum": 2 },
                "paper_width": { "type": "number", "minimum": 1, "maximum": 100 },
                "paper_height": { "type": "number", "minimum": 1, "maximum": 100 },
                "margin_top": { "type": "number", "minimum": 0, "maximum": 10 },
                "margin_bottom": { "type": "number", "minimum": 0, "maximum": 10 },
                "margin_left": { "type": "number", "minimum": 0, "maximum": 10 },
                "margin_right": { "type": "number", "minimum": 0, "maximum": 10 }
            }), &["session_id"]),
        },
        ToolDef {
            name: "browser_evaluate",
            description: "Evaluate a JavaScript expression in the page and return its JSON value. Arbitrary JS is full page control, so this requires ADMIN permission. Expression and result are size-bounded; the expression is never logged or traced (length only).",
            input_schema: obj(json!({ "session_id": session_id_prop(), "expression": { "type": "string", "maxLength": 65536 } }), &["session_id", "expression"]),
        },
        ToolDef {
            name: "browser_get_dom",
            description: "Serialized HTML of the document or of a selector.",
            input_schema: obj(json!({ "session_id": session_id_prop(), "selector": { "type": "string" } }), &["session_id"]),
        },
        ToolDef {
            name: "browser_get_accessibility_tree",
            description: "Simplified accessibility tree (role, name, value).",
            input_schema: obj(json!({ "session_id": session_id_prop() }), &["session_id"]),
        },
        ToolDef {
            name: "browser_aria_snapshot",
            description: "Compact ARIA snapshot: accessibility tree as indented text (role, name, state), bounded. Prefer this over the raw accessibility tree for deciding role+name locators.",
            input_schema: obj(json!({ "session_id": session_id_prop(), "max_nodes": { "type": "integer", "minimum": 1, "maximum": 2000 } }), &["session_id"]),
        },
        ToolDef {
            name: "browser_a11y_audit",
            description: "Accessibility audit (READ): a bounded, labelled subset of checks, not a WCAG conformance verdict. From the accessibility tree: interactive controls with no accessible name. From the composed DOM (open shadow roots pierced): images without alt, form controls without a label, heading order/emptiness, generic link text, duplicate ids, missing html lang, positive tabindex, focusable content under aria-hidden, and text contrast only where solid fg/bg colors make it computable (gradients/images skipped, never guessed). Findings carry check/severity/selector/message; result has totals by severity/check, checks_run, scanned counts and truncated count. max_findings clamped 1..500 (default 100). Pass frame_id to audit an iframe (DOM checks only; the AX tree covers the whole page).",
            input_schema: obj(json!({ "session_id": session_id_prop(), "max_findings": { "type": "integer", "minimum": 1, "maximum": 500 }, "frame_id": frame_id_prop() }), &["session_id"]),
        },
        ToolDef {
            name: "browser_get_interactive_elements",
            description: "Interactive elements with stable refs, bounding boxes and metadata.",
            input_schema: obj(json!({
                "session_id": session_id_prop(),
                "element_type": { "type": "string", "enum": ["button","link","input","textarea","select","checkbox","radio","dialog","navigation","form","custom","other"] },
                "text": { "type": "string", "description": "Case-insensitive substring filter" },
                "visible_only": { "type": "boolean" },
                "limit": { "type": "integer", "minimum": 1, "maximum": 500 },
                "frame_id": frame_id_prop()
            }), &["session_id"]),
        },
        ToolDef {
            name: "browser_get_compact_page",
            description: "Compact agent-oriented page representation: only actionable elements, with stable refs, labels and actions. Far smaller than a full DOM dump. The result carries snapshot_id; pass it back as since after acting to get only added/changed/removed elements instead of the whole page.",
            input_schema: obj(json!({
                "session_id": session_id_prop(),
                "max_elements": { "type": "integer", "minimum": 1, "maximum": 500 },
                "include_hidden": { "type": "boolean" },
                "include_hrefs": { "type": "boolean" },
                "since": { "type": "integer", "description": "snapshot_id from a previous compact page on this tab; returns a diff (main frame only)" },
                "frame_id": frame_id_prop(),
                "format": { "type": "string", "enum": ["json", "markdown"], "default": "json" }
            }), &["session_id"]),
        },
        ToolDef {
            name: "browser_extract_text",
            description: "Visible text of the page, composed across open shadow roots (closed roots inaccessible). Pass frame_id for an iframe's text.",
            input_schema: obj(json!({ "session_id": session_id_prop(), "selector": { "type": "string" }, "frame_id": frame_id_prop() }), &["session_id"]),
        },
        ToolDef {
            name: "browser_extract_links",
            description: "All links with text and absolute href.",
            input_schema: obj(json!({ "session_id": session_id_prop() }), &["session_id"]),
        },
        ToolDef {
            name: "browser_extract_tables",
            description: "Tables as arrays of rows (header cells included).",
            input_schema: obj(json!({ "session_id": session_id_prop() }), &["session_id"]),
        },
        ToolDef {
            name: "browser_extract",
            description: "Structured extraction with a declarative schema (READ; no arbitrary JS). fields: [{name, css|locator, type, required, multiple, max_items, attr, item_type, fields}]. type: text (default)|number|bool|url|attr|html|table|object|list. Locators are the usual strategies, scoped to the enclosing object/list item, piercing open shadow roots; hidden elements match; no locator reads the scope element itself. Single fields are strict (>1 match = ambiguous error unless nth). Returns {data, errors:[{path, code, message}]}: field problems (missing_required, type_error, ambiguous, invalid_locator, truncated, sensitive_value) never fail the call; missing optional = null/[]. Coercion: number takes first numeric token ($1,299.00 -> 1299, 50% -> 50); bool true/yes/on/1/checked vs false/no/off/0/unchecked (checkbox reads checked); url resolves against page, javascript:/data:/file: rejected; attr needs attr name; table maps headers to row objects; list repeats fields (object items) or item_type (scalar items) per match. Password values never extracted. Caps: schema 64KiB/200 fields/depth 5, max_items <=1000 (default 100), result 1MiB. Pass frame_id to extract inside an iframe.",
            input_schema: obj(json!({ "session_id": session_id_prop(), "fields": { "type": "array", "minItems": 1, "items": extract_field_schema() }, "frame_id": frame_id_prop() }), &["session_id", "fields"]),
        },
        ToolDef {
            name: "browser_get_form_schema",
            description: "Form schema discovery (READ): every fillable field on the page (open shadow roots pierced, closed roots inaccessible) with label, name, id, type, required, disabled, readonly, multiple, form_index, visible, constraints (pattern/min/max/step/accept/autocomplete/placeholder/minlength/maxlength), options for select/radio/checkbox groups, and checked state. Forms listed with method and redacted action (origin+path). Current values are never included. Pass frame_id for an iframe.",
            input_schema: obj(json!({ "session_id": session_id_prop(), "frame_id": frame_id_prop() }), &["session_id"]),
        },
        ToolDef {
            name: "browser_fill_form",
            description: "Fill many form fields at once (INTERACT; file fields also require DOWNLOAD). values maps field name, label, or id (exact name first, then normalized label, then id; ambiguous keys are per-field errors, never silent first match) to string/number (text-like incl. date/time/email), bool (single checkbox), string (radio/select), array of strings (multi-select, checkbox group, file paths). Everything is validated before anything mutates: unknown/ambiguous keys, disabled/read-only, wrong types, constraint violations (required/pattern/length/range/step), unknown options, and file accept/count problems return per-field errors [{key, code, message}] and nothing is filled. dry_run returns the validated plan without mutating. submit:true also checks all required fields of the target form in prevalidation, then requestSubmit() after filling (explicit opt-in; form_index disambiguates multi-form pages). Returns {ok, dry_run, planned, filled, errors, submitted, form}. Values are never logged/traced/echoed; not recorded for replay. Pass frame_id to fill inside an iframe.",
            input_schema: obj(json!({ "session_id": session_id_prop(), "values": { "type": "object", "description": "Map of field name/label/id to value" }, "dry_run": { "type": "boolean", "default": false }, "submit": { "type": "boolean", "default": false }, "form_index": { "type": "integer", "minimum": 0 }, "frame_id": frame_id_prop() }), &["session_id", "values"]),
        },
        ToolDef {
            name: "browser_get_network_logs",
            description: "Recorded network events (requests, responses, failures, websockets). Header values are redacted.",
            input_schema: obj(json!({ "session_id": session_id_prop(), "clear": { "type": "boolean" } }), &["session_id"]),
        },
        ToolDef {
            name: "browser_get_har",
            description: "Network activity as HAR 1.2 JSON (redacted headers/URLs; bodies only when body capture was explicitly enabled).",
            input_schema: obj(json!({ "session_id": session_id_prop() }), &["session_id"]),
        },
        ToolDef {
            name: "browser_set_body_capture",
            description: "Enable/disable opt-in response-body capture for the session (NETWORK permission; off by default). When enabled, response bodies for text/JSON/XML content types are stored (per-body cap max_body_bytes, default 64KiB, hard cap 256KiB; 4MiB total per page, oldest evicted) and appear in browser_get_network_logs and HAR content.text. Bodies can contain secrets the page received — enable only when needed. Returns the capture state.",
            input_schema: obj(json!({ "session_id": session_id_prop(), "enabled": { "type": "boolean" }, "max_body_bytes": { "type": "integer", "minimum": 1, "maximum": 262144 } }), &["session_id", "enabled"]),
        },
        ToolDef {
            name: "browser_get_trace",
            description: "Debugging bundle: action trace (typed text never recorded), compact page, network HAR, console logs and a viewport screenshot.",
            input_schema: obj(json!({ "session_id": session_id_prop() }), &["session_id"]),
        },
        ToolDef {
            name: "browser_export_recording",
            description: "Export the session's recorded actions as a replayable step list plus generated TypeScript/Python SDK code and Playwright tests (playwright_typescript for @playwright/test, playwright_python sync-API script, pytest for pytest-playwright; wait steps become expect assertions) (NETWORK permission, like the trace). Typed text, select values, upload paths, dialog prompt text, wait patterns and credential-bearing URLs are placeholders ({{fill_1}} etc.), never values; supply them as replay substitutions. Frame-scoped, emulation, cookie, routing and evaluate actions are not recorded.",
            input_schema: obj(json!({ "session_id": session_id_prop() }), &["session_id"]),
        },
        ToolDef {
            name: "browser_replay",
            description: "Replay a recorded step list (from browser_export_recording) against this session. Max 500 steps, validated before anything runs; unknown actions and evaluate steps are rejected (replay is not an arbitrary-code path). substitutions supplies placeholder values by name (upload_files placeholders take an array of paths). step_timeout_ms bounds each step (default: session action timeout, max 120000); stop_on_error defaults true and the report names the failed step index. A replay containing upload_files also requires DOWNLOAD permission.",
            input_schema: obj(json!({ "session_id": session_id_prop(), "steps": { "type": "array", "maxItems": 500 }, "substitutions": { "type": "object" }, "step_timeout_ms": { "type": "integer", "minimum": 1, "maximum": 120000 }, "stop_on_error": { "type": "boolean", "default": true } }), &["session_id", "steps"]),
        },
        ToolDef {
            name: "browser_capture_frames",
            description: "Capture a timed JPEG frame bundle from the screencast (frames with relative at_ms timestamps + manifest). Not an encoded video container — assemble with ffmpeg if needed. Frames arrive on visual change, so a static page yields few. Bounded: duration_ms 100..=30000 (default 3000), max_frames 1..=300 (default 60), quality 1..=100 (default 70), max_width/max_height <=1920 (default 1280x720), 32MiB total.",
            input_schema: obj(json!({ "session_id": session_id_prop(), "duration_ms": { "type": "integer", "minimum": 100, "maximum": 30000 }, "max_frames": { "type": "integer", "minimum": 1, "maximum": 300 }, "quality": { "type": "integer", "minimum": 1, "maximum": 100 }, "max_width": { "type": "integer", "minimum": 1, "maximum": 1920 }, "max_height": { "type": "integer", "minimum": 1, "maximum": 1920 } }), &["session_id"]),
        },
        ToolDef {
            name: "browser_add_route_rule",
            description: "Add a per-session request routing rule (NETWORK permission). Pattern is an anchored glob over the whole URL: * = any sequence, ? = one character, backslash escapes the next character (\\? matches a literal query-string ?), rest literal (case-sensitive). First matching rule wins. fulfill (status/headers/body, body max 256KiB) and abort (error_reason, a CDP Fetch.ErrorReason) are answered locally and never touch the network, so they can mock private or nonexistent URLs. continue lets the request proceed but it must still pass the SSRF policy — a rule can never allowlist a private address. Max 64 rules per session; rules apply to all tabs and die with the session.",
            input_schema: obj(json!({
                "session_id": session_id_prop(),
                "pattern": { "type": "string", "description": "Anchored URL glob, e.g. https://api.example.com/* or */api/items*" },
                "action": { "type": "string", "enum": ["fulfill", "abort", "continue"] },
                "status": { "type": "integer", "minimum": 100, "maximum": 599, "description": "fulfill only, default 200" },
                "headers": { "type": "object", "description": "fulfill only: response headers as name->value" },
                "content_type": { "type": "string", "description": "fulfill only: shortcut for the Content-Type header" },
                "body": { "type": "string", "description": "fulfill only: response body (UTF-8, max 256KiB)" },
                "error_reason": { "type": "string", "description": "abort only: CDP Fetch.ErrorReason, e.g. Aborted (default), ConnectionRefused, NameNotResolved" }
            }), &["session_id", "pattern", "action"]),
        },
        ToolDef {
            name: "browser_list_route_rules",
            description: "List this session's routing rules in match order (NETWORK permission). Fulfilled bodies are not echoed, only their size; sensitive header values are redacted.",
            input_schema: obj(json!({ "session_id": session_id_prop() }), &["session_id"]),
        },
        ToolDef {
            name: "browser_clear_route_rules",
            description: "Remove routing rules (NETWORK permission): one rule when rule_id is given, otherwise all of the session's rules.",
            input_schema: obj(json!({ "session_id": session_id_prop(), "rule_id": { "type": "integer" } }), &["session_id"]),
        },
        ToolDef {
            name: "browser_import_har",
            description: "Import a HAR 1.1/1.2 document as exact-URL fulfill route rules (NETWORK permission). Only GET responses with UTF-8 text bodies (plain or base64 content) become rules; non-GET, duplicate, body-less, non-UTF8, userinfo-bearing and already-shadowed entries are skipped with counted reasons. Sensitive/framing response headers (Set-Cookie, Authorization, token-like, Content-Length/Encoding) are dropped, never stored; rule listing shows body size only. Options: url_pattern (anchored glob filter), not_found fallback (default; unmatched requests proceed under SSRF policy) or abort (append an abort rule for url_pattern, or *). Whole document validated before any rule is added; caps 1000 entries, 8MiB document, 4MiB total bodies, 64 rules/session. Returns counts and rule ids only — no URLs, headers or bodies.",
            input_schema: obj(json!({
                "session_id": session_id_prop(),
                "har": { "type": "object", "description": "HAR document {log: {version, entries}}" },
                "url_pattern": { "type": "string", "description": "Anchored URL glob filter; only matching entries import" },
                "not_found": { "type": "string", "enum": ["fallback", "abort"], "default": "fallback" }
            }), &["session_id", "har"]),
        },
        ToolDef {
            name: "browser_get_page_errors",
            description: "Page errors captured so far: uncaught exceptions and Log-domain errors (level, message, source, line, column), bounded ring, messages truncated and credential-bearing URLs redacted. Pass clear=true to empty after reading.",
            input_schema: obj(json!({ "session_id": session_id_prop(), "clear": { "type": "boolean" } }), &["session_id"]),
        },
        ToolDef {
            name: "browser_get_console_logs",
            description: "Console messages from the bounded per-tab ring (500 entries, oldest dropped and counted). Entries: seq, normalized level (log|info|warning|error|debug), original type, bounded text with credential-bearing URLs scrubbed, redacted source/line/column, timestamp. Filter by level, page forward with since_seq, limit 1..500 (default 100, most recent matches), clear=true empties after reading. Returns {logs, dropped, total, next_seq}. Page exceptions are in browser_get_page_errors.",
            input_schema: obj(json!({ "session_id": session_id_prop(), "level": { "type": "string", "enum": ["log", "info", "warning", "error", "debug"] }, "limit": { "type": "integer", "minimum": 1, "maximum": 500 }, "since_seq": { "type": "integer", "minimum": 0 }, "clear": { "type": "boolean" } }), &["session_id"]),
        },
        ToolDef {
            name: "browser_download",
            description: "Click a download link and wait for the file. Requires DOWNLOAD permission and an allowed download policy.",
            input_schema: obj(json!({ "session_id": session_id_prop(), "locator": locator_schema() }), &["session_id", "locator"]),
        },
        ToolDef {
            name: "browser_wait_for_selector",
            description: "Wait for a CSS selector to reach a state: visible, hidden (includes absent), attached or detached. Timeout error names the last observed state.",
            input_schema: obj(json!({ "session_id": session_id_prop(), "selector": { "type": "string" }, "state": { "type": "string", "enum": ["visible", "hidden", "attached", "detached"], "default": "visible" }, "timeout_ms": { "type": "integer", "minimum": 1, "maximum": 120000, "description": "Bounded wait timeout (default: session action timeout)" } }), &["session_id", "selector"]),
        },
        ToolDef {
            name: "browser_wait_for_text",
            description: "Wait for visible text to appear (substring, case-insensitive unless case_sensitive), optionally scoped to a CSS selector.",
            input_schema: obj(json!({ "session_id": session_id_prop(), "text": { "type": "string" }, "selector": { "type": "string" }, "case_sensitive": { "type": "boolean" }, "timeout_ms": { "type": "integer", "minimum": 1, "maximum": 120000, "description": "Bounded wait timeout (default: session action timeout)" } }), &["session_id", "text"]),
        },
        ToolDef {
            name: "browser_wait_for_url",
            description: "Wait for the URL to match a substring, or a *-glob over the whole URL when the pattern contains *.",
            input_schema: obj(json!({ "session_id": session_id_prop(), "pattern": { "type": "string" }, "timeout_ms": { "type": "integer", "minimum": 1, "maximum": 120000, "description": "Bounded wait timeout (default: session action timeout)" } }), &["session_id", "pattern"]),
        },
        ToolDef {
            name: "browser_wait_for_load_state",
            description: "Wait for domcontentloaded, load, or networkidle (no in-flight requests for 500ms).",
            input_schema: obj(json!({ "session_id": session_id_prop(), "state": { "type": "string", "enum": ["domcontentloaded", "load", "networkidle"], "default": "load" }, "timeout_ms": { "type": "integer", "minimum": 1, "maximum": 120000, "description": "Bounded wait timeout (default: session action timeout)" } }), &["session_id"]),
        },
        ToolDef {
            name: "browser_set_dialog_policy",
            description: "Set how JavaScript dialogs (alert/confirm/prompt/beforeunload) are answered for the session: accept or dismiss (default). Dialogs are always answered immediately, never left to freeze the page. prompt_text is returned for an accepted prompt and is never logged or echoed back; omitting it clears any previous prompt_text.",
            input_schema: obj(json!({ "session_id": session_id_prop(), "policy": { "type": "string", "enum": ["accept", "dismiss"] }, "prompt_text": { "type": "string" } }), &["session_id", "policy"]),
        },
        ToolDef {
            name: "browser_get_dialogs",
            description: "Recent JavaScript dialogs in the session (type, truncated message, redacted url, action taken) and the current dialog policy.",
            input_schema: obj(json!({ "session_id": session_id_prop() }), &["session_id"]),
        },
        ToolDef {
            name: "browser_list_downloads",
            description: "Downloads in the session's download directory: filename, bytes, state (completed/in_progress). Filenames only, never paths. Requires DOWNLOAD permission.",
            input_schema: obj(json!({ "session_id": session_id_prop() }), &["session_id"]),
        },
        ToolDef {
            name: "browser_list_popups",
            description: "Popup tabs the page opened (target=_blank/window.open): seq, target_id, opener_tab_id, redacted url, state (pending/adopted/auto_closed/closed_limit/closed), tab_id once adopted. Popups are Fetch-SSRF-intercepted before their first navigation and adopted as tabs (not auto-focused; switch with browser_focus_tab) under the allow policy.",
            input_schema: obj(json!({ "session_id": session_id_prop() }), &["session_id"]),
        },
        ToolDef {
            name: "browser_wait_for_popup",
            description: "Wait for the next popup tab and adopt it. since_seq: only popups after this seq (from browser_list_popups); url_pattern substring or *-glob over the redacted URL.",
            input_schema: obj(json!({ "session_id": session_id_prop(), "since_seq": { "type": "integer", "minimum": 0 }, "url_pattern": { "type": "string" }, "timeout_ms": { "type": "integer", "minimum": 1, "maximum": 120000 } }), &["session_id"]),
        },
        ToolDef {
            name: "browser_set_popup_policy",
            description: "Popup policy: allow (default; adopt as tab, bounded) or auto_close (close page-opened popups immediately; session-created tabs unaffected).",
            input_schema: obj(json!({ "session_id": session_id_prop(), "policy": { "type": "string", "enum": ["allow", "auto_close"] } }), &["session_id", "policy"]),
        },
        ToolDef {
            name: "browser_set_permission",
            description: "Grant/deny/prompt a browser permission for an origin (default active page origin): geolocation, notifications, camera, microphone, clipboard-read/write, or a CDP PermissionType name. Requires ADMIN permission.",
            input_schema: obj(json!({ "session_id": session_id_prop(), "permission": { "type": "string" }, "setting": { "type": "string", "enum": ["granted", "denied", "prompt"] }, "origin": { "type": "string" } }), &["session_id", "permission", "setting"]),
        },
        ToolDef {
            name: "browser_list_permissions",
            description: "Browser permissions this session has set via browser_set_permission (including the emulation geolocation grant).",
            input_schema: obj(json!({ "session_id": session_id_prop() }), &["session_id"]),
        },
        ToolDef {
            name: "browser_reset_permissions",
            description: "Reset all DevTools-set browser permissions in the session (emulation geolocation grant is re-applied if emulation is active). Requires ADMIN permission.",
            input_schema: obj(json!({ "session_id": session_id_prop() }), &["session_id"]),
        },
        ToolDef {
            name: "browser_clipboard_write",
            description: "Write text to the page clipboard (INTERACT; max 256KiB). Grants clipboard-write for the active origin (visible in browser_list_permissions). The text is never logged, traced (length only) or recorded for replay.",
            input_schema: obj(json!({ "session_id": session_id_prop(), "text": { "type": "string", "maxLength": 262144 } }), &["session_id", "text"]),
        },
        ToolDef {
            name: "browser_clipboard_read",
            description: "Read the page clipboard as text (ADMIN: it may hold passwords/tokens copied outside the browser). Grants clipboard-read for the active origin. Returns at most 256KiB with chars/truncated; content is never logged or traced (length only).",
            input_schema: obj(json!({ "session_id": session_id_prop() }), &["session_id"]),
        },
        ToolDef {
            name: "browser_tab_events",
            description: "Bounded tab lifecycle event log: tab_opened/tab_closed/tab_navigated/tab_crashed/popup_opened/popup_auto_closed/popup_closed_limit with tab ids and redacted urls.",
            input_schema: obj(json!({ "session_id": session_id_prop() }), &["session_id"]),
        },
        ToolDef {
            name: "browser_set_emulation",
            description: "Set test-emulation overrides on the session (viewport/device, locale, timezone, geolocation, user agent) for testing your own sites at other sizes/locales. Partial updates merge and new tabs inherit; {clear:true} resets. Not anti-detection tooling.",
            input_schema: obj(json!({ "session_id": session_id_prop(), "emulation": emulation_schema() }), &["session_id", "emulation"]),
        },
        ToolDef {
            name: "browser_get_emulation",
            description: "Current test-emulation state for the session (viewport/locale/timezone/geolocation/user agent overrides).",
            input_schema: obj(json!({ "session_id": session_id_prop() }), &["session_id"]),
        },
        ToolDef {
            name: "browser_get_cookies",
            description: "List the session's cookies (all, or only for the given urls). Cookie values are credentials — handle accordingly. Requires NETWORK permission.",
            input_schema: obj(json!({ "session_id": session_id_prop(), "urls": { "type": "array", "items": { "type": "string" }, "maxItems": 20 } }), &["session_id"]),
        },
        ToolDef {
            name: "browser_set_cookie",
            description: "Set one cookie in the session. Without url/domain the active page's URL is used. Requires NETWORK permission.",
            input_schema: obj(json!({ "session_id": session_id_prop(), "cookie": cookie_schema() }), &["session_id", "cookie"]),
        },
        ToolDef {
            name: "browser_delete_cookies",
            description: "Delete cookies matching name (optionally scoped by url/domain/path). Requires NETWORK permission.",
            input_schema: obj(json!({ "session_id": session_id_prop(), "name": { "type": "string" }, "url": { "type": "string" }, "domain": { "type": "string" }, "path": { "type": "string" } }), &["session_id", "name"]),
        },
        ToolDef {
            name: "browser_clear_storage",
            description: "Clear cookies and local/session storage for the active page's origin only. Requires NETWORK permission.",
            input_schema: obj(json!({ "session_id": session_id_prop() }), &["session_id"]),
        },
        ToolDef {
            name: "browser_get_usage",
            description: "Per-session usage counters: actions by type, errors, returned snapshot/compact/screenshot/pdf bytes, network requests/bytes, duration, tabs, and the session quota. Counts and sizes only, never content. Never quota-blocked.",
            input_schema: obj(json!({ "session_id": session_id_prop() }), &["session_id"]),
        },
        ToolDef {
            name: "browser_request_human",
            description: "Pause and ask a human to take over this session (captcha, login, 2FA, other): the session enters awaiting_human, the operator drives the page in the authenticated viewer (serve process, or MCP started with --viewer-addr) and marks done. Then call browser_wait_for_human. The agent cannot complete its own request. timeout_ms 1..=1800000 (default 300000); message at most 500 chars, shown to the human.",
            input_schema: obj(json!({ "session_id": session_id_prop(), "reason": { "type": "string", "enum": ["captcha", "login", "2fa", "other"] }, "message": { "type": "string", "maxLength": 500 }, "timeout_ms": { "type": "integer", "minimum": 1, "maximum": 1800000 } }), &["session_id", "reason"]),
        },
        ToolDef {
            name: "browser_wait_for_human",
            description: "Block until the human marks the takeover done/cancelled or the request times out. Optional timeout_ms bounds this wait only (returns still-awaiting state so you can poll in slices); omitted waits for the request's own deadline.",
            input_schema: obj(json!({ "session_id": session_id_prop(), "timeout_ms": { "type": "integer", "minimum": 1, "maximum": 1800000 } }), &["session_id"]),
        },
        ToolDef {
            name: "browser_get_takeover",
            description: "Current human-takeover state plus bounded audit trail (who/when/reason/outcome/input-event count; never input content).",
            input_schema: obj(json!({ "session_id": session_id_prop() }), &["session_id"]),
        },

        ToolDef {
            name: "browser_start_watch",
            description: "Watch a locator/text/url condition on a tab in the background (poll interval_ms 250..=60000, ttl_seconds 10..=86400, max 16 active per session). Baseline is captured at start; changes become events (hashes + state, bounded text only with include_text=true) readable via browser_list_watches / browser_wait_for_change. Optional webhook_url POSTs each event HMAC-SHA256 signed (X-JX-Signature) — only to operator-allowlisted hosts (config watch.webhook_allowed_hosts); private destinations need an exact allowlist entry. Requires NETWORK permission.",
            input_schema: obj(json!({ "session_id": session_id_prop(), "kind": { "type": "string", "enum": ["locator", "text", "url"] }, "locator": locator_schema(), "selector": { "type": "string" }, "text": { "type": "string" }, "url_pattern": { "type": "string" }, "interval_ms": { "type": "integer", "minimum": 250, "maximum": 60000 }, "ttl_seconds": { "type": "integer", "minimum": 10, "maximum": 86400 }, "webhook_url": { "type": "string" }, "include_text": { "type": "boolean" }, "tab_id": { "type": "string" } }), &["session_id", "kind"]),
        },
        ToolDef {
            name: "browser_list_watches",
            description: "List the session's page-change watches with state, baseline/last hashes, retained change events, and webhook delivery counters (host only, never the URL or secret).",
            input_schema: obj(json!({ "session_id": session_id_prop() }), &["session_id"]),
        },
        ToolDef {
            name: "browser_wait_for_change",
            description: "Block until a watch records a change event with seq > since_seq (default 0), the watch ends (expired/error/stopped), or timeout_ms (default 30000, max 120000) expires. Returns events and timed_out flag; poll in slices with since_seq = next_seq - 1.",
            input_schema: obj(json!({ "session_id": session_id_prop(), "watch_id": { "type": "string" }, "since_seq": { "type": "integer", "minimum": 0 }, "timeout_ms": { "type": "integer", "minimum": 1, "maximum": 120000 } }), &["session_id", "watch_id"]),
        },
        ToolDef {
            name: "browser_stop_watch",
            description: "Stop a page-change watch. Its recorded events stay readable via browser_list_watches. Requires NETWORK permission.",
            input_schema: obj(json!({ "session_id": session_id_prop(), "watch_id": { "type": "string" } }), &["session_id", "watch_id"]),
        },
        ToolDef {
            name: "browser_get_status",
            description: "Status of one session (or all sessions when session_id is omitted).",
            input_schema: obj(json!({ "session_id": session_id_prop() }), &[]),
        },
    ]
}

/// One extraction field; `fields` nests the same shape (server
/// validates depth/count caps; the schema describes two levels).
fn extract_field_schema() -> Value {
    let leaf = json!({
        "type": "object",
        "properties": {
            "name": { "type": "string" },
            "css": { "type": "string", "description": "CSS shorthand for locator {css}" },
            "locator": locator_schema(),
            "type": { "type": "string", "enum": ["text","number","bool","url","attr","html","table","object","list"] },
            "item_type": { "type": "string", "enum": ["text","number","bool","url","attr","html","table"], "description": "Scalar item type for type list without fields" },
            "attr": { "type": "string", "description": "Attribute name for type/item_type attr" },
            "required": { "type": "boolean" },
            "multiple": { "type": "boolean", "description": "Collect every match as a list of scalars" },
            "max_items": { "type": "integer", "minimum": 1, "maximum": 1000 },
            "fields": { "type": "array", "items": { "type": "object" } }
        },
        "required": ["name"],
        "additionalProperties": false
    });
    leaf
}

fn locator_schema() -> Value {
    json!({
        "type": "object",
        "description": "Element locator: set at least one strategy field. Multiple fields are tried in a fixed fallback order, except role+accessible_name (or role+text) which match together. Strict: >1 visible match is an ambiguous_locator error unless nth picks one. exact=true makes text/accessible_name/label/placeholder whole-string case-sensitive (default case-insensitive substring).",
        "properties": {
            "css": { "type": "string" },
            "xpath": { "type": "string" },
            "text": { "type": "string" },
            "role": { "type": "string" },
            "accessible_name": { "type": "string" },
            "label": { "type": "string" },
            "placeholder": { "type": "string" },
            "test_id": { "type": "string" },
            "ref": { "type": "string" },
            "exact": { "type": "boolean" },
            "nth": { "type": "integer", "minimum": 0, "maximum": 10000 },
            "coordinates": { "type": "array", "items": { "type": "number" }, "minItems": 2, "maxItems": 2 }
        },
        "additionalProperties": false
    })
}

/// Test-emulation object schema (viewport/locale/timezone/
/// geolocation/user agent), shared by browser_launch and
/// browser_set_emulation. For testing your own sites at other
/// viewports/locales — not anti-detection.
fn emulation_schema() -> Value {
    json!({
        "type": "object",
        "description": "Test emulation overrides: viewport, locale, timezone, geolocation, user_agent. Partial updates merge; {clear:true} resets all.",
        "properties": {
            "viewport": {
                "type": "object",
                "properties": {
                    "width": { "type": "integer", "minimum": 100, "maximum": 8192 },
                    "height": { "type": "integer", "minimum": 100, "maximum": 8192 },
                    "device_scale_factor": { "type": "number", "minimum": 0.1, "maximum": 5 },
                    "mobile": { "type": "boolean" },
                    "touch": { "type": "boolean" }
                },
                "required": ["width", "height"],
                "additionalProperties": false
            },
            "locale": { "type": "string", "description": "BCP 47 tag, e.g. de-DE" },
            "timezone": { "type": "string", "description": "IANA name, e.g. Europe/Berlin or UTC" },
            "geolocation": {
                "type": "object",
                "properties": {
                    "latitude": { "type": "number", "minimum": -90, "maximum": 90 },
                    "longitude": { "type": "number", "minimum": -180, "maximum": 180 },
                    "accuracy": { "type": "number", "minimum": 0, "maximum": 100000 }
                },
                "required": ["latitude", "longitude"],
                "additionalProperties": false
            },
            "user_agent": { "type": "string", "maxLength": 512 },
            "clear": { "type": "boolean", "description": "Reset all overrides (cannot combine with other fields)" }
        },
        "additionalProperties": false
    })
}

/// Playwright storageState shape. The server validates strictly
/// (exact fields, caps, canonical origins); the schema describes the
/// document for clients.
fn storage_state_schema() -> Value {
    json!({
        "type": "object",
        "description": "Playwright storageState JSON: cookies + per-origin localStorage. A credential. sessionStorage/indexedDB are rejected. Mutually exclusive with profile at launch.",
        "properties": {
            "cookies": {
                "type": "array", "maxItems": 2000,
                "items": {
                    "type": "object",
                    "properties": {
                        "name": { "type": "string" },
                        "value": { "type": "string", "maxLength": 4096 },
                        "domain": { "type": "string" },
                        "path": { "type": "string" },
                        "expires": { "type": "number", "description": "Epoch seconds, or -1 for a session cookie" },
                        "httpOnly": { "type": "boolean" },
                        "secure": { "type": "boolean" },
                        "sameSite": { "type": "string", "enum": ["Strict", "Lax", "None"] }
                    },
                    "required": ["name", "value", "domain", "path", "expires", "httpOnly", "secure", "sameSite"],
                    "additionalProperties": false
                }
            },
            "origins": {
                "type": "array", "maxItems": 128,
                "items": {
                    "type": "object",
                    "properties": {
                        "origin": { "type": "string", "description": "Canonical http(s) origin, e.g. https://example.com" },
                        "localStorage": {
                            "type": "array",
                            "items": {
                                "type": "object",
                                "properties": {
                                    "name": { "type": "string" },
                                    "value": { "type": "string" }
                                },
                                "required": ["name", "value"],
                                "additionalProperties": false
                            }
                        }
                    },
                    "required": ["origin", "localStorage"],
                    "additionalProperties": false
                }
            }
        },
        "required": ["cookies", "origins"],
        "additionalProperties": false
    })
}

fn cookie_schema() -> Value {
    json!({
        "type": "object",
        "description": "Cookie to set. Without url/domain the active page's URL is used.",
        "properties": {
            "name": { "type": "string" },
            "value": { "type": "string", "maxLength": 4096 },
            "url": { "type": "string" },
            "domain": { "type": "string" },
            "path": { "type": "string" },
            "secure": { "type": "boolean" },
            "http_only": { "type": "boolean" },
            "same_site": { "type": "string", "enum": ["Strict", "Lax", "None"] },
            "expires": { "type": "number", "description": "Epoch seconds" }
        },
        "required": ["name", "value"],
        "additionalProperties": false
    })
}

/// Handle one `tools/call` request. Returns (content blocks, is_error).
pub fn call_tool(browser: &Browser, name: &str, args: &Value) -> (Vec<Value>, bool) {
    let started = std::time::Instant::now();
    let result = call_tool_inner(browser, name, args);
    // Content-free audit: tool name + session id + outcome only.
    // Arguments (URLs, typed text, expressions) never recorded.
    {
        let (status, outcome) = match &result {
            Ok(_) => (200, "ok"),
            Err(e) if e.kind == jx_core::ErrorKind::PermissionDenied => (403, "denied"),
            Err(_) => (500, "error"),
        };
        browser.audit().record(
            "mcp",
            "operator",
            name,
            name,
            status,
            outcome,
            args.get("session_id").and_then(Value::as_str),
            None,
            started.elapsed(),
        );
    }
    // Usage accounting: returned-payload bytes by class + errors.
    // Action counting/quota gating happens in Browser::get; this
    // wrapper only knows the outcome and payload size. Sizes only.
    if let Some(id) = args
        .get("session_id")
        .and_then(Value::as_str)
        .and_then(jx_core::SessionId::parse)
    {
        match &result {
            Ok(content) => {
                let (kind, bytes) = returned_bytes(name, content);
                browser.record_result(&id, kind, bytes, false);
            }
            Err(e) => {
                // Quota refusals already counted as errors at the
                // gate; status/usage/close are exempt from counting.
                let exempt = matches!(
                    name,
                    "browser_get_status" | "browser_get_usage" | "browser_close"
                ) || e.to_string().contains("quota reached");
                if !exempt {
                    browser.record_result(&id, None, 0, true);
                }
            }
        }
    }
    match result {
        Ok(content) => (content, false),
        Err(e) => (vec![json!({ "type": "text", "text": e.to_string() })], true),
    }
}

/// Classify a tool result's payload for accounting: (class, bytes).
/// Snapshot/compact measure the rendered payload returned to the
/// caller; screenshot/pdf measure decoded binary size.
fn returned_bytes(name: &str, content: &[Value]) -> (Option<&'static str>, u64) {
    fn text_len(content: &[Value]) -> u64 {
        content
            .iter()
            .filter_map(|b| b.get("text").and_then(Value::as_str))
            .map(|t| t.len() as u64)
            .sum()
    }
    fn b64_len(data: &str) -> u64 {
        let padding = data.bytes().rev().take_while(|b| *b == b'=').count() as u64;
        (data.len() as u64 / 4 * 3).saturating_sub(padding)
    }
    match name {
        "browser_get_dom"
        | "browser_get_accessibility_tree"
        | "browser_aria_snapshot"
        | "browser_a11y_audit"
        | "browser_get_interactive_elements"
        | "browser_extract_text"
        | "browser_extract"
        | "browser_get_form_schema"
        | "browser_list_frames" => (Some("snapshot"), text_len(content)),
        "browser_get_compact_page" => (Some("compact"), text_len(content)),
        "browser_screenshot" => (
            Some("screenshot"),
            content
                .iter()
                .filter_map(|b| b.get("data").and_then(Value::as_str))
                .map(b64_len)
                .sum(),
        ),
        "browser_capture_frames" => {
            // Frame bundle JSON: sum decoded frame sizes.
            let bytes = content
                .iter()
                .filter_map(|b| b.get("text").and_then(Value::as_str))
                .filter_map(|t| serde_json::from_str::<Value>(t).ok())
                .filter_map(|v| {
                    v.get("frames").and_then(Value::as_array).map(|frames| {
                        frames
                            .iter()
                            .filter_map(|f| f.get("data").and_then(Value::as_str))
                            .map(b64_len)
                            .sum::<u64>()
                    })
                })
                .sum();
            (Some("screenshot"), bytes)
        }
        "browser_visual_diff" => {
            let bytes = content
                .iter()
                .filter_map(|b| b.get("text").and_then(Value::as_str))
                .filter_map(|t| serde_json::from_str::<Value>(t).ok())
                .filter_map(|v| {
                    v.get("diff_image_base64")
                        .and_then(Value::as_str)
                        .map(b64_len)
                })
                .sum();
            (Some("screenshot"), bytes)
        }
        "browser_pdf" => {
            let bytes = content
                .iter()
                .filter_map(|b| b.get("text").and_then(Value::as_str))
                .filter_map(|t| serde_json::from_str::<Value>(t).ok())
                .filter_map(|v| v.get("bytes").and_then(Value::as_u64))
                .sum();
            (Some("pdf"), bytes)
        }
        _ => (None, 0),
    }
}

fn require_str<'a>(args: &'a Value, key: &str) -> JxResult<&'a str> {
    args.get(key)
        .and_then(Value::as_str)
        .ok_or_else(|| jx_core::JxError::invalid_argument(format!("missing string argument {key}")))
}

fn parse_clip(args: &Value) -> JxResult<Option<BoundingBox>> {
    match args.get("clip") {
        None => Ok(None),
        Some(v) => {
            let num = |k: &str| {
                v.get(k).and_then(Value::as_f64).ok_or_else(|| {
                    jx_core::JxError::invalid_argument(format!("clip.{k} must be a number"))
                })
            };
            Ok(Some(BoundingBox {
                x: num("x")?,
                y: num("y")?,
                width: num("width")?,
                height: num("height")?,
            }))
        }
    }
}

fn parse_locator(args: &Value) -> JxResult<Locator> {
    parse_locator_key(args, "locator")
}

fn parse_locator_key(args: &Value, key: &str) -> JxResult<Locator> {
    let v = args
        .get(key)
        .ok_or_else(|| jx_core::JxError::invalid_argument(format!("missing {key}")))?;
    let s = |k: &str| v.get(k).and_then(Value::as_str).map(str::to_string);
    let coordinates = v
        .get("coordinates")
        .and_then(Value::as_array)
        .and_then(|a| Some((a.first()?.as_f64()?, a.get(1)?.as_f64()?)));
    let loc = Locator {
        css: s("css"),
        xpath: s("xpath"),
        text: s("text"),
        role: s("role"),
        accessible_name: s("accessible_name"),
        label: s("label"),
        placeholder: s("placeholder"),
        test_id: s("test_id"),
        reference: s("ref"),
        coordinates,
        exact: v.get("exact").and_then(Value::as_bool),
        nth: v.get("nth").and_then(Value::as_u64).map(|n| n as usize),
    };
    if loc.field_count() == 0 {
        return Err(jx_core::JxError::invalid_argument(
            "locator must set at least one field",
        ));
    }
    Ok(loc)
}

fn parse_files(args: &Value) -> JxResult<Vec<String>> {
    let arr = args
        .get("files")
        .and_then(Value::as_array)
        .ok_or_else(|| jx_core::JxError::invalid_argument("missing files array"))?;
    let mut files = Vec::with_capacity(arr.len());
    for item in arr {
        files.push(
            item.as_str()
                .ok_or_else(|| jx_core::JxError::invalid_argument("files entries must be strings"))?
                .to_string(),
        );
    }
    Ok(files)
}

fn text(v: impl Into<String>) -> Vec<Value> {
    vec![json!({ "type": "text", "text": v.into() })]
}

fn json_text(v: &Value) -> Vec<Value> {
    text(v.to_string())
}

fn call_tool_inner(browser: &Browser, name: &str, args: &Value) -> JxResult<Vec<Value>> {
    // browser_launch and browser_get_status (all) need no session id.
    if name == "browser_launch" {
        let owner = args
            .get("owner")
            .and_then(Value::as_str)
            .unwrap_or("mcp-agent");
        // Mode and permission apply to the spawn itself: lightweight picks
        // the headless shell, full/headed the full browser.
        let mode = args
            .get("mode")
            .and_then(Value::as_str)
            .and_then(jx_core::BrowserMode::parse)
            .unwrap_or(browser.handle.default_mode);
        let permission = args
            .get("permission")
            .and_then(Value::as_str)
            .and_then(Permission::parse)
            .unwrap_or(Permission::Interact);
        jx_api::router::validate_owner(owner)?;
        // Validate emulation before spawning so a bad override does
        // not leak a session.
        let emulation = match args.get("emulation") {
            Some(v) => Some(jx_session::emulation::EmulationOptions::from_json(v)?),
            None => None,
        };
        let profile = args.get("profile").and_then(Value::as_str);
        // Playwright storageState for the new session: validated
        // before spawning so a bad credential document never leaks a
        // session, and mutually exclusive with a named profile.
        let storage_state = args.get("storage_state");
        if profile.is_some() && storage_state.is_some() {
            return Err(jx_core::JxError::invalid_argument(
                "profile and storage_state are mutually exclusive",
            ));
        }
        if let Some(state) = storage_state {
            jx_session::compat::validate_storage_state(state)?;
        }
        let handle = if args.get("isolation").and_then(Value::as_str) == Some("context") {
            browser.new_session_context(owner, mode, permission, profile, &[], 0)?
        } else {
            browser.new_session_profile(owner, mode, permission, profile)?
        };
        if let Some(state) = storage_state {
            if let Err(e) = browser.import_storage_state_into(&handle, state) {
                let id = handle.lock().unwrap_or_else(|e| e.into_inner()).id.clone();
                let _ = browser.close_session(&id, Duration::from_secs(5));
                return Err(e);
            }
        }
        if let Some(emulation) = &emulation {
            let applied = {
                let mut session = handle.lock().unwrap_or_else(|e| e.into_inner());
                session.set_emulation(emulation)
            };
            if let Err(e) = applied {
                let id = handle.lock().unwrap_or_else(|e| e.into_inner()).id.clone();
                let _ = browser.close_session(&id, Duration::from_secs(5));
                return Err(e);
            }
        }
        let session = handle.lock().unwrap_or_else(|e| e.into_inner());
        return Ok(json_text(
            &json!({ "session_id": session.id.to_string(), "mode": session.mode }),
        ));
    }
    if name == "browser_get_status" && args.get("session_id").and_then(Value::as_str).is_none() {
        let list = browser.list();
        return Ok(json_text(&serde_json::to_value(list)?));
    }

    // Checkpoint list/restore/delete need no live session: the
    // checkpoint file is the state (that is the point — resume after
    // a server restart). Owner defaults like browser_launch.
    if matches!(
        name,
        "browser_list_checkpoints" | "browser_restore_checkpoint" | "browser_delete_checkpoint"
    ) {
        let owner = args
            .get("owner")
            .and_then(Value::as_str)
            .unwrap_or("mcp-agent");
        jx_api::router::validate_owner(owner)?;
        return match name {
            "browser_list_checkpoints" => Ok(json_text(&browser.list_checkpoints(owner)?)),
            "browser_delete_checkpoint" => {
                let checkpoint_id = require_str(args, "checkpoint_id")?;
                Ok(json_text(&browser.delete_checkpoint(owner, checkpoint_id)?))
            }
            _ => {
                let checkpoint_id = require_str(args, "checkpoint_id")?;
                let mode = match args.get("mode").and_then(Value::as_str) {
                    Some(m) => Some(jx_core::BrowserMode::parse(m).ok_or_else(|| {
                        jx_core::JxError::invalid_argument(format!("unknown mode {m}"))
                    })?),
                    None => None,
                };
                let permission = args
                    .get("permission")
                    .and_then(Value::as_str)
                    .and_then(Permission::parse)
                    .unwrap_or(Permission::Interact);
                let isolation = args.get("isolation").and_then(Value::as_str);
                let (_handle, report) = browser.restore_checkpoint(
                    owner,
                    checkpoint_id,
                    mode,
                    permission,
                    isolation,
                    &[],
                    0,
                    jx_core::UsageQuota::default(),
                )?;
                Ok(json_text(&report))
            }
        };
    }

    // Baseline list/delete need no live session (files in the data
    // dir, owner-scoped like checkpoints).
    if matches!(name, "browser_list_baselines" | "browser_delete_baseline") {
        let owner = args
            .get("owner")
            .and_then(Value::as_str)
            .unwrap_or("mcp-agent");
        jx_api::router::validate_owner(owner)?;
        return match name {
            "browser_list_baselines" => Ok(json_text(&browser.list_baselines(owner)?)),
            _ => Ok(json_text(
                &browser.delete_baseline(owner, require_str(args, "name")?)?,
            )),
        };
    }

    // Operator hardening surface: no session involved. The MCP
    // caller is the local operator (stdio trust boundary); the REST
    // equivalents require operator/ADMIN credentials.
    if name == "browser_get_audit_log" {
        let limit = args
            .get("limit")
            .and_then(Value::as_u64)
            .unwrap_or(100)
            .clamp(1, 1000) as usize;
        let since = args.get("since_seq").and_then(Value::as_u64).unwrap_or(0);
        let entries = browser.audit().entries(since, limit);
        let (held, dropped, file_errors, next_seq) = browser.audit().stats();
        return Ok(json_text(&json!({
            "entries": entries,
            "held": held,
            "dropped": dropped,
            "file_errors": file_errors,
            "next_seq": next_seq,
        })));
    }
    if name == "browser_reload_config" {
        let report = browser.reload_config()?;
        return Ok(json_text(&serde_json::to_value(report)?));
    }

    let session_id_str = require_str(args, "session_id")?;
    let session_id = jx_core::SessionId::parse(session_id_str)
        .ok_or_else(|| jx_core::JxError::invalid_argument("invalid session_id"))?;
    // The MCP server acts for the session owner by default.
    let agent = args
        .get("agent")
        .and_then(Value::as_str)
        .map(str::to_string)
        .unwrap_or_else(|| browser.owner_of(&session_id).unwrap_or_default());

    match name {
        "browser_save_profile" => {
            let name = require_str(args, "name")?.to_string();
            browser.get(&session_id, &agent, Operation::ManageSession)?;
            browser.save_auth_profile(&session_id, &agent, &name)?;
            Ok(text(format!("profile {name} saved for {agent}")))
        }
        "browser_export_storage_state" => {
            // ADMIN, like saving a profile: the result restores a
            // logged-in session.
            let handle = browser.get(&session_id, &agent, Operation::ManageSession)?;
            let mut s = handle.lock().unwrap_or_else(|e| e.into_inner());
            Ok(json_text(&s.export_storage_state()?))
        }
        "browser_import_storage_state" => {
            let state = args.get("storage_state").ok_or_else(|| {
                jx_core::JxError::invalid_argument("storage_state (object) is required")
            })?;
            let handle = browser.get(&session_id, &agent, Operation::ManageCookies)?;
            let mut s = handle.lock().unwrap_or_else(|e| e.into_inner());
            Ok(json_text(&s.import_storage_state(state)?))
        }
        "browser_checkpoint_session" => {
            browser.get(&session_id, &agent, Operation::ManageSession)?;
            let name = args.get("name").and_then(Value::as_str);
            let ttl = args.get("ttl_seconds").and_then(Value::as_u64);
            Ok(json_text(&browser.create_checkpoint(
                &session_id,
                &agent,
                name,
                ttl,
            )?))
        }
        "browser_close" => {
            browser.get(&session_id, &agent, Operation::ManageSession)?;
            browser.close_session(&session_id, Duration::from_secs(5))?;
            Ok(text("closed"))
        }
        "browser_navigate" => {
            let url = require_str(args, "url")?.to_string();
            let handle = browser.get(&session_id, &agent, Operation::Navigate)?;
            let mut s = handle.lock().unwrap_or_else(|e| e.into_inner());
            let page = s.active()?;
            page.goto(&url)?;
            let (title, current) = page.title_and_url()?;
            Ok(json_text(&json!({ "url": current, "title": title })))
        }
        "browser_back" => {
            let handle = browser.get(&session_id, &agent, Operation::Navigate)?;
            let mut s = handle.lock().unwrap_or_else(|e| e.into_inner());
            let page = s.active()?;
            page.back()?;
            Ok(json_text(&json!({ "url": page.title_and_url()?.1 })))
        }
        "browser_reload" => {
            let handle = browser.get(&session_id, &agent, Operation::Navigate)?;
            let mut s = handle.lock().unwrap_or_else(|e| e.into_inner());
            let page = s.active()?;
            page.reload()?;
            Ok(json_text(&json!({ "url": page.title_and_url()?.1 })))
        }
        "browser_forward" => {
            let handle = browser.get(&session_id, &agent, Operation::Navigate)?;
            let mut s = handle.lock().unwrap_or_else(|e| e.into_inner());
            let page = s.active()?;
            page.forward()?;
            Ok(json_text(&json!({ "url": page.title_and_url()?.1 })))
        }
        "browser_new_tab" => {
            // Opening a tab is page-level browsing, not session administration.
            let handle = browser.get(&session_id, &agent, Operation::Navigate)?;
            let exe = browser.handle.binary.path.clone();
            let policy = browser.handle.policy.clone();
            let mut opts = jx_session::session::SessionOptions::new(
                agent.clone(),
                exe,
                std::env::temp_dir().join("jx-mcp-unused"),
            );
            opts.policy = policy;
            opts.headless_shell = browser.handle.headless_shell.clone();
            opts.extra_args = browser.handle.extra_args.clone();
            let mut s = handle.lock().unwrap_or_else(|e| e.into_inner());
            s.new_page(&opts)?;
            Ok(json_text(
                &json!({ "tab_id": s.pages.last().map(|p| p.id.to_string()) }),
            ))
        }
        "browser_close_tab" => {
            let tab = require_str(args, "tab_id")?.to_string();
            let handle = browser.get(&session_id, &agent, Operation::Navigate)?;
            let mut s = handle.lock().unwrap_or_else(|e| e.into_inner());
            s.close_page(&tab)?;
            Ok(text("closed"))
        }
        "browser_list_tabs" => {
            let handle = browser.get(&session_id, &agent, Operation::GetStatus)?;
            let mut s = handle.lock().unwrap_or_else(|e| e.into_inner());
            let info = s.info();
            Ok(json_text(&serde_json::to_value(info.tabs)?))
        }
        "browser_focus_tab" => {
            let tab = require_str(args, "tab_id")?.to_string();
            let handle = browser.get(&session_id, &agent, Operation::Navigate)?;
            let mut s = handle.lock().unwrap_or_else(|e| e.into_inner());
            s.sync_tabs();
            s.focus_page(&tab)?;
            Ok(json_text(&json!({ "active_tab_id": tab })))
        }
        "browser_list_frames" => {
            let handle = browser.get(&session_id, &agent, Operation::GetDom)?;
            let mut s = handle.lock().unwrap_or_else(|e| e.into_inner());
            Ok(json_text(&s.active()?.frames()?))
        }
        "browser_wait_for_frame" => {
            let frame_id = args
                .get("frame_id")
                .and_then(Value::as_str)
                .map(str::to_string);
            let pattern = args
                .get("url_pattern")
                .and_then(Value::as_str)
                .map(str::to_string);
            let timeout_ms = args.get("timeout_ms").and_then(Value::as_u64);
            let handle = browser.get(&session_id, &agent, Operation::Wait)?;
            let mut s = handle.lock().unwrap_or_else(|e| e.into_inner());
            let page = s.active()?;
            let timeout = jx_session::page::wait_timeout(timeout_ms, page.navigation_timeout)?;
            Ok(json_text(&page.wait_for_frame(
                frame_id.as_deref(),
                pattern.as_deref(),
                timeout,
            )?))
        }
        "browser_click" => {
            let loc = parse_locator(args)?;
            let frame_id = args
                .get("frame_id")
                .and_then(Value::as_str)
                .map(str::to_string);
            let handle = browser.get(&session_id, &agent, Operation::Click)?;
            let mut s = handle.lock().unwrap_or_else(|e| e.into_inner());
            let out = match &frame_id {
                Some(id) => s.active()?.click_frame(id, &loc)?,
                None => s.active()?.click(&loc)?,
            };
            Ok(json_text(
                &json!({ "clicked": out.element, "strategy": out.strategy }),
            ))
        }
        "browser_type" => {
            let loc = parse_locator(args)?;
            let txt = require_str(args, "text")?.to_string();
            let handle = browser.get(&session_id, &agent, Operation::Type)?;
            let mut s = handle.lock().unwrap_or_else(|e| e.into_inner());
            let out = s.active()?.type_text(&loc, &txt)?;
            Ok(json_text(&json!({ "element": out.element })))
        }
        "browser_fill" => {
            let loc = parse_locator(args)?;
            let txt = require_str(args, "text")?.to_string();
            let frame_id = args
                .get("frame_id")
                .and_then(Value::as_str)
                .map(str::to_string);
            let handle = browser.get(&session_id, &agent, Operation::Fill)?;
            let mut s = handle.lock().unwrap_or_else(|e| e.into_inner());
            let out = match &frame_id {
                Some(id) => s.active()?.fill_frame(id, &loc, &txt)?,
                None => s.active()?.fill(&loc, &txt)?,
            };
            Ok(json_text(&json!({ "element": out.element })))
        }
        "browser_scroll" => {
            let selector = args
                .get("selector")
                .and_then(Value::as_str)
                .map(str::to_string);
            let dx = args.get("dx").and_then(Value::as_f64).unwrap_or(0.0);
            let dy = args.get("dy").and_then(Value::as_f64).unwrap_or(0.0);
            let handle = browser.get(&session_id, &agent, Operation::Scroll)?;
            let mut s = handle.lock().unwrap_or_else(|e| e.into_inner());
            s.active()?.scroll(selector.as_deref(), dx, dy)?;
            Ok(text("scrolled"))
        }
        "browser_press_key" => {
            let key = require_str(args, "key")?.to_string();
            let handle = browser.get(&session_id, &agent, Operation::Press)?;
            let mut s = handle.lock().unwrap_or_else(|e| e.into_inner());
            s.active()?.press(&key)?;
            Ok(text("pressed"))
        }
        "browser_hover" => {
            let loc = parse_locator(args)?;
            let handle = browser.get(&session_id, &agent, Operation::Hover)?;
            let mut s = handle.lock().unwrap_or_else(|e| e.into_inner());
            let out = s.active()?.hover(&loc)?;
            Ok(json_text(&json!({ "element": out.element })))
        }
        "browser_double_click" => {
            let loc = parse_locator(args)?;
            let handle = browser.get(&session_id, &agent, Operation::Click)?;
            let mut s = handle.lock().unwrap_or_else(|e| e.into_inner());
            let out = s.active()?.double_click(&loc)?;
            Ok(json_text(
                &json!({ "element": out.element, "strategy": out.strategy }),
            ))
        }
        "browser_select_option" => {
            let loc = parse_locator(args)?;
            let value = require_str(args, "value")?.to_string();
            let handle = browser.get(&session_id, &agent, Operation::SelectOption)?;
            let mut s = handle.lock().unwrap_or_else(|e| e.into_inner());
            let out = s.active()?.select_option(&loc, &value)?;
            Ok(json_text(
                &json!({ "element": out.element, "strategy": out.strategy }),
            ))
        }
        "browser_check" => {
            let loc = parse_locator(args)?;
            let handle = browser.get(&session_id, &agent, Operation::Check)?;
            let mut s = handle.lock().unwrap_or_else(|e| e.into_inner());
            let out = s.active()?.check(&loc)?;
            Ok(json_text(
                &json!({ "element": out.element, "strategy": out.strategy }),
            ))
        }
        "browser_uncheck" => {
            let loc = parse_locator(args)?;
            let handle = browser.get(&session_id, &agent, Operation::Check)?;
            let mut s = handle.lock().unwrap_or_else(|e| e.into_inner());
            let out = s.active()?.uncheck(&loc)?;
            Ok(json_text(
                &json!({ "element": out.element, "strategy": out.strategy }),
            ))
        }
        "browser_upload_files" => {
            let loc = parse_locator(args)?;
            let files = parse_files(args)?;
            let handle = browser.get(&session_id, &agent, Operation::UploadFile)?;
            let mut s = handle.lock().unwrap_or_else(|e| e.into_inner());
            let out = s.active()?.upload_files(&loc, &files)?;
            Ok(json_text(
                &json!({ "element": out.element, "strategy": out.strategy, "files": files.len() }),
            ))
        }
        "browser_drag_and_drop" => {
            let source = parse_locator_key(args, "source")?;
            let target = parse_locator_key(args, "target")?;
            let handle = browser.get(&session_id, &agent, Operation::DragAndDrop)?;
            let mut s = handle.lock().unwrap_or_else(|e| e.into_inner());
            let (from, to) = s.active()?.drag_and_drop(&source, &target)?;
            Ok(json_text(
                &json!({ "source": from.element, "target": to.element }),
            ))
        }
        "browser_screenshot" => {
            let opts = ScreenshotOptions {
                format: match args.get("format").and_then(Value::as_str) {
                    Some("jpeg") => ScreenshotFormat::Jpeg,
                    _ => ScreenshotFormat::Png,
                },
                quality: args.get("quality").and_then(Value::as_u64).unwrap_or(80) as u8,
                full_page: args
                    .get("full_page")
                    .and_then(Value::as_bool)
                    .unwrap_or(false),
                element: args
                    .get("element")
                    .and_then(Value::as_str)
                    .map(str::to_string),
                clip: parse_clip(args)?,
                locator: if args.get("locator").is_some() {
                    Some(parse_locator(args)?)
                } else {
                    None
                },
            };
            let handle = browser.get(&session_id, &agent, Operation::Screenshot)?;
            let mut s = handle.lock().unwrap_or_else(|e| e.into_inner());
            let (encoded, mime) = s.active()?.screenshot_base64(&opts)?;
            Ok(vec![
                json!({ "type": "image", "data": encoded, "mimeType": mime }),
            ])
        }
        "browser_capture_baseline" => {
            let name = require_str(args, "name")?.to_string();
            browser.get(&session_id, &agent, Operation::ManageBaselines)?;
            Ok(json_text(&browser.capture_baseline(
                &session_id,
                &agent,
                &name,
            )?))
        }
        "browser_visual_diff" => {
            let name = require_str(args, "name")?.to_string();
            let opts = jx_session::visual::VisualDiffOptions {
                threshold: args
                    .get("threshold")
                    .and_then(Value::as_u64)
                    .unwrap_or(jx_session::visual::DEFAULT_THRESHOLD),
                max_diff_ratio: args.get("max_diff_ratio").and_then(Value::as_f64),
                mask_selectors: args
                    .get("mask_selectors")
                    .and_then(Value::as_array)
                    .map(|a| {
                        a.iter()
                            .filter_map(Value::as_str)
                            .map(str::to_string)
                            .collect()
                    })
                    .unwrap_or_default(),
                include_diff_image: args
                    .get("include_diff_image")
                    .and_then(Value::as_bool)
                    .unwrap_or(false),
            };
            if args.get("threshold").is_some_and(|v| v.as_u64().is_none()) {
                return Err(jx_core::JxError::invalid_argument(
                    "threshold must be an integer 0..=255",
                ));
            }
            browser.get(&session_id, &agent, Operation::VisualDiff)?;
            Ok(json_text(&browser.visual_diff(
                &session_id,
                &agent,
                &name,
                &opts,
            )?))
        }
        "browser_pdf" => {
            let opts: PdfOptions = serde_json::from_value(args.clone()).map_err(|e| {
                jx_core::JxError::invalid_argument(format!("invalid pdf options: {e}"))
            })?;
            let handle = browser.get(&session_id, &agent, Operation::Pdf)?;
            let mut s = handle.lock().unwrap_or_else(|e| e.into_inner());
            let data = s.active()?.pdf_base64(&opts)?;
            let padding = data.bytes().rev().take_while(|b| *b == b'=').count();
            Ok(json_text(&json!({
                "mime_type": "application/pdf",
                "bytes": data.len() / 4 * 3 - padding,
                "data": data,
            })))
        }
        "browser_evaluate" => {
            let expression = require_str(args, "expression")?.to_string();
            let handle = browser.get(&session_id, &agent, Operation::Evaluate)?;
            let mut s = handle.lock().unwrap_or_else(|e| e.into_inner());
            let value = s.active()?.evaluate_agent(&expression)?;
            Ok(json_text(&json!({ "value": value })))
        }
        "browser_get_dom" => {
            let selector = args
                .get("selector")
                .and_then(Value::as_str)
                .map(str::to_string);
            let handle = browser.get(&session_id, &agent, Operation::GetDom)?;
            let mut s = handle.lock().unwrap_or_else(|e| e.into_inner());
            let html = s.active()?.get_dom(selector.as_deref())?;
            Ok(text(html))
        }
        "browser_get_accessibility_tree" => {
            let handle = browser.get(&session_id, &agent, Operation::GetAccessibilityTree)?;
            let mut s = handle.lock().unwrap_or_else(|e| e.into_inner());
            let tree = s.active()?.get_accessibility_tree()?;
            Ok(json_text(&tree))
        }
        "browser_aria_snapshot" => {
            let max_nodes = args
                .get("max_nodes")
                .and_then(Value::as_u64)
                .map(|n| n as usize);
            let handle = browser.get(&session_id, &agent, Operation::GetAccessibilityTree)?;
            let mut s = handle.lock().unwrap_or_else(|e| e.into_inner());
            let snap = s.active()?.aria_snapshot(max_nodes)?;
            Ok(json_text(&snap))
        }
        "browser_a11y_audit" => {
            let max_findings = args
                .get("max_findings")
                .and_then(Value::as_u64)
                .map(|n| n as usize);
            let handle = browser.get(&session_id, &agent, Operation::A11yAudit)?;
            let mut s = handle.lock().unwrap_or_else(|e| e.into_inner());
            let result = match args.get("frame_id").and_then(Value::as_str) {
                Some(id) => s.active()?.a11y_audit_frame(id, max_findings)?,
                None => s.active()?.a11y_audit(max_findings)?,
            };
            Ok(json_text(&result))
        }
        "browser_get_interactive_elements" => {
            let query = InteractiveQuery {
                element_type: args
                    .get("element_type")
                    .and_then(Value::as_str)
                    .map(ElementType::parse),
                text: args.get("text").and_then(Value::as_str).map(str::to_string),
                visible_only: args
                    .get("visible_only")
                    .and_then(Value::as_bool)
                    .unwrap_or(false),
                limit: args
                    .get("limit")
                    .and_then(Value::as_u64)
                    .map(|l| l as usize),
            };
            let frame_id = args
                .get("frame_id")
                .and_then(Value::as_str)
                .map(str::to_string);
            let handle = browser.get(&session_id, &agent, Operation::GetInteractiveElements)?;
            let mut s = handle.lock().unwrap_or_else(|e| e.into_inner());
            let elements = match &frame_id {
                Some(id) => s.active()?.get_interactive_elements_frame(id, &query)?,
                None => s.active()?.get_interactive_elements(&query)?,
            };
            Ok(json_text(&serde_json::to_value(elements)?))
        }
        "browser_get_compact_page" => {
            let opts = jx_compress::CompressOptions {
                max_elements: args
                    .get("max_elements")
                    .and_then(Value::as_u64)
                    .map(|n| n as usize)
                    .unwrap_or(200),
                include_hidden: args
                    .get("include_hidden")
                    .and_then(Value::as_bool)
                    .unwrap_or(false),
                include_hrefs: args
                    .get("include_hrefs")
                    .and_then(Value::as_bool)
                    .unwrap_or(true),
            };
            let handle = browser.get(&session_id, &agent, Operation::GetCompactPage)?;
            let mut s = handle.lock().unwrap_or_else(|e| e.into_inner());
            if args.get("since").is_some() && args.get("frame_id").is_some() {
                return Err(jx_core::JxError::invalid_argument(
                    "since diffs are main-frame only; omit frame_id or since",
                ));
            }
            if let Some(since) = args.get("since").and_then(Value::as_u64) {
                let diff = s.active()?.get_compact_diff(&opts, since)?;
                if args.get("format").and_then(Value::as_str) == Some("markdown") {
                    return Ok(text(jx_compress::diff_to_markdown(&diff)));
                }
                return Ok(text(serde_json::to_string(&diff)?));
            }
            let page = match args.get("frame_id").and_then(Value::as_str) {
                Some(id) => s.active()?.get_compact_page_frame(id, &opts)?,
                None => s.active()?.get_compact_page(&opts)?,
            };
            if args.get("format").and_then(Value::as_str) == Some("markdown") {
                Ok(text(jx_compress::to_markdown(&page)))
            } else {
                Ok(text(jx_compress::to_json(&page)))
            }
        }
        "browser_extract_text" => {
            let selector = args
                .get("selector")
                .and_then(Value::as_str)
                .map(str::to_string);
            let handle = browser.get(&session_id, &agent, Operation::GetText)?;
            let mut s = handle.lock().unwrap_or_else(|e| e.into_inner());
            let txt = match args.get("frame_id").and_then(Value::as_str) {
                Some(id) => s.active()?.text_frame(id, selector.as_deref())?,
                None => match selector {
                    Some(sel) => jx_dom::dom::get_text(&mut s.active()?.conn, Some(&sel))?,
                    None => s.active()?.text()?,
                },
            };
            Ok(text(txt))
        }
        "browser_extract_links" => {
            let handle = browser.get(&session_id, &agent, Operation::GetDom)?;
            let mut s = handle.lock().unwrap_or_else(|e| e.into_inner());
            let links = s.active()?.get_links()?;
            Ok(json_text(&serde_json::to_value(links)?))
        }
        "browser_extract_tables" => {
            let handle = browser.get(&session_id, &agent, Operation::GetDom)?;
            let mut s = handle.lock().unwrap_or_else(|e| e.into_inner());
            let v = s.active()?.evaluate(&format!(
                "(() => {{ {} return deepQueryAll('table').map(t => Array.from(t.rows).map(r => Array.from(r.cells).map(c => deepText(c, 2000)))); }})()",
                jx_dom::dom::DEEP_JS
            ))?;
            Ok(json_text(&v))
        }
        "browser_extract" => {
            let fields = args
                .get("fields")
                .cloned()
                .ok_or_else(|| jx_core::JxError::invalid_argument("missing fields array"))?;
            let handle = browser.get(&session_id, &agent, Operation::Extract)?;
            let mut s = handle.lock().unwrap_or_else(|e| e.into_inner());
            let result = match args.get("frame_id").and_then(Value::as_str) {
                Some(id) => s.active()?.extract_frame(id, &fields)?,
                None => s.active()?.extract(&fields)?,
            };
            Ok(json_text(&result))
        }
        "browser_get_form_schema" => {
            let handle = browser.get(&session_id, &agent, Operation::GetFormSchema)?;
            let mut s = handle.lock().unwrap_or_else(|e| e.into_inner());
            let result = match args.get("frame_id").and_then(Value::as_str) {
                Some(id) => s.active()?.form_schema_frame(id)?,
                None => s.active()?.form_schema()?,
            };
            Ok(json_text(&result))
        }
        "browser_fill_form" => {
            let values = args
                .get("values")
                .cloned()
                .ok_or_else(|| jx_core::JxError::invalid_argument("missing values object"))?;
            jx_session::form::validate_values(&values)?;
            // File fields need DOWNLOAD on top; absence is not an
            // error unless a file field is actually targeted (the
            // fill refuses those in prevalidation).
            let allow_upload = browser
                .get(&session_id, &agent, Operation::UploadFile)
                .is_ok();
            let opts = jx_session::form::FillFormOptions {
                dry_run: args
                    .get("dry_run")
                    .and_then(Value::as_bool)
                    .unwrap_or(false),
                submit: args.get("submit").and_then(Value::as_bool).unwrap_or(false),
                form_index: args
                    .get("form_index")
                    .and_then(Value::as_u64)
                    .map(|i| i as usize),
                allow_upload,
            };
            let handle = browser.get(&session_id, &agent, Operation::FillForm)?;
            let mut s = handle.lock().unwrap_or_else(|e| e.into_inner());
            let result = match args.get("frame_id").and_then(Value::as_str) {
                Some(id) => s.active()?.fill_form_frame(id, &values, &opts)?,
                None => s.active()?.fill_form(&values, &opts)?,
            };
            Ok(json_text(&result))
        }
        "browser_get_network_logs" => {
            let clear = args.get("clear").and_then(Value::as_bool).unwrap_or(false);
            let handle = browser.get(&session_id, &agent, Operation::GetNetworkLogs)?;
            let mut s = handle.lock().unwrap_or_else(|e| e.into_inner());
            let events = s.active()?.network_events();
            if clear {
                s.active()?.clear_network_log();
            }
            Ok(json_text(&serde_json::to_value(events)?))
        }
        "browser_set_body_capture" => {
            // Bodies can carry secrets the page received, so toggling
            // capture sits at NETWORK like reading the logs themselves.
            let enabled = args
                .get("enabled")
                .and_then(Value::as_bool)
                .ok_or_else(|| {
                    jx_core::JxError::invalid_argument("enabled (boolean) is required")
                })?;
            let max_body_bytes = match args.get("max_body_bytes") {
                None => None,
                Some(v) => Some(
                    v.as_u64()
                        .filter(|n| (1..=262_144).contains(n))
                        .ok_or_else(|| {
                            jx_core::JxError::invalid_argument("max_body_bytes must be 1..=262144")
                        })? as usize,
                ),
            };
            let handle = browser.get(&session_id, &agent, Operation::GetNetworkLogs)?;
            let mut s = handle.lock().unwrap_or_else(|e| e.into_inner());
            let state = s.set_body_capture(enabled, max_body_bytes)?;
            Ok(json_text(&state))
        }
        "browser_get_har" => {
            let handle = browser.get(&session_id, &agent, Operation::GetNetworkLogs)?;
            let mut s = handle.lock().unwrap_or_else(|e| e.into_inner());
            Ok(json_text(&s.active()?.har()))
        }
        "browser_get_trace" => {
            let handle = browser.get(&session_id, &agent, Operation::GetNetworkLogs)?;
            let mut s = handle.lock().unwrap_or_else(|e| e.into_inner());
            Ok(json_text(&s.active()?.trace_bundle()?))
        }
        "browser_export_recording" => {
            let handle = browser.get(&session_id, &agent, Operation::ExportRecording)?;
            let mut s = handle.lock().unwrap_or_else(|e| e.into_inner());
            Ok(json_text(&s.active()?.recording_export()))
        }
        "browser_replay" => {
            let steps = args
                .get("steps")
                .cloned()
                .ok_or_else(|| jx_core::JxError::invalid_argument("steps (array) is required"))?;
            let substitutions = args.get("substitutions").cloned().unwrap_or(json!({}));
            let stop_on_error = args
                .get("stop_on_error")
                .and_then(Value::as_bool)
                .unwrap_or(true);
            // Upload steps expose local files to the page, exactly
            // like a live upload: DOWNLOAD permission on top of Replay.
            let has_upload = steps
                .as_array()
                .map(|a| {
                    a.iter()
                        .any(|st| st.get("action").and_then(Value::as_str) == Some("upload_files"))
                })
                .unwrap_or(false);
            if has_upload {
                browser.get(&session_id, &agent, Operation::UploadFile)?;
            }
            let handle = browser.get(&session_id, &agent, Operation::Replay)?;
            let mut s = handle.lock().unwrap_or_else(|e| e.into_inner());
            let page = s.active()?;
            let timeout = jx_session::page::wait_timeout(
                args.get("step_timeout_ms").and_then(Value::as_u64),
                page.action_timeout,
            )?;
            Ok(json_text(&page.replay(
                &steps,
                &substitutions,
                timeout,
                stop_on_error,
            )?))
        }
        "browser_capture_frames" => {
            let handle = browser.get(&session_id, &agent, Operation::Screenshot)?;
            let mut s = handle.lock().unwrap_or_else(|e| e.into_inner());
            let bundle = s.active()?.capture_frame_bundle(
                args.get("duration_ms")
                    .and_then(Value::as_u64)
                    .unwrap_or(3000),
                args.get("max_frames").and_then(Value::as_u64).unwrap_or(60) as usize,
                args.get("quality").and_then(Value::as_u64).unwrap_or(70) as u8,
                args.get("max_width")
                    .and_then(Value::as_u64)
                    .unwrap_or(1280) as u32,
                args.get("max_height")
                    .and_then(Value::as_u64)
                    .unwrap_or(720) as u32,
            )?;
            Ok(json_text(&bundle))
        }
        "browser_add_route_rule" => {
            // Routing can fabricate responses and abort requests, so it
            // sits at NETWORK (InterceptNetwork). It is not ADMIN: unlike
            // raw CDP it cannot bypass the SSRF policy — continue rules
            // are still policy-checked per request.
            let (pattern, action) = jx_network::parse_rule_json(args)?;
            let handle = browser.get(&session_id, &agent, Operation::InterceptNetwork)?;
            let s = handle.lock().unwrap_or_else(|e| e.into_inner());
            let id = s.routes.add(&pattern, action)?;
            let rule = s
                .routes
                .list()
                .into_iter()
                .find(|r| r.id == id)
                .map(|r| r.to_json());
            Ok(json_text(&json!({ "rule": rule })))
        }
        "browser_list_route_rules" => {
            let handle = browser.get(&session_id, &agent, Operation::InterceptNetwork)?;
            let s = handle.lock().unwrap_or_else(|e| e.into_inner());
            let rules: Vec<Value> = s.routes.list().iter().map(|r| r.to_json()).collect();
            Ok(json_text(&json!({ "rules": rules })))
        }
        "browser_clear_route_rules" => {
            let handle = browser.get(&session_id, &agent, Operation::InterceptNetwork)?;
            let s = handle.lock().unwrap_or_else(|e| e.into_inner());
            match args.get("rule_id").and_then(Value::as_u64) {
                Some(id) => Ok(json_text(
                    &json!({ "removed": s.routes.remove(id), "rule_id": id }),
                )),
                None => Ok(json_text(&json!({ "removed": s.routes.clear() }))),
            }
        }
        "browser_import_har" => {
            let har = args
                .get("har")
                .ok_or_else(|| jx_core::JxError::invalid_argument("har (object) is required"))?;
            let mut options = json!({});
            if let Some(pattern) = args.get("url_pattern") {
                options["url_pattern"] = pattern.clone();
            }
            if let Some(not_found) = args.get("not_found") {
                options["not_found"] = not_found.clone();
            }
            let handle = browser.get(&session_id, &agent, Operation::InterceptNetwork)?;
            let mut s = handle.lock().unwrap_or_else(|e| e.into_inner());
            Ok(json_text(&s.import_har(har, &options)?))
        }
        "browser_get_page_errors" => {
            let clear = args.get("clear").and_then(Value::as_bool).unwrap_or(false);
            let handle = browser.get(&session_id, &agent, Operation::GetDom)?;
            let mut s = handle.lock().unwrap_or_else(|e| e.into_inner());
            let page = s.active()?;
            let errors = page.page_errors();
            let dropped = page.page_errors_dropped();
            if clear {
                page.clear_page_errors();
            }
            Ok(json_text(&json!({ "errors": errors, "dropped": dropped })))
        }
        "browser_get_console_logs" => {
            let level = args
                .get("level")
                .and_then(Value::as_str)
                .map(str::to_string);
            let limit = args
                .get("limit")
                .and_then(Value::as_u64)
                .map(|n| n as usize);
            let since_seq = args.get("since_seq").and_then(Value::as_u64);
            let clear = args.get("clear").and_then(Value::as_bool).unwrap_or(false);
            let handle = browser.get(&session_id, &agent, Operation::GetConsoleLogs)?;
            let mut s = handle.lock().unwrap_or_else(|e| e.into_inner());
            let logs = s
                .active()?
                .console_query(level.as_deref(), limit, since_seq, clear)?;
            Ok(json_text(&logs))
        }
        "browser_download" => {
            let loc = parse_locator(args)?;
            let handle = browser.get(&session_id, &agent, Operation::Download)?;
            // Per-session directory, snapshotted BEFORE the click (a fast
            // download must not be missed, and another session's file must
            // never be attributed to this call). Downloads are denied at
            // the browser level by default; enable for this call only.
            let dir = {
                let mut s = handle.lock().unwrap_or_else(|e| e.into_inner());
                let dir = s
                    .download_dir
                    .clone()
                    .unwrap_or_else(|| browser.handle.paths.downloads.join(session_id.as_str()));
                std::fs::create_dir_all(&dir)?;
                s.set_download_behavior(true)?;
                dir
            };
            let list_files =
                |dir: &std::path::Path| -> std::collections::BTreeSet<std::ffi::OsString> {
                    std::fs::read_dir(dir)
                        .map(|rd| rd.flatten().map(|e| e.file_name()).collect())
                        .unwrap_or_default()
                };
            let before = list_files(&dir);
            let click_result = {
                let mut s = handle.lock().unwrap_or_else(|e| e.into_inner());
                s.active()?.click(&loc)
            };
            let out = match click_result {
                Ok(out) => out,
                Err(e) => {
                    let mut s = handle.lock().unwrap_or_else(|e| e.into_inner());
                    let _ = s.set_download_behavior(false);
                    return Err(e);
                }
            };
            // Poll without holding the session lock.
            const MAX_DOWNLOAD_BYTES: u64 = 100 * 1024 * 1024;
            let deadline = std::time::Instant::now() + Duration::from_secs(30);
            let mut result: JxResult<Value> = Err(jx_core::JxError::new(
                jx_core::ErrorKind::Timeout,
                "download did not complete within 30s",
            ));
            let mut last_size: Option<(std::ffi::OsString, u64)> = None;
            while std::time::Instant::now() < deadline {
                std::thread::sleep(Duration::from_millis(250));
                // Pump CDP events: the download request pauses in
                // Fetch interception until some call reads the socket.
                {
                    let mut s = handle.lock().unwrap_or_else(|e| e.into_inner());
                    let _ = s.downloads();
                }
                let now = list_files(&dir);
                let Some(new) = now.difference(&before).next().cloned() else {
                    continue;
                };
                if new.to_string_lossy().ends_with(".crdownload") {
                    continue;
                }
                let path = dir.join(&new);
                let size = std::fs::metadata(&path).map(|m| m.len()).unwrap_or(0);
                // Require a stable size across two polls: Chromium may
                // rename before the final flush on some filesystems.
                if last_size.as_ref() == Some(&(new.clone(), size)) {
                    if size > MAX_DOWNLOAD_BYTES {
                        let _ = std::fs::remove_file(&path);
                        result = Err(jx_core::JxError::new(
                            jx_core::ErrorKind::ResourceExhausted,
                            format!("download exceeds {MAX_DOWNLOAD_BYTES} bytes; removed"),
                        ));
                    } else {
                        result = Ok(json!({
                            "element": out.element,
                            "file": path.display().to_string(),
                            "bytes": size,
                        }));
                    }
                    break;
                }
                last_size = Some((new, size));
            }
            {
                let mut s = handle.lock().unwrap_or_else(|e| e.into_inner());
                let _ = s.set_download_behavior(false);
            }
            Ok(json_text(&result?))
        }
        "browser_wait_for_selector" => {
            let selector = require_str(args, "selector")?.to_string();
            let state = match args.get("state").and_then(Value::as_str) {
                None => jx_session::SelectorState::Visible,
                Some(v) => jx_session::SelectorState::parse(v).ok_or_else(|| {
                    jx_core::JxError::invalid_argument(format!("unknown state {v}"))
                })?,
            };
            let handle = browser.get(&session_id, &agent, Operation::Wait)?;
            let mut s = handle.lock().unwrap_or_else(|e| e.into_inner());
            let page = s.active()?;
            let timeout = jx_session::page::wait_timeout(
                args.get("timeout_ms").and_then(Value::as_u64),
                page.action_timeout,
            )?;
            Ok(json_text(
                &page.wait_for_selector(&selector, state, timeout)?,
            ))
        }
        "browser_wait_for_text" => {
            let text = require_str(args, "text")?.to_string();
            let selector = args
                .get("selector")
                .and_then(Value::as_str)
                .map(str::to_string);
            let case_sensitive = args
                .get("case_sensitive")
                .and_then(Value::as_bool)
                .unwrap_or(false);
            let handle = browser.get(&session_id, &agent, Operation::Wait)?;
            let mut s = handle.lock().unwrap_or_else(|e| e.into_inner());
            let page = s.active()?;
            let timeout = jx_session::page::wait_timeout(
                args.get("timeout_ms").and_then(Value::as_u64),
                page.action_timeout,
            )?;
            Ok(json_text(&page.wait_for_text(
                &text,
                selector.as_deref(),
                case_sensitive,
                timeout,
            )?))
        }
        "browser_wait_for_url" => {
            let pattern = require_str(args, "pattern")?.to_string();
            let handle = browser.get(&session_id, &agent, Operation::Wait)?;
            let mut s = handle.lock().unwrap_or_else(|e| e.into_inner());
            let page = s.active()?;
            let timeout = jx_session::page::wait_timeout(
                args.get("timeout_ms").and_then(Value::as_u64),
                page.action_timeout,
            )?;
            Ok(json_text(&page.wait_for_url_timeout(&pattern, timeout)?))
        }
        "browser_wait_for_load_state" => {
            let state = match args.get("state").and_then(Value::as_str) {
                None => jx_session::LoadState::Load,
                Some(v) => jx_session::LoadState::parse(v).ok_or_else(|| {
                    jx_core::JxError::invalid_argument(format!("unknown load state {v}"))
                })?,
            };
            let handle = browser.get(&session_id, &agent, Operation::Wait)?;
            let mut s = handle.lock().unwrap_or_else(|e| e.into_inner());
            let page = s.active()?;
            let timeout = jx_session::page::wait_timeout(
                args.get("timeout_ms").and_then(Value::as_u64),
                page.navigation_timeout,
            )?;
            Ok(json_text(
                &page.wait_for_load_state_timeout(state, timeout)?,
            ))
        }
        "browser_set_dialog_policy" => {
            let policy_str = require_str(args, "policy")?;
            let policy = jx_session::DialogPolicy::parse(policy_str).ok_or_else(|| {
                jx_core::JxError::invalid_argument(format!("unknown dialog policy {policy_str}"))
            })?;
            let prompt_text = args
                .get("prompt_text")
                .and_then(Value::as_str)
                .map(str::to_string);
            let handle = browser.get(&session_id, &agent, Operation::SetDialogPolicy)?;
            let mut s = handle.lock().unwrap_or_else(|e| e.into_inner());
            s.set_dialog_policy(policy, prompt_text)?;
            Ok(json_text(&json!({
                "policy": policy.as_str(),
                "prompt_text_set": s.dialog_prompt_text.is_some(),
            })))
        }
        "browser_get_dialogs" => {
            let handle = browser.get(&session_id, &agent, Operation::GetDialogs)?;
            let mut s = handle.lock().unwrap_or_else(|e| e.into_inner());
            Ok(json_text(&s.dialogs()))
        }
        "browser_list_downloads" => {
            let handle = browser.get(&session_id, &agent, Operation::Download)?;
            let mut s = handle.lock().unwrap_or_else(|e| e.into_inner());
            Ok(json_text(&s.downloads()))
        }
        "browser_list_popups" => {
            let handle = browser.get(&session_id, &agent, Operation::GetPopups)?;
            let mut s = handle.lock().unwrap_or_else(|e| e.into_inner());
            Ok(json_text(&s.popups()))
        }
        "browser_wait_for_popup" => {
            let since_seq = args.get("since_seq").and_then(Value::as_u64);
            let pattern = args
                .get("url_pattern")
                .and_then(Value::as_str)
                .map(str::to_string);
            let timeout_ms = args.get("timeout_ms").and_then(Value::as_u64);
            let handle = browser.get(&session_id, &agent, Operation::Wait)?;
            let mut s = handle.lock().unwrap_or_else(|e| e.into_inner());
            let timeout = jx_session::page::wait_timeout(timeout_ms, s.navigation_timeout)?;
            Ok(json_text(&s.wait_for_popup(
                timeout,
                since_seq,
                pattern.as_deref(),
            )?))
        }
        "browser_set_popup_policy" => {
            let policy_str = require_str(args, "policy")?;
            let policy = jx_session::PopupPolicy::parse(policy_str).ok_or_else(|| {
                jx_core::JxError::invalid_argument(format!("unknown popup policy {policy_str}"))
            })?;
            let handle = browser.get(&session_id, &agent, Operation::SetPopupPolicy)?;
            let mut s = handle.lock().unwrap_or_else(|e| e.into_inner());
            Ok(json_text(&s.set_popup_policy(policy)))
        }
        "browser_set_permission" => {
            let permission = require_str(args, "permission")?.to_string();
            let setting = require_str(args, "setting")?.to_string();
            let origin = args
                .get("origin")
                .and_then(Value::as_str)
                .map(str::to_string);
            let handle = browser.get(&session_id, &agent, Operation::ManageBrowserPermissions)?;
            let mut s = handle.lock().unwrap_or_else(|e| e.into_inner());
            Ok(json_text(&s.set_permission(
                &permission,
                &setting,
                origin.as_deref(),
            )?))
        }
        "browser_list_permissions" => {
            let handle = browser.get(&session_id, &agent, Operation::GetPermissions)?;
            let s = handle.lock().unwrap_or_else(|e| e.into_inner());
            Ok(json_text(&s.list_permissions()))
        }
        "browser_reset_permissions" => {
            let handle = browser.get(&session_id, &agent, Operation::ManageBrowserPermissions)?;
            let mut s = handle.lock().unwrap_or_else(|e| e.into_inner());
            Ok(json_text(&s.reset_permissions()?))
        }
        "browser_clipboard_write" => {
            let text = require_str(args, "text")?.to_string();
            let handle = browser.get(&session_id, &agent, Operation::ClipboardWrite)?;
            let mut s = handle.lock().unwrap_or_else(|e| e.into_inner());
            Ok(json_text(&s.clipboard_write(&text)?))
        }
        "browser_clipboard_read" => {
            let handle = browser.get(&session_id, &agent, Operation::ClipboardRead)?;
            let mut s = handle.lock().unwrap_or_else(|e| e.into_inner());
            Ok(json_text(&s.clipboard_read()?))
        }
        "browser_tab_events" => {
            let handle = browser.get(&session_id, &agent, Operation::GetTabEvents)?;
            let mut s = handle.lock().unwrap_or_else(|e| e.into_inner());
            Ok(json_text(&s.tab_events()))
        }
        "browser_request_human" => {
            let reason = require_str(args, "reason")?.to_string();
            let message = args
                .get("message")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_string();
            let timeout = jx_session::takeover::validate_timeout(
                args.get("timeout_ms").and_then(Value::as_u64),
            )?;
            let handle = browser.get(&session_id, &agent, Operation::RequestHuman)?;
            let mut s = handle.lock().unwrap_or_else(|e| e.into_inner());
            Ok(json_text(
                &s.request_human(&reason, &message, timeout, &agent)?,
            ))
        }
        "browser_wait_for_human" => {
            let wait = match args.get("timeout_ms").and_then(Value::as_u64) {
                Some(ms) => Some(jx_session::takeover::validate_timeout(Some(ms))?),
                None => None,
            };
            let handle = browser.get(&session_id, &agent, Operation::GetTakeover)?;
            let takeover = {
                let s = handle.lock().unwrap_or_else(|e| e.into_inner());
                s.takeover_handle()
            };
            // No session lock held while waiting: the human's input
            // and completion calls need it.
            let (info, expired) = takeover.wait(wait)?;
            {
                let mut s = handle.lock().unwrap_or_else(|e| e.into_inner());
                s.note_takeover_wait(&info, expired);
            }
            Ok(json_text(&json!({ "takeover": info })))
        }
        "browser_get_takeover" => {
            let handle = browser.get(&session_id, &agent, Operation::GetTakeover)?;
            let mut s = handle.lock().unwrap_or_else(|e| e.into_inner());
            Ok(json_text(&s.takeover_state()))
        }
        "browser_set_emulation" => {
            let update = jx_session::emulation::EmulationOptions::from_json(
                args.get("emulation").ok_or_else(|| {
                    jx_core::JxError::invalid_argument("missing emulation object")
                })?,
            )?;
            let handle = browser.get(&session_id, &agent, Operation::Emulate)?;
            let mut s = handle.lock().unwrap_or_else(|e| e.into_inner());
            let state = s.set_emulation(&update)?;
            Ok(json_text(&json!({ "emulation": state })))
        }
        "browser_get_emulation" => {
            let handle = browser.get(&session_id, &agent, Operation::GetStatus)?;
            let s = handle.lock().unwrap_or_else(|e| e.into_inner());
            Ok(json_text(&json!({ "emulation": s.emulation_state() })))
        }
        "browser_get_cookies" => {
            let urls: Option<Vec<String>> = match args.get("urls") {
                Some(v) => Some(
                    v.as_array()
                        .ok_or_else(|| jx_core::JxError::invalid_argument("urls must be an array"))?
                        .iter()
                        .map(|u| {
                            u.as_str().map(str::to_string).ok_or_else(|| {
                                jx_core::JxError::invalid_argument("urls must be strings")
                            })
                        })
                        .collect::<JxResult<Vec<_>>>()?,
                ),
                None => None,
            };
            let handle = browser.get(&session_id, &agent, Operation::ManageCookies)?;
            let mut s = handle.lock().unwrap_or_else(|e| e.into_inner());
            Ok(json_text(&s.active()?.get_cookies(urls.as_deref())?))
        }
        "browser_set_cookie" => {
            let spec = jx_session::emulation::CookieSpec::from_json(
                args.get("cookie")
                    .ok_or_else(|| jx_core::JxError::invalid_argument("missing cookie object"))?,
            )?;
            let handle = browser.get(&session_id, &agent, Operation::ManageCookies)?;
            let mut s = handle.lock().unwrap_or_else(|e| e.into_inner());
            s.active()?.set_cookie(&spec)?;
            // Name only in the reply path logs/trace; value is a credential.
            Ok(json_text(&json!({ "set": spec.name })))
        }
        "browser_delete_cookies" => {
            let name = require_str(args, "name")?.to_string();
            let url = args.get("url").and_then(Value::as_str).map(str::to_string);
            let domain = args
                .get("domain")
                .and_then(Value::as_str)
                .map(str::to_string);
            let path = args.get("path").and_then(Value::as_str).map(str::to_string);
            let handle = browser.get(&session_id, &agent, Operation::ManageCookies)?;
            let mut s = handle.lock().unwrap_or_else(|e| e.into_inner());
            s.active()?.delete_cookies(
                &name,
                url.as_deref(),
                domain.as_deref(),
                path.as_deref(),
            )?;
            Ok(json_text(&json!({ "deleted": name })))
        }
        "browser_clear_storage" => {
            let handle = browser.get(&session_id, &agent, Operation::ManageCookies)?;
            let mut s = handle.lock().unwrap_or_else(|e| e.into_inner());
            Ok(json_text(&s.active()?.clear_storage()?))
        }

        "browser_start_watch" => {
            let mut spec_json = args.clone();
            if let Some(obj) = spec_json.as_object_mut() {
                obj.remove("session_id");
            }
            let spec = jx_session::watch::WatchSpec::from_json(&spec_json)?;
            let handle = browser.get(&session_id, &agent, Operation::ManageWatches)?;
            let mut s = handle.lock().unwrap_or_else(|e| e.into_inner());
            Ok(json_text(&s.start_watch(spec, browser.watch_config())?))
        }
        "browser_list_watches" => {
            let handle = browser.get(&session_id, &agent, Operation::GetWatches)?;
            let mut s = handle.lock().unwrap_or_else(|e| e.into_inner());
            Ok(json_text(&s.list_watches()))
        }
        "browser_wait_for_change" => {
            let watch_id = require_str(args, "watch_id")?.to_string();
            let since_seq = args.get("since_seq").and_then(Value::as_u64).unwrap_or(0);
            let timeout = jx_session::page::wait_timeout(
                args.get("timeout_ms").and_then(Value::as_u64),
                std::time::Duration::from_secs(30),
            )?;
            let handle = browser.get(&session_id, &agent, Operation::GetWatches)?;
            let watch = {
                let s = handle.lock().unwrap_or_else(|e| e.into_inner());
                s.watch_handle(&watch_id)?
            };
            // No session lock held while waiting.
            Ok(json_text(&watch.wait_for_change(since_seq, timeout)))
        }
        "browser_stop_watch" => {
            let watch_id = require_str(args, "watch_id")?.to_string();
            let handle = browser.get(&session_id, &agent, Operation::ManageWatches)?;
            let mut s = handle.lock().unwrap_or_else(|e| e.into_inner());
            Ok(json_text(&s.stop_watch(&watch_id)?))
        }
        "browser_get_status" => {
            let handle = browser.get(&session_id, &agent, Operation::GetStatus)?;
            let mut s = handle.lock().unwrap_or_else(|e| e.into_inner());
            let info = s.info();
            Ok(json_text(&serde_json::to_value(info)?))
        }
        "browser_get_usage" => {
            let handle = browser.get(&session_id, &agent, Operation::GetStatus)?;
            let mut s = handle.lock().unwrap_or_else(|e| e.into_inner());
            Ok(json_text(&serde_json::to_value(s.usage_counters())?))
        }
        other => Err(jx_core::JxError::invalid_argument(format!(
            "unknown tool: {other}"
        ))),
    }
}

/// Standard base64 encoder. Screenshots now forward CDP's base64 directly;
/// this remains for tests and small payloads.
#[cfg(test)]
pub fn base64_encode(bytes: &[u8]) -> String {
    const TABLE: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::with_capacity(bytes.len().div_ceil(3) * 4);
    for chunk in bytes.chunks(3) {
        let b = [
            chunk[0],
            *chunk.get(1).unwrap_or(&0),
            *chunk.get(2).unwrap_or(&0),
        ];
        let n = ((b[0] as u32) << 16) | ((b[1] as u32) << 8) | b[2] as u32;
        out.push(TABLE[(n >> 18) as usize & 63] as char);
        out.push(TABLE[(n >> 12) as usize & 63] as char);
        out.push(if chunk.len() > 1 {
            TABLE[(n >> 6) as usize & 63] as char
        } else {
            '='
        });
        out.push(if chunk.len() > 2 {
            TABLE[n as usize & 63] as char
        } else {
            '='
        });
    }
    out
}

/// Build the default MCP browser from the effective configuration, the same
/// way `serve` does: `$JX_BROWSER_CONFIG`, then `./jx-browser.json`, then
/// defaults. The network policy in that config (including
/// `allow_private_urls`) therefore applies to MCP sessions too.
pub fn default_browser() -> JxResult<Browser> {
    crate::make_browser(&crate::load_config()?)
}

/// Handle one JSON-RPC message. `None` means no response (notification).
pub fn handle_message(browser: &Browser, msg: &Value) -> Option<Value> {
    let id = msg.get("id").cloned();
    let method = msg.get("method").and_then(Value::as_str).unwrap_or("");
    let params = msg.get("params").cloned().unwrap_or(Value::Null);
    // Notifications (no id) are never answered.
    let id = id?;
    let reply = |result: Value| json!({ "jsonrpc": "2.0", "id": id.clone(), "result": result });
    let error = |code: i64, message: String| json!({ "jsonrpc": "2.0", "id": id.clone(), "error": { "code": code, "message": message } });
    match method {
        "initialize" => Some(reply(json!({
            "protocolVersion": PROTOCOL_VERSION,
            "capabilities": { "tools": { "listChanged": false } },
            "serverInfo": { "name": "jx-browser", "version": env!("CARGO_PKG_VERSION") }
        }))),
        "ping" => Some(reply(json!({}))),
        "tools/list" => {
            let list: Vec<Value> = tools()
                .into_iter()
                .map(|t| json!({ "name": t.name, "description": t.description, "inputSchema": t.input_schema }))
                .collect();
            Some(reply(json!({ "tools": list })))
        }
        "tools/call" => {
            let Some(name) = params.get("name").and_then(Value::as_str) else {
                return Some(error(-32602, "tools/call requires params.name".into()));
            };
            let args = params.get("arguments").cloned().unwrap_or(json!({}));
            let (content, is_error) = call_tool(browser, name, &args);
            Some(reply(json!({ "content": content, "isError": is_error })))
        }
        other => Some(error(-32601, format!("method not found: {other}"))),
    }
}

/// Largest MCP message accepted (matches the REST body cap). A client
/// streaming an unbounded line must not grow server memory without limit.
const MAX_MESSAGE_BYTES: usize = 8 * 1024 * 1024;
/// Concurrent tool-call workers. Beyond this the reader applies
/// backpressure (the client's pipe fills) instead of spawning threads.
const MAX_WORKERS: usize = 32;

enum StdinEvent {
    Line(String),
    /// Oversized or non-UTF-8 input: report a parse error, keep serving.
    BadInput(String),
    Eof,
}

/// Read stdin lines with a hard cap on a dedicated thread, so the main
/// loop can also watch the shutdown flag (SIGINT/SIGTERM) instead of
/// blocking forever in a read while Chromium children orphan.
fn spawn_stdin_reader() -> std::sync::mpsc::Receiver<StdinEvent> {
    let (tx, rx) = std::sync::mpsc::sync_channel::<StdinEvent>(64);
    std::thread::spawn(move || {
        let stdin = std::io::stdin();
        let mut reader = std::io::BufReader::new(stdin.lock());
        loop {
            let mut buf: Vec<u8> = Vec::new();
            let mut oversized = false;
            loop {
                match reader.fill_buf() {
                    Ok([]) => {
                        // EOF: deliver a trailing partial line, then stop.
                        if !buf.is_empty() && !oversized {
                            let _ = tx.send(match String::from_utf8(buf) {
                                Ok(line) => StdinEvent::Line(line),
                                Err(_) => StdinEvent::BadInput("input is not UTF-8".into()),
                            });
                        }
                        let _ = tx.send(StdinEvent::Eof);
                        return;
                    }
                    Ok(available) => {
                        let (chunk, consumed, done) =
                            match available.iter().position(|&b| b == b'\n') {
                                Some(i) => (&available[..=i], i + 1, true),
                                None => (available, available.len(), false),
                            };
                        if !oversized {
                            if buf.len() + chunk.len() > MAX_MESSAGE_BYTES {
                                oversized = true;
                                buf.clear();
                                buf.shrink_to_fit();
                            } else {
                                buf.extend_from_slice(chunk);
                            }
                        }
                        reader.consume(consumed);
                        if done {
                            break;
                        }
                    }
                    Err(e) => {
                        let _ = tx.send(StdinEvent::BadInput(format!("stdin read: {e}")));
                        let _ = tx.send(StdinEvent::Eof);
                        return;
                    }
                }
            }
            let event = if oversized {
                StdinEvent::BadInput(format!("message exceeds {MAX_MESSAGE_BYTES} bytes"))
            } else {
                match String::from_utf8(buf) {
                    Ok(line) => StdinEvent::Line(line),
                    Err(_) => StdinEvent::BadInput("input is not UTF-8".into()),
                }
            };
            if tx.send(event).is_err() {
                return;
            }
        }
    });
    rx
}

/// Counting semaphore for worker backpressure.
struct Semaphore {
    state: std::sync::Mutex<usize>,
    freed: std::sync::Condvar,
    max: usize,
}

impl Semaphore {
    fn acquire(&self) {
        let mut n = self.state.lock().unwrap_or_else(|e| e.into_inner());
        while *n >= self.max {
            n = self.freed.wait(n).unwrap_or_else(|e| e.into_inner());
        }
        *n += 1;
    }
    fn release(&self) {
        let mut n = self.state.lock().unwrap_or_else(|e| e.into_inner());
        *n = n.saturating_sub(1);
        self.freed.notify_one();
    }
}

/// Serve MCP over stdin/stdout until EOF or a shutdown signal.
///
/// Each message is handled on its own thread (bounded by
/// [`MAX_WORKERS`]): tool calls against different sessions (and session
/// launches, which spend ~100-300 ms spawning Chromium) proceed in
/// parallel instead of queueing behind one another. Calls against the
/// same session still serialize on that session's lock. Replies are
/// matched to requests by JSON-RPC id, so they may be written out of
/// order; clients must not pipeline dependent calls on one session
/// without awaiting each reply.
///
/// stdout carries protocol only; diagnostics go to stderr via the logger.
/// Opt-in REST/viewer surface inside the MCP process, sharing the
/// same sessions: without it a human has no way to reach an
/// MCP-launched session for takeover (the viewer lives in `serve`).
pub struct ViewerConfig {
    pub addr: std::net::SocketAddr,
    pub token: Option<String>,
    pub api_tokens: Vec<jx_core::ApiTokenConfig>,
    pub cdp_endpoint_enabled: bool,
    pub config: Option<jx_core::BrowserConfig>,
    pub config_path: Option<std::path::PathBuf>,
}

pub fn serve_stdio(viewer: Option<ViewerConfig>) -> JxResult<()> {
    let browser = std::sync::Arc::new(default_browser()?);
    let viewer_shutdown = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
    if let Some(viewer) = viewer {
        // Bind before serving MCP so a bad address fails fast, not
        // after the agent has launched sessions expecting a viewer.
        let listener = std::net::TcpListener::bind(viewer.addr)
            .map_err(|e| jx_core::JxError::io(format!("bind viewer {}: {e}", viewer.addr)))?;
        let shared = (*browser).clone();
        let shutdown = std::sync::Arc::clone(&viewer_shutdown);
        jx_core::log::info(
            "jx-mcp",
            &format!("viewer/REST sharing MCP sessions on http://{}", viewer.addr),
        );
        std::thread::spawn(move || {
            let cfg = jx_api::ServerConfig {
                addr: viewer.addr,
                token: viewer.token,
                shutdown: Some(shutdown),
                cdp_endpoint_enabled: viewer.cdp_endpoint_enabled,
                api_tokens: viewer.api_tokens,
                config: viewer.config,
                config_path: viewer.config_path,
            };
            if let Err(e) = jx_api::serve_on(shared, listener, cfg) {
                jx_core::log::error("jx-mcp", &format!("viewer server ended: {e}"));
            }
        });
    }
    let stdout = std::sync::Arc::new(std::sync::Mutex::new(std::io::stdout()));
    let semaphore = std::sync::Arc::new(Semaphore {
        state: std::sync::Mutex::new(0),
        freed: std::sync::Condvar::new(),
        max: MAX_WORKERS,
    });
    jx_core::log::info("jx-mcp", "serving MCP over stdio");
    let rx = spawn_stdin_reader();
    let mut workers = Vec::new();
    let write_line = |stdout: &std::sync::Mutex<std::io::Stdout>, value: &Value| {
        let mut out = stdout.lock().unwrap_or_else(|e| e.into_inner());
        let _ = writeln!(out, "{value}");
        let _ = out.flush();
    };
    'serve: loop {
        if jx_api::shutdown_requested() {
            jx_core::log::info("jx-mcp", "shutdown signal received");
            break;
        }
        let event = match rx.recv_timeout(Duration::from_millis(100)) {
            Ok(event) => event,
            Err(std::sync::mpsc::RecvTimeoutError::Timeout) => continue,
            Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => break,
        };
        let line = match event {
            StdinEvent::Eof => break 'serve,
            StdinEvent::BadInput(message) => {
                write_line(
                    &stdout,
                    &json!({ "jsonrpc": "2.0", "id": Value::Null,
                             "error": { "code": -32700, "message": message } }),
                );
                continue;
            }
            StdinEvent::Line(line) => line,
        };
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        let msg: Value = match serde_json::from_str(trimmed) {
            Ok(v) => v,
            Err(e) => {
                write_line(
                    &stdout,
                    &json!({ "jsonrpc": "2.0", "id": Value::Null,
                             "error": { "code": -32700, "message": format!("parse error: {e}") } }),
                );
                continue;
            }
        };
        semaphore.acquire();
        let browser = std::sync::Arc::clone(&browser);
        let stdout = std::sync::Arc::clone(&stdout);
        let semaphore = std::sync::Arc::clone(&semaphore);
        workers.push(std::thread::spawn(move || {
            // A panicking tool call still owes the client a reply.
            let id = msg.get("id").cloned().unwrap_or(Value::Null);
            let reply = match std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                handle_message(&browser, &msg)
            })) {
                Ok(reply) => reply,
                Err(_) => {
                    jx_core::log::error("jx-mcp", "panic handling MCP message");
                    Some(json!({ "jsonrpc": "2.0", "id": id,
                                 "error": { "code": -32603, "message": "internal error" } }))
                }
            };
            if let Some(reply) = reply {
                let mut out = stdout.lock().unwrap_or_else(|e| e.into_inner());
                let _ = writeln!(out, "{reply}");
                let _ = out.flush();
            }
            semaphore.release();
        }));
        // Reap finished workers so a long-lived server does not accumulate
        // join handles.
        workers.retain(|w| !w.is_finished());
    }
    for worker in workers {
        let _ = worker.join();
    }
    viewer_shutdown.store(true, std::sync::atomic::Ordering::Relaxed);
    browser.shutdown();
    jx_core::log::info("jx-mcp", "shutdown complete");
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn base64_known_vectors() {
        assert_eq!(base64_encode(b"hello world"), "aGVsbG8gd29ybGQ=");
        assert_eq!(base64_encode(b"\x89PNG\r\n\x1a\n"), "iVBORw0KGgo=");
        assert_eq!(base64_encode(b"a"), "YQ==");
        assert_eq!(base64_encode(b"ab"), "YWI=");
        // Roundtrip against the decoder in jx-session.
        for data in [
            b"".as_slice(),
            b"a",
            b"ab",
            b"abc",
            b"hello world",
            &[0u8, 255, 128, 1],
        ] {
            assert_eq!(
                jx_session::page::base64_decode(&base64_encode(data)).unwrap(),
                data
            );
        }
    }

    #[test]
    fn initialize_and_ping_roundtrip() {
        let b = test_browser();
        let init = json!({ "jsonrpc": "2.0", "id": 1, "method": "initialize", "params": {} });
        let reply = handle_message(&b, &init).unwrap();
        assert_eq!(reply["result"]["serverInfo"]["name"], "jx-browser");
        assert_eq!(reply["result"]["protocolVersion"], PROTOCOL_VERSION);
        let ping = json!({ "jsonrpc": "2.0", "id": 2, "method": "ping" });
        assert_eq!(handle_message(&b, &ping).unwrap()["result"], json!({}));
    }

    #[test]
    fn notifications_get_no_reply() {
        let b = test_browser();
        let notif = json!({ "jsonrpc": "2.0", "method": "notifications/initialized" });
        assert!(handle_message(&b, &notif).is_none());
    }

    #[test]
    fn unknown_method_is_32601() {
        let b = test_browser();
        let msg = json!({ "jsonrpc": "2.0", "id": 3, "method": "nope" });
        let reply = handle_message(&b, &msg).unwrap();
        assert_eq!(reply["error"]["code"], -32601);
    }

    #[test]
    fn tools_list_has_unique_names_and_schemas() {
        let list = tools();
        let mut names: Vec<&str> = list.iter().map(|t| t.name).collect();
        names.sort();
        names.dedup();
        assert_eq!(names.len(), list.len(), "tool names are unique");
        for t in &list {
            assert_eq!(
                t.input_schema["type"], "object",
                "{} schema is an object",
                t.name
            );
            assert!(
                t.input_schema["properties"].is_object(),
                "{} has properties",
                t.name
            );
            assert!(!t.description.is_empty());
        }
        // The spec's core tool set is present.
        for required in [
            "browser_launch",
            "browser_close",
            "browser_navigate",
            "browser_click",
            "browser_fill",
            "browser_screenshot",
            "browser_get_dom",
            "browser_get_accessibility_tree",
            "browser_get_interactive_elements",
            "browser_get_compact_page",
            "browser_extract_text",
            "browser_extract_links",
            "browser_extract_tables",
            "browser_extract",
            "browser_get_form_schema",
            "browser_fill_form",
            "browser_get_network_logs",
            "browser_add_route_rule",
            "browser_list_route_rules",
            "browser_clear_route_rules",
            "browser_get_page_errors",
            "browser_set_body_capture",
            "browser_get_console_logs",
            "browser_a11y_audit",
            "browser_clipboard_read",
            "browser_clipboard_write",
            "browser_clipboard_read",
            "browser_clipboard_write",
            "browser_download",
            "browser_wait_for_selector",
            "browser_wait_for_text",
            "browser_wait_for_url",
            "browser_wait_for_load_state",
            "browser_set_dialog_policy",
            "browser_get_dialogs",
            "browser_list_downloads",
            "browser_focus_tab",
            "browser_list_popups",
            "browser_wait_for_popup",
            "browser_set_popup_policy",
            "browser_set_permission",
            "browser_list_permissions",
            "browser_reset_permissions",
            "browser_tab_events",
            "browser_request_human",
            "browser_wait_for_human",
            "browser_get_takeover",
            "browser_get_status",
            "browser_checkpoint_session",
            "browser_list_checkpoints",
            "browser_restore_checkpoint",
            "browser_delete_checkpoint",
            "browser_start_watch",
            "browser_list_watches",
            "browser_wait_for_change",
            "browser_stop_watch",
            "browser_get_audit_log",
            "browser_reload_config",
            "browser_export_storage_state",
            "browser_import_storage_state",
            "browser_import_har",
        ] {
            assert!(names.contains(&required), "missing tool {required}");
        }
    }

    #[test]
    fn invalid_locator_is_rejected_before_any_browser_work() {
        let err = parse_locator(&json!({ "locator": {} })).unwrap_err();
        assert_eq!(err.kind, jx_core::ErrorKind::InvalidArgument);
        let err = parse_locator(&json!({})).unwrap_err();
        assert_eq!(err.kind, jx_core::ErrorKind::InvalidArgument);
        let loc =
            parse_locator(&json!({ "locator": { "css": "#a", "coordinates": [10, 20] } })).unwrap();
        assert_eq!(loc.field_count(), 2);
        assert_eq!(loc.coordinates, Some((10.0, 20.0)));
    }

    #[test]
    fn missing_session_id_is_invalid_argument() {
        let b = test_browser();
        let (content, is_error) = call_tool(&b, "browser_navigate", &json!({}));
        assert!(is_error);
        assert!(content[0]["text"].as_str().unwrap().contains("session_id"));
    }

    #[test]
    fn compact_page_missing_session_id_is_invalid_argument() {
        let b = test_browser();
        let (content, is_error) = call_tool(&b, "browser_get_compact_page", &json!({}));
        assert!(is_error);
        assert!(content[0]["text"].as_str().unwrap().contains("session_id"));
    }

    #[test]
    fn unknown_session_is_not_found() {
        let b = test_browser();
        let (content, is_error) = call_tool(
            &b,
            "browser_navigate",
            &json!({ "session_id": "ses_doesnotexist", "url": "https://example.com" }),
        );
        assert!(is_error);
        assert!(content[0]["text"].as_str().unwrap().contains("no session"));
    }

    /// A browser manager with no launched browser (tools that need Chromium
    /// are not exercised here; real-browser tests live in jx-session).
    fn test_browser() -> Browser {
        let binary = jx_platform::chromium::ChromiumBinary {
            path: "/nonexistent/chrome".into(),
            source: jx_platform::chromium::DiscoverySource::Explicit,
            version: None,
        };
        let paths = jx_platform::PlatformPaths::new(
            std::env::temp_dir().join(format!("jx-mcp-test-{}", std::process::id())),
        );
        let handle = BrowserHandle {
            binary,
            paths,
            no_sandbox: true,
            optimization: jx_core::OptimizationConfig::default(),
            policy: jx_network::policy::NavigationPolicy::new(jx_core::NetworkPolicy::default()),
            navigation_timeout: Duration::from_secs(5),
            action_timeout: Duration::from_secs(5),
            default_mode: jx_core::BrowserMode::Lightweight,
            headless_shell: None,
            extra_args: Vec::new(),
            transport: jx_core::CdpTransport::Tcp,
        };
        Browser::new(handle).unwrap()
    }
}
