# MCP API

The MCP server runs as `jx-browser mcp start` and speaks JSON-RPC 2.0 over
stdio, one JSON message per line.

Implemented methods: `initialize`, `ping`, `tools/list`, `tools/call`.
Notifications (no `id`) are never answered.

## Tool catalog

Every tool returns MCP content blocks: `{"type":"text","text":"..."}` with
JSON where structured, or `{"type":"image","data":"<base64>","mimeType":"image/png"}`
for screenshots. Tool failures set `isError: true` and the text starts with
`[<error_kind>] message`, e.g. `[permission_denied] ...`.

### Session tools

| Tool | Permission | Arguments |
|---|---|---|
| `browser_launch` | – | `mode?` (`lightweight`/`full`/`headed`), `owner?`, `permission?` |
| `browser_close` | ADMIN | `session_id` |
| `browser_get_status` | READ | `session_id?` (omit for all sessions) |
| `browser_new_tab` | INTERACT | `session_id` |
| `browser_close_tab` | INTERACT | `session_id`, `tab_id` |
| `browser_list_tabs` | READ | `session_id` |

### Navigation and interaction

| Tool | Permission | Arguments |
|---|---|---|
| `browser_navigate` | INTERACT | `session_id`, `url` |
| `browser_back` / `browser_forward` | INTERACT | `session_id` |
| `browser_click` | INTERACT | `session_id`, `locator` |
| `browser_type` | INTERACT | `session_id`, `locator`, `text` |
| `browser_fill` | INTERACT | `session_id`, `locator`, `text` |
| `browser_scroll` | INTERACT | `session_id`, `selector?`, `dx?`, `dy?` |
| `browser_press_key` | INTERACT | `session_id`, `key` |
| `browser_hover` | INTERACT | `session_id`, `locator` |

### Inspection

| Tool | Permission | Arguments |
|---|---|---|
| `browser_get_dom` | READ | `session_id`, `selector?` |
| `browser_get_compact_page` | READ | `session_id` (compact agent representation with actionable refs) |
| `browser_get_accessibility_tree` | READ | `session_id` |
| `browser_get_interactive_elements` | READ | `session_id`, `element_type?`, `text?`, `visible_only?`, `limit?` |
| `browser_extract_text` | READ | `session_id`, `selector?` |
| `browser_extract_links` | READ | `session_id` |
| `browser_extract_tables` | READ | `session_id` |
| `browser_get_console_logs` | READ | `session_id` |
| `browser_get_page_errors` | READ | `session_id`, `clear?` (uncaught exceptions + Log-domain errors, bounded, redacted) |

### Visual, network, downloads

| Tool | Permission | Arguments |
|---|---|---|
| `browser_screenshot` | READ | `session_id`, `format?`, `quality?`, `full_page?`, `element?` |
| `browser_get_network_logs` | NETWORK | `session_id`, `clear?` |
| `browser_add_route_rule` | NETWORK | `session_id`, `pattern`, `action` (`fulfill`/`abort`/`continue`), `status?`, `headers?`, `content_type?`, `body?`, `error_reason?` |
| `browser_list_route_rules` | NETWORK | `session_id` (bodies not echoed, sensitive headers redacted) |
| `browser_clear_route_rules` | NETWORK | `session_id`, `rule_id?` (omit to clear all) |

Route patterns are anchored globs over the whole URL (`*` any sequence,
`?` one character, rest literal, case-sensitive); first match wins,
max 64 rules per session, fulfilled bodies max 256 KiB. `fulfill` and
`abort` are answered locally and never touch the network, so they can
mock private or nonexistent URLs; cross-origin fulfilled responses
still obey CORS, so add `Access-Control-Allow-Origin` when mocking an
API from another origin. `continue` (and no match) must still pass the
SSRF policy — a rule can never allowlist a private address. Routing
is NETWORK, not ADMIN: unlike raw CDP it cannot bypass interception.
| `browser_download` | DOWNLOAD | `session_id`, `locator` |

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
