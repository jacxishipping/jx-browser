# REST and WebSocket API

`jx-browser serve` exposes the same browser operations as the MCP server over
HTTP, plus a WebSocket event stream. It is built for local agents and SDKs that
prefer a network interface over stdio.

```bash
jx-browser serve --addr 127.0.0.1:8080 --token "$JX_API_TOKEN"
```

- `--addr` defaults to `127.0.0.1:8080`.
- `--token` (or `JX_API_TOKEN`) is required for every `/v1` route. Serving on a
  non-loopback address without a token is refused.
- `--no-sandbox` and `--executable` are accepted like the other commands.
- There is no native TLS (deliberate: no TLS dependency in the binary):
  terminate it in front (reverse proxy) if the service is ever reachable
  beyond loopback, list the proxy in `trusted_proxies`, and set
  `require_forwarded_https` — see docs/deployment/linux.md.

Requests authenticate with `Authorization: Bearer <token>`. `X-Agent` names the
calling agent for the permission system (default `api-client`); the token, not
that header, is the security boundary.

WebSocket clients (and any browser page) may instead pass `?token=<token>`,
because a browser cannot set headers on a WebSocket handshake. Prefer the header
where you can: URLs end up in logs and history.

## Rate limits, audit, live token rotation

Every gated route (`/v1/*`, `/metrics`, `/json/*`, WebSocket upgrades)
passes a hardening gate; `/health`, `/ready` and the static viewer are
exempt. Token buckets (config `rate_limit`, defaults in
`jx-browser.example.json`): per authenticated principal (3000/min,
burst 300; a scoped token's `rate_limit_per_minute`/`rate_limit_burst`
intersect, stricter wins), per client IP (6000/min, burst 600), and a
failed-auth brake per IP (30/min, burst 10) after which failures answer
`429` instead of `403`. Refusals are explicit: `429` with `Retry-After`
and `retry_after_ms`. `0` disables a bucket. Counters:
`jx_rate_limited_total{scope}`, `jx_auth_failures_total` in `/metrics`.

Client IP comes from the TCP peer. `X-Forwarded-For` /
`X-Forwarded-Proto` are believed **only** when the peer is in
`trusted_proxies` (IPs/CIDRs); otherwise clients cannot spoof their
source. With `require_forwarded_https`, a trusted proxy reporting
plain `http` is refused.

The audit log records who/what/when/outcome for REST, WebSocket and
MCP calls — route templates, never bodies, headers, tokens, typed
text or raw URLs. Bounded ring (default 1000) plus optional JSONL
file (`audit.file`, `0600`, rotated at `audit.file_max_bytes`).
Read it via `GET /v1/admin/audit` (operator/ADMIN only) or the MCP
`browser_get_audit_log` tool.

Token rotation/revocation needs no restart: edit the config file the
server was started with (`JX_BROWSER_CONFIG`), then
`POST /v1/admin/reload-config` (or MCP `browser_reload_config`).
Tokens, rate limits, trusted proxies, audit and usage quotas swap
atomically after full validation — a broken edit changes nothing.
Revoked principals' live sessions are closed; rotated credentials
stop working immediately while their sessions continue. Sections
that need a restart are named in the report's `requires_restart`.

## Live viewer

Open `http://127.0.0.1:8080/` in a browser for a built-in viewer: paste the token,
pick a session and watch its live screencast. The page is static and open; it
asks for the token itself and talks to the same API.

## Routes

| Method | Path | Operation |
|---|---|---|
| GET | `/health` | Liveness (no auth) |
| GET | `/v1/status` | Version, uptime, sessions |
| GET | `/v1/sessions` | List sessions |
| POST | `/v1/sessions` | Launch a session (`{"owner", "mode"?, "permission"?, "profile"?, "storage_state"?, "isolation"?, "emulation"?}`; `storage_state` is a Playwright storage state, mutually exclusive with `profile`) |
| GET | `/v1/sessions/{id}` | One session's info, tabs and `usage` counters |
| GET | `/v1/sessions/{id}/usage` | Usage counters + quota (counts/bytes only) |
| GET | `/metrics` | Prometheus exposition incl. per-owner usage gauges and hardening counters (auth) |
| GET | `/v1/admin/audit?limit=&since_seq=` | Content-free audit log (**operator/ADMIN only**) |
| POST | `/v1/admin/reload-config` | Live-reload the startup config file (**operator/ADMIN only**) |
| DELETE | `/v1/sessions/{id}` | Close a session |
| POST | `/v1/sessions/{id}/navigate` | `{"url"}` |
| POST | `/v1/sessions/{id}/back` | History back |
| POST | `/v1/sessions/{id}/forward` | History forward |
| POST | `/v1/sessions/{id}/reload` | Reload |
| GET | `/v1/sessions/{id}/url` | Current URL |
| GET | `/v1/sessions/{id}/title` | Page title |
| GET | `/v1/sessions/{id}/text` | Visible text (`selector?`, `frame_id?` query params) |
| GET | `/v1/sessions/{id}/dom?selector=` | Serialized HTML and its size |
| GET | `/v1/sessions/{id}/compact` | Compact page (`max_elements`, `include_hidden`, `include_hrefs`, `format=json\|markdown`, `frame_id?`; `since` diffs main-frame only) |
| GET | `/v1/sessions/{id}/a11y` | Accessibility tree |
| GET | `/v1/sessions/{id}/elements` | Interactive elements (`element_type`, `text`, `visible_only`, `limit`, `frame_id?`) |
| GET | `/v1/sessions/{id}/aria-snapshot?max_nodes=` | Compact ARIA snapshot text (role/name/state, bounded) |
| GET | `/v1/sessions/{id}/links` | Links |
| GET | `/v1/sessions/{id}/forms` | Forms |
| POST | `/v1/sessions/{id}/extract` | `{"fields": [...], "frame_id"?}` — declarative structured extraction (same schema/semantics as MCP `browser_extract`); returns `{data, errors}` |
| GET | `/v1/sessions/{id}/form-schema` | Form schema discovery (`frame_id?` query); current values never included (same semantics as MCP `browser_get_form_schema`) |
| POST | `/v1/sessions/{id}/fill-form` | `{"values": {...}, "dry_run"?, "submit"?, "form_index"?, "frame_id"?}` — prevalidated multi-field fill, per-field errors, nothing mutates on error; file fields require DOWNLOAD (same semantics as MCP `browser_fill_form`) |
| GET | `/v1/sessions/{id}/tabs` | Tabs |
| GET | `/v1/sessions/{id}/frames` | Frames of the active tab (id, parent_id, name, redacted url, main, depth) |
| POST | `/v1/sessions/{id}/click` | `{"locator": {...}, "frame_id"?}` |
| POST | `/v1/sessions/{id}/fill` | `{"locator": {...}, "text", "frame_id"?}` |
| POST | `/v1/sessions/{id}/type` | `{"locator": {...}, "text"}` |
| POST | `/v1/sessions/{id}/press` | `{"key"}` |
| POST | `/v1/sessions/{id}/scroll` | `{"selector"?, "dx"?, "dy"?}` |
| POST | `/v1/sessions/{id}/select` | `{"locator": {...}, "value"}` |
| POST | `/v1/sessions/{id}/double-click` | `{"locator": {...}}` |
| POST | `/v1/sessions/{id}/check` / `/uncheck` | `{"locator": {...}}` |
| POST | `/v1/sessions/{id}/drag` | `{"source": {...}, "target": {...}}` (locators; both visible together) |
| POST | `/v1/sessions/{id}/upload` | `{"locator": {...}, "files": [paths]}` — DOWNLOAD permission; max 32 regular files, 512 MiB each; input may be hidden |
| POST | `/v1/sessions/{id}/screenshot` | `{"format"?, "quality"?, "full_page"?, "element"?, "locator"?, "clip"?}`; returns base64 |
| POST | `/v1/sessions/{id}/pdf` | PDF options (inches; see MCP `browser_pdf`); returns `{mime_type, bytes, data}` base64. Headless only |
| POST | `/v1/sessions/{id}/evaluate` | `{"expression"}` — ADMIN only, bounded expression/result; returns `{"value"}` |
| GET | `/v1/sessions/{id}/network` | Recorded network events |
| GET | `/v1/sessions/{id}/console` | Console ring: `?level=&limit=&since_seq=&clear=true`; returns `{logs, dropped, total, next_seq}` (bounded, URLs scrubbed) |
| GET | `/v1/sessions/{id}/a11y-audit` | Accessibility subset audit (not a WCAG verdict): `?max_findings=&frame_id=` |
| GET | `/v1/sessions/{id}/clipboard` | Read clipboard text (ADMIN; ≤256 KiB, never logged) |
| POST | `/v1/sessions/{id}/clipboard` | `{"text": ...}` write clipboard (INTERACT, ≤256 KiB, never logged) |
| POST | `/v1/sessions/{id}/wait` | `{"kind": "selector\|text\|url\|load_state\|frame", ...} (`frame`: `frame_id?`, `url_pattern?`)` (same fields as the MCP wait tools; bounded `timeout_ms`) |
| POST | `/v1/sessions/{id}/dialog-policy` | `{"policy": "accept\|dismiss", "prompt_text"?}` |
| GET | `/v1/sessions/{id}/dialogs` | Recent dialogs + current policy |
| GET | `/v1/sessions/{id}/downloads` | Download filename/bytes/state (no paths) |
| POST | `/v1/sessions/{id}/tabs/focus` | `{"tab_id"}` — make a tab active |
| GET | `/v1/sessions/{id}/popups` | Popup records with opener (pending popups adopted as tabs) |
| POST | `/v1/sessions/{id}/popups/wait` | `{"since_seq"?, "url_pattern"?, "timeout_ms"?}` — wait for and adopt the next popup |
| POST | `/v1/sessions/{id}/popup-policy` | `{"policy": "allow\|auto_close"}` |
| GET | `/v1/sessions/{id}/tab-events` | Bounded tab lifecycle event log |
| POST | `/v1/sessions/{id}/takeover` | `{"reason": "captcha\|login\|2fa\|other", "message"?, "timeout_ms"?}` — agent requests a human (INTERACT); 409 while one is already awaiting |
| GET | `/v1/sessions/{id}/takeover` | Takeover state + audit trail |
| POST | `/v1/sessions/{id}/takeover/wait` | `{"timeout_ms"?}` — block until done/cancelled/timeout (bound returns awaiting state) |
| POST | `/v1/sessions/{id}/takeover/input` | `{"event": {...}}` — human mouse/keyboard event; **operator token or ADMIN-ceiling scoped token only**, only while `awaiting_human` |
| POST | `/v1/sessions/{id}/takeover/complete` | `{"outcome": "done\|cancelled", "seq"?}` — human marks finished; same operator/ADMIN rule |
| POST | `/v1/sessions/{id}/watches` | `{"kind": "locator\|text\|url", ...}` — start a page-change watch (NETWORK; same fields/semantics as MCP `browser_start_watch`); 201 |
| GET | `/v1/sessions/{id}/watches` | Watches + retained change events + webhook counters |
| POST | `/v1/sessions/{id}/watches/{watch_id}/wait` | `{"since_seq"?, "timeout_ms"?}` — block for the next change event |
| DELETE | `/v1/sessions/{id}/watches/{watch_id}` | Stop a watch (NETWORK; events stay readable) |
| GET | `/v1/sessions/{id}/permissions` | Browser permissions set in this session |
| POST | `/v1/sessions/{id}/permissions` | `{"permission", "setting": "granted\|denied\|prompt", "origin"?}` (ADMIN) |
| DELETE | `/v1/sessions/{id}/permissions` | Reset all DevTools-set permissions (ADMIN) |
| GET | `/v1/sessions/{id}/emulation` | Current test-emulation state |
| POST | `/v1/sessions/{id}/emulation` | Set emulation overrides (partial merge; `{"clear": true}` resets) |
| GET | `/v1/sessions/{id}/cookies?url=` | Session cookies (all, or for `url`); NETWORK permission |
| POST | `/v1/sessions/{id}/cookies` | Set one cookie (`{"name", "value", ...}`); NETWORK permission |
| DELETE | `/v1/sessions/{id}/cookies` | Delete cookies by `{"name", "url"?, "domain"?, "path"?}`; NETWORK permission |
| POST | `/v1/sessions/{id}/clear-storage` | Clear cookies + web storage for the active origin; NETWORK permission |
| GET | `/v1/sessions/{id}/storage-state` | Export Playwright storage state (cookies + per-origin localStorage); ADMIN session, result is a credential |
| POST | `/v1/sessions/{id}/storage-state` | Import Playwright storage state `{"storage_state": {...}}` (strictly validated; NETWORK); returns counts |
| GET | `/v1/sessions/{id}/har` | Network HAR 1.2 export (redacted) |
| POST | `/v1/sessions/{id}/har/import` | Import HAR as exact-URL fulfill route rules `{"har": {...}, "url_pattern"?, "not_found"?}` (NETWORK; GET entries only, sensitive headers dropped, bodies not echoed) |
| GET | `/v1/sessions/{id}/trace` | Action trace bundle |
| GET | `/v1/sessions/{id}/recording` | Recording export: replayable steps + generated TS/Python SDK code and Playwright tests (`playwright_typescript`/`playwright_python`/`pytest`, waits as `expect` assertions; placeholders, never sensitive values); NETWORK permission |
| POST | `/v1/sessions/{id}/replay` | `{"steps": [...], "substitutions"?, "step_timeout_ms"?, "stop_on_error"?}`; validated step vocabulary only, evaluate steps rejected; upload steps need DOWNLOAD |
| POST | `/v1/sessions/{id}/capture-frames` | Timed JPEG frame bundle (not an encoded video); bounded duration/frames/size |
| POST | `/v1/sessions/{id}/profile` | Save named auth profile |
| GET | `/v1/profiles?owner=` | List saved auth profiles |
| POST | `/v1/sessions/{id}/baselines` | Capture named visual baseline `{"name"}` (INTERACT session; owner-scoped 0600 file, max 64/owner) |
| POST | `/v1/sessions/{id}/visual-diff` | Pixel-diff current viewport vs baseline `{"name","threshold"?,"max_diff_ratio"?,"mask_selectors"?,"include_diff_image"?}` (READ); region boxes + ratio, dimension mismatch explicit |
| GET | `/v1/baselines` | List the authenticated owner's visual baselines (metadata only) |
| DELETE | `/v1/baselines/{name}` | Delete one of the owner's visual baselines |
| POST | `/v1/sessions/{id}/checkpoint` | Checkpoint session for resume after restart (`{"name"?, "ttl_seconds"?}`; ADMIN session; per-owner 0600 credential file, max 32/owner) |
| GET | `/v1/checkpoints` | List the authenticated owner's checkpoints (metadata, redacted URLs) |
| POST | `/v1/checkpoints/{id}/restore` | Restore into a new session (`{"mode"?, "permission"?, "isolation"?}`; scoped tokens get ceiling/quota/domains/TTL as at launch) |
| DELETE | `/v1/checkpoints/{id}` | Delete one of the owner's checkpoints |
| GET | `/v1/sessions/{id}/page-errors?clear=true` | Page errors (exceptions + Log errors, bounded, redacted) |
| POST | `/v1/sessions/{id}/routes` | Add route rule `{"pattern","action":"fulfill\|abort\|continue","status"?,"headers"?,"content_type"?,"body"?,"error_reason"?}` (NETWORK) |
| GET | `/v1/sessions/{id}/routes` | List route rules (NETWORK; bodies not echoed) |
| DELETE | `/v1/sessions/{id}/routes` | Clear all route rules (NETWORK) |
| DELETE | `/v1/sessions/{id}/routes/{rule_id}` | Remove one route rule (NETWORK) |
| GET | `/v1/sessions/{id}/body-capture` | Response-body capture state (NETWORK) |
| POST | `/v1/sessions/{id}/body-capture` | `{"enabled": bool, "max_body_bytes"?}` — opt-in, off by default (NETWORK) |

Route patterns are anchored URL globs (`*`/`?`, `\` escapes the next
character); first match wins.
Fulfill/abort answer locally without network access; continue is still
SSRF-policy-checked per request and cannot allowlist private
addresses. Policy and rules also cover service-worker/worker requests
(auto-attached and armed before release). Body capture stores
text/JSON/XML response bodies only, capped per body (default 64 KiB,
hard cap 256 KiB) and at 4 MiB total per page, in network events and
HAR `content.text`.
| WS | `/v1/events` | Server event stream |
| WS | `/v1/sessions/{id}/screencast` | Live JPEG frames of the active page |

A locator is any combination of `css`, `xpath`, `text`, `role`,
`accessible_name`, `label`, `placeholder`, `test_id`, `ref` (from a previous
snapshot) or `coordinates` `[x, y]`.

Test emulation (`emulation` at launch or via the emulation route)
sets viewport/device metrics, locale, timezone, geolocation and
user-agent overrides for testing your own sites at other sizes and
locales — the DevTools device-mode mechanism, not anti-detection.
Fields merge partially, new tabs inherit them, `{"clear": true}`
resets all, and geolocation grants the `geolocation` permission
scoped to the session. Cookie values are credentials: returned to
the caller, never logged.

## Errors

Errors are JSON with an HTTP status that reflects the engine's error kind:

```json
{ "error": { "kind": "not_found", "message": "no session ses_..." } }
```

`400` invalid argument, `403` permission denied or bad credential,
`404` unknown session/element or route, `405` wrong method,
`429` resource exhausted (session/connection cap), `502` navigation
failed, `503` browser unavailable, `504` timeout. `kind` is the stable
snake_case error category (`invalid_argument`, `permission_denied`,
`resource_exhausted`, …).

`GET /health` is liveness (process up). `GET /ready` additionally
checks the configured Chromium binary exists. Both report the binary
`version`; `/v1/status` reports `version` and `api_version` plus
sessions, warm-pool size, and event subscribers.

Authentication: `Authorization: Bearer <credential>` on every `/v1`
route. A `?token=` query parameter is accepted **only** on WebSocket
upgrades (browsers cannot set headers there) — never on plain HTTP,
where it would leak into logs. Cross-origin `Origin` headers are
rejected, and without a configured credential the `Host` must be
loopback (DNS-rebinding guard). `x-agent` identifies the calling agent
for ownership checks within the single tenant the credential defines;
it is coordination identity, not a separate authentication factor.

## WebSocket events

`/v1/events` upgrades after token auth. The server sends an unmasked text frame
per event:

```json
{"event": "hello", "api": "1.0"}
{"event": "session.created", "session_id": "ses_..."}
{"event": "request", "method": "GET", "path": "/v1/status", "status": 200, "at_ms": 12}
```

Clients may send ping frames; the server replies with pong and closes on a
close frame.

## Live screencast

`/v1/sessions/{id}/screencast` upgrades to WebSocket and streams the active
page as JPEG images using CDP `Page.startScreencast`:

1. The server sends a text frame `{"event":"screencast.started","format":"jpeg",...}`.
2. Each following **binary** frame is one complete JPEG image (starts with
   `FF D8`). Frames are acknowledged internally so the stream keeps flowing.
3. Frames are produced when the page paints, so an idle page sends little; drive
   the page (navigate, click, scroll) to see motion.
4. Send a close frame (or drop the socket) to stop; the server calls
   `Page.stopScreencast` and releases the session.

```js
const ws = new WebSocket(`ws://127.0.0.1:8080/v1/sessions/${id}/screencast`);
ws.binaryType = "arraybuffer";
ws.onmessage = (m) => {
  if (typeof m.data === "string") return console.log(JSON.parse(m.data));
  const blob = new Blob([m.data], { type: "image/jpeg" });
  document.querySelector("img").src = URL.createObjectURL(blob);
};
```

Note: browsers cannot set an `Authorization` header on a WebSocket handshake;
when calling from a browser page use a short-lived token in a query parameter or
proxy through your own backend. Native clients (Node, Python, Rust) can send the
header normally.

## Example

```bash
curl -s -H "Authorization: Bearer $JX_API_TOKEN" \
     -H 'Content-Type: application/json' \
     -d '{"url":"https://example.com"}' \
     http://127.0.0.1:8080/v1/sessions

# -> {"id":"ses_...","owner":"api-client",...}
curl -s -H "Authorization: Bearer $JX_API_TOKEN" \
     "http://127.0.0.1:8080/v1/sessions/ses_.../compact?format=markdown"
```

## Raw CDP endpoint (Browserless-compatible)

Opt-in via `"cdp_endpoint_enabled": true` in config (default off).
Requires the default `"cdp_transport": "tcp"`: with
`"cdp_transport": "pipe"` Chromium has no DevTools socket to proxy,
config validation rejects the combination, and this endpoint
refuses pipe sessions. Session listings report `transport`.
Existing Puppeteer/Playwright code then works against `serve` by
changing only the endpoint:

```js
// Puppeteer
const browser = await puppeteer.connect({
  browserWSEndpoint: "ws://127.0.0.1:8080/cdp?token=$JX_API_TOKEN",
});
// or discovery style:
const browser2 = await puppeteer.connect({
  browserURL: "http://127.0.0.1:8080?token=$JX_API_TOKEN",
});

// Playwright
const browser3 = await chromium.connectOverCDP("http://127.0.0.1:8080", {
  headers: { Authorization: "Bearer $JX_API_TOKEN" },
});
```

Semantics:

- `GET /cdp` (WebSocket upgrade) launches a fresh session; disconnect
  (or `Browser.close`) closes it. `GET /json/version` launches an
  ephemeral session and returns its `webSocketDebuggerUrl` at
  `/v1/sessions/{id}/cdp`; that session likewise closes on disconnect.
  Connect promptly — an unconnected ephemeral session is subject to
  idle suspension/reaping like any other.
- `GET /v1/sessions/{id}/cdp` attaches to a managed session (create it
  via `POST /v1/sessions`, optionally with `"mode"`/`"permission"`).
  The session survives disconnect; `Browser.close` is refused there —
  `DELETE` the session instead. With `x-agent` set, the caller must
  own the session.
- Auth is the API credential, as `Authorization: Bearer` or, for
  Browserless-style clients, `?token=` on these routes only. Prefer
  the header; query strings leak into proxy logs.
- Messages up to 64 MiB are proxied verbatim to Chromium's
  browser-level DevTools endpoint. Playwright's own protocol
  (`chromium.connect()`, non-CDP) is not supported.

**Security:** raw CDP is full control of the session, and Fetch SSRF
interception is disabled while a CDP client is attached (two Fetch
clients on one target would stall each other). Treat the credential
as browser-admin, keep the endpoint off unless you need Puppeteer/
Playwright compatibility, and terminate TLS in front off-loopback.

## Usage accounting and quotas

Every session carries cumulative counters, returned in session info
(`usage`) and from `GET /v1/sessions/{id}/usage` /
`browser_get_usage` / SDK `usage()`: countable actions (total and by
type; status/usage/close are exempt), errors, returned payload bytes
(snapshot = DOM/accessibility/aria/elements/text, compact, screenshot
and PDF decoded sizes), network requests/responses/failures and bytes
(in = CDP `encodedDataLength` wire bytes; out = request-body bytes
only, headers not counted), duration, current/peak tabs. Counters
record counts and sizes only — never URLs, text, headers or bodies.
Network totals cover all tabs including closed ones and survive
clearing the network log.

Quotas are per session, checked before an operation runs, and refuse
with `resource_exhausted` (HTTP 429):

- `max_actions_per_session` — further countable operations refused
  once reached.
- `max_snapshot_bytes_per_session` — further snapshot-class reads
  (DOM/accessibility/elements/compact/text) refused once returned
  snapshot+compact bytes reach it. One response may cross the cap;
  the next snapshot read is refused.

Set them globally in config, per scoped token
(`api_tokens[].max_actions_per_session` /
`max_snapshot_bytes_per_session`; intersected with the global values,
stricter wins), or both. Status, usage and close are never
quota-blocked, so an exhausted session stays inspectable and
closable. Raw-CDP clients bypass per-operation accounting (trusted
operator surface); their network traffic is still recorded.

`/metrics` additionally exposes per-owner gauges
(`jx_owner_sessions`, `jx_owner_actions`, `jx_owner_errors`,
`jx_owner_snapshot_bytes`, `jx_owner_compact_bytes`,
`jx_owner_screenshot_bytes`, `jx_owner_pdf_bytes`,
`jx_owner_network_requests`, `jx_owner_network_bytes_in`,
`jx_owner_network_bytes_out`, `jx_owner_duration_ms`,
`jx_owner_tabs_peak`), summed over live sessions — they decrease
when a session closes, hence gauges. Owner-label cardinality is
bounded by `max_concurrent_sessions` (<= 256).
