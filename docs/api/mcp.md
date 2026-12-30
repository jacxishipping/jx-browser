# MCP API

The MCP server speaks JSON-RPC 2.0 over two transports sharing one
tool dispatch (protocol revision 2025-06-18):

- **stdio**: `jx-browser mcp start`, one JSON message per line. The
  caller is the local operator (full trust boundary).
- **Remote Streamable HTTP**: `POST /mcp` on `jx-browser serve`
  (and on the MCP viewer's HTTP surface). Auth is the REST bearer
  token — operator, or a scoped token confined exactly as over REST
  (owner forced to the token name, ceiling, session quota, domain
  allowlist, TTL, usage quota, rate limits, audit; admin tools
  require operator/ADMIN; status lists only the caller's sessions).
  Unauthenticated only in the no-token loopback mode. Disable with
  `"mcp_http_enabled": false` (default on, live-reloadable).

Implemented methods: `initialize`, `ping`, `tools/list`, `tools/call`.
Notifications (no `id`) are never answered.

Remote transport semantics: `initialize` issues an
`Mcp-Session-Id` header (128-bit random, bound to the
authenticated principal, max 256 live, 30-minute idle expiry);
later requests must carry it plus `MCP-Protocol-Version:
2025-06-18` (the 2025-03-26 header value is also accepted).
Requests before `notifications/initialized` are refused (`ping`
excepted). Notifications/responses answer `202`; `DELETE /mcp`
terminates the session (`204`), an unknown/expired id answers
`404` (re-initialize), and `GET /mcp` answers `405` — no standalone
SSE stream is offered because the server never initiates messages.
POST replies are `application/json`, or a single
`text/event-stream` event when the client accepts only SSE.
JSON-RPC batching was removed in 2025-06-18 and is refused (`400`).
Auth failures answer `401` with `WWW-Authenticate: Bearer`;
a cross-origin `Origin` header is rejected (DNS-rebinding
protection), and `Content-Type` must be `application/json`.

## Tool catalog

Every tool returns MCP content blocks: `{"type":"text","text":"..."}` with
JSON where structured, or `{"type":"image","data":"<base64>","mimeType":"image/png"}`
for screenshots. Tool failures set `isError: true` and the text starts with
`[<error_kind>] message`, e.g. `[permission_denied] ...`.

### Session tools

| Tool | Permission | Arguments |
|---|---|---|
| `browser_launch` | – | `mode?` (`lightweight`/`full`/`headed`), `owner?`, `permission?`, `profile?`, `storage_state?` (Playwright storage state; mutually exclusive with `profile`), `isolation?`, `emulation?` |
| `browser_close` | ADMIN | `session_id` |
| `browser_get_status` | READ | `session_id?` (omit for all sessions; info includes `usage` counters) |
| `browser_get_usage` | READ | `session_id` (usage counters + quota; counts/bytes only, never quota-blocked) |
| `browser_new_tab` | INTERACT | `session_id` |
| `browser_close_tab` | INTERACT | `session_id`, `tab_id` |
| `browser_list_tabs` | READ | `session_id` |
| `browser_list_frames` | READ | `session_id` (main + iframes: id, parent_id, name, redacted url, main, depth) |

### Navigation and interaction

| Tool | Permission | Arguments |
|---|---|---|
| `browser_navigate` | INTERACT | `session_id`, `url` |
| `browser_back` / `browser_forward` | INTERACT | `session_id` |
| `browser_click` | INTERACT | `session_id`, `locator`, `frame_id?` (click inside that iframe) |
| `browser_type` | INTERACT | `session_id`, `locator`, `text` |
| `browser_fill` | INTERACT | `session_id`, `locator`, `text`, `frame_id?` |
| `browser_scroll` | INTERACT | `session_id`, `selector?`, `dx?`, `dy?` |
| `browser_press_key` | INTERACT | `session_id`, `key` |
| `browser_hover` | INTERACT | `session_id`, `locator` |
| `browser_double_click` | INTERACT | `session_id`, `locator` |
| `browser_select_option` | INTERACT | `session_id`, `locator`, `value` (option value or label) |
| `browser_check` / `browser_uncheck` | INTERACT | `session_id`, `locator` |
| `browser_drag_and_drop` | INTERACT | `session_id`, `source`, `target` (locators; both visible together) |
| `browser_upload_files` | DOWNLOAD | `session_id`, `locator`, `files` (local paths, max 32 regular files, 512 MiB each; input may be hidden) |

### Locators

Every `locator` argument accepts strategy fields `css`, `xpath`,
`text`, `role`, `accessible_name`, `label`, `placeholder`,
`test_id`, `ref`, `coordinates`, plus modifiers `exact` and `nth`.
Semantics mirror Playwright's semantic locators: `role` +
`accessible_name` (or `role` + `text`) match together
(getByRole), `label` resolves `<label>`/aria labelling to its
control, `text` matches the smallest element containing the text.
Text-like strategies are case-insensitive substring by default;
`exact: true` is whole-string case-sensitive. Matching is
**strict**: more than one visible match fails with
`ambiguous_locator` naming the match count — refine the locator
or set `nth` (0-based, document order). Multiple strategy fields
are otherwise tried in a fixed fallback order.

**Shadow DOM:** snapshots (compact/interactive), every locator
strategy except `xpath`, text/link/table extraction, and
`wait_for_selector`/`wait_for_text` pierce **open** shadow roots,
nested included (bounded: depth 10, scan caps as documented per
surface). Strict counting and `nth` use composed-tree order across
boundaries, refs stay stable inside shadow roots, and snapshot
selectors show the boundary (`x-login >> #go`). A CSS selector is
matched within each root, so a descendant selector spanning a
boundary (`x-login button`) does not match — use `button` or a
semantic locator. **Closed** shadow roots are inaccessible by
platform design: their controls never appear in snapshots, text, or
locator results and cannot be acted on; Chromium's accessibility
tree (aria snapshot / accessibility tree) still names them, since
the browser computes it internally. Shadow content inside iframes
works via `frame_id` as usual.

### Inspection

| Tool | Permission | Arguments |
|---|---|---|
| `browser_get_dom` | READ | `session_id`, `selector?` |
| `browser_get_compact_page` | READ | `session_id`, `frame_id?` (compact representation with actionable refs; `since` diffs are main-frame only) |
| `browser_get_accessibility_tree` | READ | `session_id` |
| `browser_get_interactive_elements` | READ | `session_id`, `element_type?`, `text?`, `visible_only?`, `limit?`, `frame_id?` |
| `browser_extract_text` | READ | `session_id`, `selector?`, `frame_id?` |
| `browser_aria_snapshot` | READ | `session_id`, `max_nodes?` (1–2000; compact indented role/name/state text) |
| `browser_extract_links` | READ | `session_id` |
| `browser_extract_tables` | READ | `session_id` |
| `browser_extract` | READ | `session_id`, `fields`, `frame_id?` (declarative structured extraction; see below) |
| `browser_get_form_schema` | READ | `session_id`, `frame_id?` (form discovery; see below) |
| `browser_fill_form` | INTERACT (file fields DOWNLOAD) | `session_id`, `values`, `dry_run?`, `submit?`, `form_index?`, `frame_id?` (see below) |
| `browser_a11y_audit` | READ | `session_id`, `max_findings?` (1–500), `frame_id?` (subset audit, see below) |
| `browser_get_console_logs` | READ | `session_id`, `level?`, `limit?`, `since_seq?`, `clear?` (bounded ring, see below) |
| `browser_get_page_errors` | READ | `session_id`, `clear?` (uncaught exceptions + Log-domain errors, bounded, redacted) |

### Structured extraction (`browser_extract`)

Declarative schema in, typed JSON out — no arbitrary JS (that stays
`browser_evaluate` at ADMIN). Each field:
`{name, css | locator, type?, required?, multiple?, max_items?, attr?, item_type?, fields?}`.

- `type`: `text` (default), `number`, `bool`, `url`, `attr`, `html`,
  `table`, `object`, `list`. `object` scopes its `fields` to the
  matched element; `list` repeats `fields` (object items) or
  `item_type` (scalar items) per match; `multiple: true` collects
  every match of a scalar/table field. Nesting depth ≤ 5.
- Locators use the usual strategies/fallback order, scoped to the
  enclosing object/list item, piercing open shadow roots (closed
  roots inaccessible; xpath is light-DOM). Unlike actions, hidden
  elements match — extraction reads data. No locator reads the scope
  element itself. Single fields are strict: >1 match is an
  `ambiguous` error unless `nth` picks one.
- Result is `{data, errors: [{path, code, message}]}`. Field
  problems never fail the call: `missing_required`, `type_error`,
  `ambiguous`, `invalid_locator`, `truncated`, `sensitive_value`,
  with JSON paths like `products[2].price`. Missing optional fields
  are `null` (`[]` for lists). Schema problems (unknown
  keys/types, duplicate names, cap violations) fail the call with
  `invalid_argument` before anything runs.
- Coercion: `text` is visible composed text (form controls read
  their value; password values are never returned), whitespace
  collapsed. `number` takes the first numeric token
  (`$1,299.00` → 1299, `4.5 stars` → 4.5, `50%` → 50). `bool`
  accepts true/yes/on/1/checked vs false/no/off/0/unchecked
  (checkbox/radio read checked state). `url` resolves href/src or
  text against the page URL; `javascript:`/`data:`/`vbscript:`/
  `file:` are rejected. `attr` reads `getAttribute(attr)`. `html`
  is innerHTML (light DOM only). `table` returns
  `{headers, rows}` with rows as objects keyed by header (duplicate
  headers suffixed, empty cells `null`; no header row → rows are
  arrays).
- Caps: schema ≤ 64 KiB / 200 fields, `max_items` ≤ 1000 (default
  100; table rows default 1000, cols ≤ 64), text ≤ 10k chars/value,
  html ≤ 64 KiB, attr ≤ 4 KiB, ≤ 10k scalar values, result
  ≤ 1 MiB serialized (explicit error past that).
- `frame_id` extracts inside an iframe. REST:
  `POST /v1/sessions/{id}/extract` with `{"fields": [...], "frame_id"?}`;
  SDKs: `extract(fields, {frame_id})` / `extract(fields, frame_id=...)`.

### Forms (`browser_get_form_schema`, `browser_fill_form`)

Schema discovery scans the composed tree (open shadow roots
pierced; closed roots inaccessible) for fillable controls —
hidden/submit/button inputs excluded — and returns
`{forms, fields, total_fields, truncated, note}`. Each field:
`label`, `name`, `id`, `type` (input type, or
`select`/`textarea`/`contenteditable`), `required`, `disabled`,
`readonly`, `multiple`, `form_index`, `visible`, `constraints`
(pattern/min/max/step/accept/autocomplete/placeholder/title/
minlength/maxlength), `options` for select/radio/checkbox groups
(value/label/selected-or-checked/disabled), and `checked` for a
single checkbox. Form actions are redacted to origin+path.
**Current values are never included.**

`browser_fill_form` takes `values`: a map keyed by field name,
label, or id (exact name first, then normalized label — case- and
trailing `*`/`:`-insensitive — then id; multiple matches at the
winning level are an `ambiguous` per-field error, never a silent
first match). Value types: string/number for text-like fields
(incl. date/time/email/number), bool for a single checkbox,
string for radio/select (option value or label), array of strings
for multi-select, checkbox groups, and file paths. **Everything
is validated before anything mutates** — unknown/ambiguous keys,
disabled/read-only fields, wrong types, constraint violations
(required, pattern, length, numeric/date range and step,
email/url type), unknown/disabled options, and file
count/`accept` mismatches are per-field
`errors: [{key, code, message}]` and the whole fill is refused.
File fields additionally require DOWNLOAD permission and the
usual upload path validation, also checked before mutation.
`dry_run: true` returns the validated plan (`planned`) without
mutating. `submit: true` is explicit opt-in: all required fields
of the target form (planned or existing values) are checked in
prevalidation, then `requestSubmit()` runs after filling;
`form_index` disambiguates multi-form pages (fields spanning
multiple forms cannot submit without it). Result:
`{ok, dry_run, planned, filled, errors, submitted, form}`.
Values are never logged, traced, recorded for replay, or echoed
in errors (trace carries keys/counts only). Caps: 50 forms, 500
fields, 200 options/field, 200 value entries, values ≤ 256 KiB.
REST: `GET /v1/sessions/{id}/form-schema?frame_id=`,
`POST /v1/sessions/{id}/fill-form`; SDKs:
`formSchema()`/`fillForm(values, {dry_run, submit, form_index, frame_id})`
/ `form_schema()`/`fill_form(values, dry_run=, submit=, form_index=, frame_id=)`.

### Accessibility audit, console, clipboard

`browser_a11y_audit` runs a bounded, labelled subset of checks —
**not a WCAG conformance verdict**; passing means none of
`checks_run` fired. From the accessibility tree: interactive
controls (button/link/textbox/checkbox/...) with no accessible
name. From the composed DOM (open shadow roots pierced, closed
roots invisible): `img_missing_alt`, `form_control_missing_label`
(placeholder/title do not count), `heading_order_skip`,
`empty_heading`, `missing_h1`/`multiple_h1` (info),
`generic_link_text`, `duplicate_id`, `html_missing_lang`,
`positive_tabindex`, `aria_hidden_focusable`, and `low_contrast`
only where solid foreground/background colors make the ratio
computable (gradients, images and alpha stacks are skipped and
counted in `scanned.contrast_skipped_unknown`, never guessed;
threshold 4.5:1, large text 3:1). Findings carry
`check`/`severity` (`serious`/`moderate`/`minor`/`info`)/`source`/
`selector`/`message`; totals by severity and check count
everything found, `findings` is capped by `max_findings`
(default 100, max 500) with the remainder in `truncated`.
`frame_id` audits an iframe's DOM only (`accessibility_tree` is
null — the AX tree covers the whole page). REST:
`GET /v1/sessions/{id}/a11y-audit?max_findings=&frame_id=`;
SDKs: `a11yAudit()` / `a11y_audit()`.

`browser_get_console_logs` reads the per-tab console ring (500
entries, oldest dropped and counted in `dropped`): `seq`,
normalized `level` (`log`/`info`/`warning`/`error`/`debug`),
original `type`, bounded `text` with credential-bearing URLs
scrubbed, redacted `source`/`line`/`column`, `timestamp`. Filter
with `level`, page forward with `since_seq`, `limit` 1–500
(default 100, most recent matches), `clear` empties after reading.
Returns `{logs, dropped, total, next_seq}`. Uncaught exceptions
are in `browser_get_page_errors`. REST:
`GET /v1/sessions/{id}/console?level=&limit=&since_seq=&clear=`;
SDKs: `consoleLogs()` / `console_logs()`.

Clipboard: `browser_clipboard_write` (INTERACT) and
`browser_clipboard_read` (ADMIN — the clipboard may hold
passwords/tokens copied outside the browser) grant the
clipboard permission for the active origin (visible in
`browser_list_permissions`) and use `navigator.clipboard`, with
a real Ctrl+C/Ctrl+V scratch-textarea fallback because headless
Chromium throws `NotAllowedError` from the async API even when
granted and focused. Text is capped at 256 KiB both ways (read
returns `chars`/`truncated`); content is never logged, traced
(length only) or recorded for replay. Needs an http(s) origin.
REST: `GET|POST /v1/sessions/{id}/clipboard`; SDKs:
`clipboardRead()`/`clipboardWrite(text)` /
`clipboard_read()`/`clipboard_write(text)`.

### Waiting, dialogs, downloads

| Tool | Permission | Arguments |
|---|---|---|
| `browser_wait_for_selector` | READ | `session_id`, `selector`, `state?` (`visible`/`hidden`/`attached`/`detached`), `timeout_ms?` (1–120000) |
| `browser_wait_for_text` | READ | `session_id`, `text`, `selector?`, `case_sensitive?`, `timeout_ms?` |
| `browser_wait_for_url` | READ | `session_id`, `pattern` (substring, or `*`-glob over the whole URL), `timeout_ms?` |
| `browser_wait_for_load_state` | READ | `session_id`, `state?` (`domcontentloaded`/`load`/`networkidle`), `timeout_ms?` |
| `browser_wait_for_frame` | READ | `session_id`, `frame_id?`, `url_pattern?` (substring or `*`-glob over the redacted URL), `timeout_ms?` |
| `browser_set_dialog_policy` | INTERACT | `session_id`, `policy` (`accept`/`dismiss`, default dismiss), `prompt_text?` |
| `browser_get_dialogs` | READ | `session_id` |
| `browser_list_downloads` | DOWNLOAD | `session_id` |
| `browser_focus_tab` | INTERACT | `session_id`, `tab_id` |
| `browser_list_popups` | READ | `session_id` (popup records with opener; pending popups adopted as tabs) |
| `browser_wait_for_popup` | READ | `session_id`, `since_seq?`, `url_pattern?`, `timeout_ms?` |
| `browser_set_popup_policy` | INTERACT | `session_id`, `policy` (`allow` default / `auto_close`) |
| `browser_tab_events` | READ | `session_id` (bounded lifecycle log: opened/closed/navigated/crashed/popup events) |
| `browser_set_permission` | ADMIN | `session_id`, `permission` (geolocation/notifications/camera/microphone/clipboard-read/write or CDP name), `setting` (`granted`/`denied`/`prompt`), `origin?` (default active page) |
| `browser_list_permissions` | READ | `session_id` (session's own record, incl. emulation geolocation grant) |
| `browser_reset_permissions` | ADMIN | `session_id` (active geolocation emulation re-applies its grant) |
| `browser_clipboard_write` | INTERACT | `session_id`, `text` (≤256 KiB; never logged/traced) |
| `browser_clipboard_read` | ADMIN | `session_id` (may hold copied secrets; ≤256 KiB returned, never logged) |
| `browser_request_human` | INTERACT | `session_id`, `reason` (`captcha`/`login`/`2fa`/`other`), `message?` (≤500 chars), `timeout_ms?` (≤1800000, default 300000) |
| `browser_wait_for_human` | READ | `session_id`, `timeout_ms?` (bounds this wait only; returns still-awaiting state) |
| `browser_get_takeover` | READ | `session_id` (state + audit: who/when/reason/outcome/input count, never content) |
| `browser_start_watch` | NETWORK | `session_id`, `kind` (`locator`/`text`/`url`), `locator?`/`selector?`, `text?`, `url_pattern?`, `interval_ms?` (250–60000), `ttl_seconds?` (10–86400), `webhook_url?`, `include_text?`, `tab_id?` |
| `browser_list_watches` | READ | `session_id` (watches + retained events + webhook counters) |
| `browser_wait_for_change` | READ | `session_id`, `watch_id`, `since_seq?`, `timeout_ms?` (≤120000) |
| `browser_stop_watch` | NETWORK | `session_id`, `watch_id` |
| `browser_get_audit_log` | operator | `limit?`, `since_seq?` (content-free audit: who/what/when/outcome) |
| `browser_reload_config` | operator | live-reload config file: token rotation/revocation, rate limits, trusted proxies, audit, quotas |

Popups are paused by a browser-level watcher before their first
navigation, armed with the same Fetch SSRF policy + route rules as
the opener, then released — a popup to a private address is blocked
exactly like a page fetch. Under `allow` they are adopted as tabs
(bounded; excess closed) but not auto-focused; under `auto_close`
page-opened popups are closed immediately (session-created tabs are
unaffected).
Frames: list them with `browser_list_frames`, then pass `frame_id`
to click/fill/compact/interactive-elements/extract-text to work
inside an iframe (same- or cross-origin). Frame work runs in an
isolated world sharing the frame's DOM; clicks use real mouse events
at main-viewport coordinates. Frame ids change when a frame
navigates or is removed — re-list then. An unknown `frame_id` is an
explicit error, never a silent main-frame fallback. Frame requests
still pass the SSRF Fetch policy like any other request.

Human takeover: `browser_request_human` pauses the agent; a human
solves the challenge in the authenticated viewer — the `serve`
process viewer, or the same viewer inside the MCP process when
started with `jx-browser mcp start --viewer-addr 127.0.0.1:8080`
(token via `JX_API_TOKEN`; SDKs: `viewerAddr`/`viewer_addr`). The
human clicks/types on the screencast and marks done;
`browser_wait_for_human` then returns `done`/`cancelled`/`timeout`.
There is deliberately no MCP tool to complete a takeover or forward
human input: an agent must not approve its own request.

Page change watching: `browser_start_watch` captures a baseline
fingerprint (SHA-256) of a locator's element state/text, a text
scope/needle presence, or the tab URL, then polls it in the
background on its own CDP connection (the session lock is never
held; max 16 active watches per session, 100 retained events per
watch). Changes become `page.changed` events carrying previous/new
hashes and state summaries — page content is included only with
`include_text: true`, bounded to 500 chars; the needle/pattern is
never returned. `browser_wait_for_change` blocks for the next
event after `since_seq`; watches end `expired` at their TTL or
`error` after repeated probe failures (tab closed/browser gone),
both recorded as events. Polling is interval-based (no
MutationObserver), so detection latency is up to `interval_ms`.
With `webhook_url`, each event is POSTed HMAC-SHA256 signed
(`X-JX-Signature: sha256=...`, plus `X-JX-Event`/`X-JX-Delivery`)
with bounded retries. Webhooks are operator-gated: the host must
match config `watch.webhook_allowed_hosts` (`host`, `host:port`,
or `*.suffix[:port]`), a private/loopback destination additionally
needs an exact non-wildcard entry, cloud-metadata destinations
are always refused, redirects are never followed, delivery
connects to a validated IP (https via curl `--resolve` pinning),
and the signing secret comes from the env var named by
`watch.webhook_secret_env` (default `JX_WATCH_WEBHOOK_SECRET`,
≥16 chars) — never from config, logs, or API responses. The full
webhook URL is likewise never returned (host only).

Wait timeouts name what was awaited and the last observed state.
Dialogs are answered the moment they open (never left to freeze the
page), recorded with truncated message and redacted URL, and
`prompt_text` is never echoed back. Download listing returns
filename/bytes/state only, never paths.

### Visual, network, downloads

| Tool | Permission | Arguments |
|---|---|---|
| `browser_screenshot` | READ | `session_id`, `format?`, `quality?`, `full_page?`, `element?` (CSS), `locator?` (element box, auto-waited), `clip?` (`{x,y,width,height}` CSS px, bounded) |
| `browser_capture_baseline` | INTERACT | `session_id`, `name`; viewport PNG stored owner-scoped (0600, max 64/owner, 16 MiB, 16M px), overwrites same name; returns metadata, never image data |
| `browser_visual_diff` | READ | `session_id`, `name`, `threshold?` (0–255, default 16), `max_diff_ratio?`, `mask_selectors?` (CSS, shadow-pierced, max 32; unmatched reported), `include_diff_image?` (bounded PNG, dropped+flagged past 8 MiB base64); returns changed/compared/masked pixels, `diff_ratio`, `identical`, region boxes (max 20), `passed` when a bound is given; dimension mismatch is an explicit error |
| `browser_list_baselines` | – | `owner?` (default `mcp-agent`); metadata only, corrupt flagged |
| `browser_delete_baseline` | – | `name`, `owner?` |
| `browser_pdf` | READ | `session_id`, `landscape?`, `print_background?`, `scale?` (0.1–2), `paper_width?`/`paper_height?` (inches, default US Letter), `margin_*?` (inches); returns `{mime_type, bytes, data}` base64. Headless modes only — headed sessions get an explicit unsupported error |
| `browser_evaluate` | ADMIN | `session_id`, `expression` (≤64 KiB; result ≤1 MiB serialized; expression never logged/traced). Arbitrary JS is full page control, hence ADMIN |
| `browser_get_network_logs` | NETWORK | `session_id`, `clear?` |
| `browser_add_route_rule` | NETWORK | `session_id`, `pattern`, `action` (`fulfill`/`abort`/`continue`), `status?`, `headers?`, `content_type?`, `body?`, `error_reason?` |
| `browser_list_route_rules` | NETWORK | `session_id` (bodies not echoed, sensitive headers redacted) |
| `browser_clear_route_rules` | NETWORK | `session_id`, `rule_id?` (omit to clear all) |
| `browser_import_har` | NETWORK | `session_id`, `har`, `url_pattern?` (anchored glob filter), `not_found?` (`fallback` default / `abort`) |
| `browser_set_body_capture` | NETWORK | `session_id`, `enabled`, `max_body_bytes?` (1–262144, default 65536) |

Route patterns are anchored globs over the whole URL (`*` any sequence,
`?` one character, `\` escapes the next character so `\?`/`\*` match
literally, rest literal, case-sensitive); first match wins,
max 64 rules per session, fulfilled bodies max 256 KiB. `fulfill` and
`abort` are answered locally and never touch the network, so they can
mock private or nonexistent URLs; cross-origin fulfilled responses
still obey CORS, so add `Access-Control-Allow-Origin` when mocking an
API from another origin. `continue` (and no match) must still pass the
SSRF policy — a rule can never allowlist a private address. Routing
is NETWORK, not ADMIN: unlike raw CDP it cannot bypass interception.
Rules and the SSRF policy also apply to service-worker and worker
requests: child targets are auto-attached paused, armed with Fetch
interception, then released, so their first fetch is already checked.

Response-body capture is off by default. When enabled, bodies for
text/JSON/XML content types only are stored on network-log response
events (`body`, `body_encoding`, `body_truncated`, `body_bytes`) and
in HAR `content.text`, capped per body and at 4 MiB total per page
(oldest evicted). Bodies can contain secrets the page received.
| `browser_download` | DOWNLOAD | `session_id`, `locator` |
| `browser_list_downloads` | DOWNLOAD | `session_id` (see above) |
| `browser_get_har` | NETWORK | `session_id` |
| `browser_get_trace` | NETWORK | `session_id` |
| `browser_reload` | INTERACT | `session_id` |
| `browser_export_recording` | NETWORK | `session_id`; replayable steps + generated TS/Python SDK code and Playwright tests (`playwright_typescript`, `playwright_python`, `pytest`; waits become `expect` assertions), sensitive values as `{{placeholder}}` tokens |
| `browser_replay` | INTERACT (+DOWNLOAD if steps contain upload_files) | `session_id`, `steps` (≤500, validated first; evaluate steps rejected), `substitutions?`, `step_timeout_ms?`, `stop_on_error?` (default true) |
| `browser_capture_frames` | READ | `session_id`, `duration_ms?` (100–30000), `max_frames?` (≤300), `quality?`, `max_width?`, `max_height?`; timed JPEG frame bundle, not an encoded video |
| `browser_save_profile` | ADMIN | `session_id`, `name` |
| `browser_checkpoint_session` | ADMIN | `session_id`, `name?`, `ttl_seconds?` (60–2592000, default 7 days); captures tabs + active tab, cookies/localStorage, emulation, dialog/popup policy, route rules to a per-owner 0600 file (max 32/owner, 8 MiB); returns metadata with redacted URLs |
| `browser_list_checkpoints` | – | `owner?` (default `mcp-agent`); metadata only, expired pruned, corrupt flagged |
| `browser_restore_checkpoint` | – | `checkpoint_id`, `owner?`, `mode?`, `permission?` (default INTERACT, never from the checkpoint), `isolation?`; new session, works after server restart, report lists warnings |
| `browser_delete_checkpoint` | – | `checkpoint_id`, `owner?` |

Checkpoints are opt-in session persistence: typed text, dialog prompt
text, browser permission grants and response-body capture are never
persisted (body capture is off after restore), and fulfill route
bodies/headers are dropped at capture (restored with an empty body and
only `content-type`; counted in the metadata and restore warnings).
Tab URLs re-navigate under the current SSRF policy on restore.

### Test emulation and cookies

Emulation is for testing your own sites as they render at other
viewports, locales and timezones (the DevTools device-mode
mechanism). It is not anti-detection/stealth tooling.

| Tool | Permission | Arguments |
|---|---|---|
| `browser_set_emulation` | INTERACT | `session_id`, `emulation` (below) |
| `browser_get_emulation` | READ | `session_id` |
| `browser_get_cookies` | NETWORK | `session_id`, `urls?` (omit for all cookies) |
| `browser_set_cookie` | NETWORK | `session_id`, `cookie` (`name`, `value`, `url?`/`domain?`, `path?`, `secure?`, `http_only?`, `same_site?`, `expires?`) |
| `browser_delete_cookies` | NETWORK | `session_id`, `name`, `url?`, `domain?`, `path?` |
| `browser_clear_storage` | NETWORK | `session_id` (cookies + local/session storage for the active origin) |
| `browser_export_storage_state` | ADMIN | `session_id`; Playwright `storageState` JSON (cookies + per-origin localStorage) — a credential |
| `browser_import_storage_state` | NETWORK | `session_id`, `storage_state`; returns counts only |

The `emulation` object (also accepted by `browser_launch`) is a
partial update — present fields merge into the session state, new
tabs inherit it, and `{"clear": true}` resets every override:

```json
{
  "viewport": {"width": 390, "height": 844, "device_scale_factor": 3, "mobile": true, "touch": true},
  "locale": "de-DE",
  "timezone": "Europe/Berlin",
  "geolocation": {"latitude": 52.52, "longitude": 13.405, "accuracy": 10},
  "user_agent": "MyTestAgent/1.0"
}
```

Bounds: viewport 100–8192 px per side, scale factor 0.1–5, locale a
BCP 47 tag, timezone an IANA name, latitude/longitude in range,
user agent ≤512 chars. Setting geolocation also grants the
`geolocation` permission scoped to the session (its browser context
in context mode). Locale/timezone/user-agent overrides apply to
pages loaded after the change — reload the current page to see them
there. Cookie values are credentials: they are returned to the
caller but never written to logs or the action trace.

### Playwright storage state and HAR import

`browser_export_storage_state` returns the Playwright
`context.storageState()` shape exactly — `{"cookies": [...],
"origins": [{"origin", "localStorage": [{"name", "value"}]}]}` —
with session cookies as `expires: -1`. Export is ADMIN, like saving
an auth profile, and the document is a credential: handle it like a
password file. `sessionStorage` and IndexedDB are never exported.
localStorage is captured from open top-level tabs (plus retained
imported origins with no open tab); origins navigated away from are
not retained, so export while the relevant tabs are open.

Import (`browser_launch` `storage_state`, mutually exclusive with
`profile`, or `browser_import_storage_state` on a live session)
validates the untrusted document strictly before applying anything:
exact fields only (a `sessionStorage`/`indexedDB` claim is rejected,
not dropped), caps of 8 MiB serialized / 2,000 cookies / 128 origins
/ 10,000 localStorage entries / 4 MiB of localStorage bytes, RFC 6265
cookie names, canonical origins, `sameSite: "None"` and
`__Secure-`/`__Host-` prefix rules, no duplicates. Cookies are set
immediately and verified against the browser's cookie store;
localStorage is applied on navigation to each origin in current and
future tabs (mirrored into matching open tabs) and the app's own
later changes are preserved. Values are never logged or traced;
import returns counts only.

`browser_import_har` turns a HAR 1.1/1.2 recording into exact-URL
fulfill route rules for mocking. Only GET entries import (route
rules match URL only, so other methods are skipped and counted, as
are duplicates, non-UTF8 or oversized bodies, unsupported statuses,
and entries shadowed by existing rules); the whole document is
validated first (8 MiB, 1,000 entries, 256 KiB per body / 4 MiB
total, 64-rule session cap) and import is atomic. Sensitive
response headers (`Authorization`, `Cookie`, `Set-Cookie`, API-key/
token-like names) and framing headers are dropped and counted;
bodies and header values never appear in the report, rule list, or
trace. `url_pattern` filters entries by anchored glob;
`not_found: "abort"` appends an abort rule for unmatched requests
instead of the default fallback to the network (which stays
SSRF-policy-checked).

## Locator object

At least one field; several fields are tried in this fixed order:
`ref`, `css`, `test_id`, `label`, `placeholder`, `role`, `accessible_name`,
`xpath`, `text`. Coordinates are accepted for coordinate clicks.

```json
{ "locator": { "role": "button", "text": "Sign in" } }
```

## Example exchange

```json
{"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":"2025-06-18","capabilities":{},"clientInfo":{"name":"agent","version":"1"}}}
{"jsonrpc":"2.0","id":2,"method":"tools/call","params":{"name":"browser_launch","arguments":{"owner":"agent","permission":"NETWORK"}}}
{"jsonrpc":"2.0","id":3,"method":"tools/call","params":{"name":"browser_navigate","arguments":{"session_id":"ses_…","url":"https://example.com"}}}
```

Response for `browser_navigate`:

```json
{"jsonrpc":"2.0","id":3,"result":{"content":[{"type":"text","text":"{\"url\":\"https://example.com/\",\"title\":\"Example Domain\"}"}],"isError":false}}
```

## Transport and authentication

- stdio: the caller owns the process, so no extra authentication is needed;
  permission levels still apply per session.
- HTTP transport (planned): bearer authentication, per-session authorization,
  rate limits and audit logging before it is exposed beyond loopback.
