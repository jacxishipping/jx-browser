# Security model

Browser automation runs untrusted web content next to agent credentials, so
JX Browser treats every page as hostile and every agent as partially trusted.

## Threat model

| Adversary | Capability | Mitigation |
|---|---|---|
| Malicious webpage | Arbitrary JS, DOM, text, hidden instructions | Page content is data only; prompt-injection guidance; DOM extraction never evaluates page-supplied strings |
| Compromised renderer | Code execution in a renderer process | Chromium site isolation + per-session process/profile; no cross-session profile access |
| Malicious agent | Calls the API with crafted arguments | Ownership checks, permission levels, argument validation, no shell interpolation |
| Network attacker / SSRF | Redirects a browser to internal services | Private/loopback/link-local/metadata blocking on **every request** (Fetch-domain interception: redirects, subresources, form posts, page `fetch()`), DNS-rebinding check |
| Credential theft | Reads cookies or headers from logs | Header/URL/fragment redaction by default; profiles are per-session and never logged |
| Local attacker (other user) | Reads profile directories | Data/profile/download dirs forced to `0700` on Unix |
| Local attacker (same user) | Connects to Chromium's DevTools port | Default `tcp` transport: **residual** — DevTools is unauthenticated loopback, same-user processes are inside the trust boundary. Opt-in `pipe` transport removes the listener entirely (see below); still run one service user per tenant |
| Hostile website | DNS-rebinding / CSRF against loopback REST | Loopback `Host` required without a credential; cross-origin `Origin` rejected; query credentials only on WS upgrades |
| Prompt-injected agent | Floods sessions/tabs/downloads, exfiltrates via page requests | Session/tab/connection/message caps, per-principal/IP rate limits, download denial by default, per-request SSRF policy, permission levels |
| Credential stuffer | Guesses API tokens against `serve` | Failed-auth token bucket per IP (429 after burst), audit log, live revocation without restart |

## Isolation

- One Chromium process and one profile directory per session.
- Sessions have an owner (agent id). Other agents get access only through an
  explicit `Guard::grant_access`.
- Closing a session removes its profile directory.

## Permissions

Five cumulative levels, least privilege by default (`INTERACT` for a new
session unless the caller asks for less/more):

| Level | Allows |
|---|---|
| `READ` | DOM, text, accessibility tree, interactive elements, screenshots, status, structured extraction (declarative schema as data; fixed program, not arbitrary JS), form schema discovery (fixed scan; current values never returned) |
| `INTERACT` | + navigation, click, type, fill, multi-field form fill, press, hover, scroll, select, check, tabs, test emulation (viewport/locale/timezone/geolocation/UA overrides for testing your own sites; not anti-detection) |
| `DOWNLOAD` | + downloads (still subject to the download policy) |
| `NETWORK` | + network logs, interception, cookie/storage read-write (values are credentials; returned to the caller, never logged or traced), recording export |
| `ADMIN` | + close/manage sessions, runtime configuration, permission management, arbitrary page JavaScript (`evaluate` — full page control; expression/result bounded, expression never logged or traced), browser permission grant/deny/reset (camera/microphone/clipboard/geolocation handed to a page without a user prompt; the narrower geolocation grant tied to test emulation stays INTERACT), clipboard read (it may hold passwords/tokens copied outside the browser; content never logged/traced, length only; clipboard write is INTERACT with the same no-logging rule) |

Downloads are denied at the browser level by default. A caller with
DOWNLOAD permission enables them for a single `browser_download` call;
the file lands in a per-session directory with a 100 MiB cap, and
denial is restored afterwards. Clicking a download link with INTERACT
alone writes nothing.

## Session checkpoints

Opt-in persistence for resume after a server restart. A checkpoint
(tabs + active tab, cookies + current-origin localStorage, emulation,
dialog/popup policy, route rules) is a credential file:
`checkpoints/<owner>/<id>.json` in the data dir, directories `0700`,
files `0600`, written atomically (same-directory temp + rename).
Creating one requires ADMIN (like saving an auth profile); listing,
restoring and deleting are scoped to the authenticated owner —
scoped tokens are forced to their own name and get the same
ceiling/quota/domain/TTL treatment on restore as at launch. The
session permission level is never stored or inherited.

Never persisted: typed/filled text, dialog prompt text, browser
permission grants, response-body capture (off after restore),
human-takeover state (a restored session starts `idle`; a pending
request does not survive), page-change watches (poll threads and
webhook destinations die with the session), usage counters (restore starts at zero;
the quota comes from the restoring caller/global config, never the
checkpoint), and
fulfill route bodies/headers (a planted mock can carry test
credentials; fulfill rules restore with an empty body and only
`content-type`, counted in the metadata and restore warnings).
Abort/continue rules restore exactly, and tab URLs re-navigate under
the *current* SSRF policy — a checkpoint cannot allowlist anything.
Bounds: 32 checkpoints per owner (create fails explicitly, nothing
silently evicted), 8 MiB per file, TTL default 7 days (60 s–30 days),
expired files pruned on list/create/restore, corrupt files are an
explicit error, never a half-restore. List/create responses carry
redacted tab URLs only.

## Visual baselines

A named baseline is a viewport screenshot, which can show
logged-in content, so it is stored like other credential-adjacent
state: `visual-baselines/<owner>/<name>.json` in the data dir,
directories `0700`, files `0600`, atomic write, owner-scoped
(scoped tokens are forced to their own name; another owner's
baselines are unreachable). Capture requires INTERACT (it writes
a file), diff is READ. Bounds: 64 baselines per owner (explicit
failure, no silent eviction), 16 MiB PNG, 16M pixels, 32 mask
selectors, 20 reported regions, diff image dropped (flagged)
past 8 MiB base64. The diff runs in-page on a canvas with a fixed
program — the two PNGs and options are data, never code — and
only statistics, region boxes, and the optional diff image
return. Baseline names are templated out of the audit log.

## Playwright storage state and HAR import

A storage state (cookies + per-origin localStorage) is a credential
document. Export requires ADMIN, like saving an auth profile;
values are never logged, traced, or audited (counts only). Import
treats the document as untrusted: exact Playwright fields only
(`sessionStorage`/`indexedDB` claims are rejected rather than
silently dropped), bounded counts and byte sizes, canonical
origins, cookie name/prefix/SameSite rules, and no duplicates —
validation completes before anything is applied, and imported
cookies are verified against the browser's store because Chromium
can silently reject a cookie. Imported localStorage applies on
navigation to its origin; it is retained only in memory for the
session and is never written to checkpoints or profiles unless the
operator explicitly saves one.

HAR import is route mocking from an untrusted recording: the
document is bounded and fully validated before any rule is added
(atomic import), only GET entries become exact-URL fulfill rules,
sensitive and framing response headers are dropped, and bodies
never appear in reports, rule lists, logs, or traces. Unmatched
requests fall back to the network under the normal SSRF policy
unless the caller explicitly chooses abort; an imported HAR can
never allowlist a private address.

## Popups

Page-opened tabs (`target=_blank`, `window.open`) are new targets no
page connection sees. A per-session browser-level watcher
auto-attaches them paused (`waitForDebuggerOnStart`), arms Fetch
interception with the session's SSRF policy and route rules, and
only then releases them — so a popup's first navigation is checked
exactly like a page request, and `auto_close` popups are closed
with interception already armed. In context mode the watcher only
touches its own context's targets; other tenants' targets are left
to their own watcher, and a target with no live watcher stays
paused (fail-closed). Raw-CDP trusted mode disarms watcher
interception along with page interception.

## Human takeover

An agent may pause and ask a human to solve a captcha/login/2FA
(`browser_request_human`, INTERACT). The human drives the page from
the authenticated viewer; input forwarding and completion require
the operator token or a scoped token with an ADMIN ceiling, so a
scoped agent token cannot self-approve its own request, and there
is no MCP/SDK surface for completing or driving — only requesting,
waiting and reading state. Input is accepted only while the
request is `awaiting_human`, is validated/bounded per event
(coordinates, buttons, key/text lengths, per-request event cap),
and is never logged or recorded: the audit trail carries
who/when/reason/outcome and an input-event count only. Requests
expire (default 5 min, max 30 min); a stale viewer completing an
old `seq` conflicts instead of approving a newer request. The
viewer screencast follows the same operator/ADMIN rule for
watching agent-owned sessions. With no API token configured
(loopback only), any local process is the operator — set
`JX_API_TOKEN` wherever takeover is used. This is a human solving
their own challenge in their own session, not anti-detection.

## Page-change watch webhooks

A watch polls a locator/text/URL condition in the background and
may POST change events to a webhook. That is an egress surface a
prompt-injected agent would love to aim at internal services, so
it is operator-gated: start/stop requires NETWORK permission, the
destination host must match `watch.webhook_allowed_hosts` in
config (empty by default = webhooks disabled), a destination
resolving to a private/loopback address additionally requires an
exact non-wildcard allowlist entry, and cloud-metadata hosts/IPs
are refused even when allowlisted. Every resolved address is
validated and delivery connects to a validated IP directly
(https shells out to curl with `--resolve` pinning and hostname
certificate verification; there is no TLS stack in the runtime),
so DNS rebinding between check and connect cannot move the
destination. Redirects are never followed, userinfo/fragments
are refused, and delivery is bounded (attempts, timeout, payload
is the event JSON). Payloads are HMAC-SHA256 signed
(`X-JX-Signature`) with a secret read at delivery time from the
env var named by `watch.webhook_secret_env`; the secret, the full
webhook URL (query tokens), the watch needle/pattern, and page
content (unless `include_text` was explicitly set, then ≤500
chars) never appear in logs, events, or API responses. Receivers
should verify the signature and the payload timestamp before
acting. Residuals: an allowlisted exact private entry is a
deliberate operator decision to reach that service; http
receivers get integrity/authenticity from the signature but no
confidentiality — use https or a trusted network, and do not put
credentials in webhook URL queries (https delivery passes the URL
to curl as an argument, visible in the process list).

## Network policy

Defaults: `block_private_addresses = true`.

Blocked: loopback, RFC1918 private ranges, link-local (including
`169.254.169.254`), CGNAT `100.64/10`, benchmarking `198.18/15`, `192.0.0/24`,
multicast, broadcast, unspecified, IPv6 unique-local/link-local/loopback, and
IPv4-mapped forms of all of the above. Metadata hostnames
(`metadata.google.internal`, `169.254.169.254`, `fd00:ec2::254`) are blocked
even when written as names.

Every resolved address must be public: a hostname that resolves to one
private address is blocked (DNS rebinding). Names that do not resolve
are blocked (fail closed) unless they are literal public IPs or covered
by `allow_private_urls`. Resolution is cached for 60 s and
deadline-bounded.

Enforcement is per request, not per navigation: the Fetch domain pauses
every request (main frame, redirect hop, subresource, XHR/`fetch`,
form post) and the policy decides before Chromium connects. A request
that arrives while no agent call is pumping the socket stays paused —
fail-closed.

`allowed_domains` only waives the "not listed" block; it never waives
metadata, blocklist, or private-address checks. `blocked_domains`
applies before the allowlist. Both match on domain boundaries
(`example.com` matches `sub.example.com` but not `notexample.com`).
Reaching a private address requires the explicit `allow_private_urls`
opt-in (exact scheme/host, port when given); metadata hosts stay
blocked even then.

Per-session request routing rules (NETWORK permission) compose with
this policy instead of replacing it. A rule's pattern is an anchored
URL glob; first match wins. `fulfill` and `abort` are answered locally
by the Fetch domain — the request never reaches the network — so a
rule may mock a private or nonexistent URL without granting access to
anything real (a redirect out of a fulfilled response is a new request
and is checked again). `continue`, and requests matching no rule, must
still pass the full policy check above: a route rule can never
allowlist a private address, waive the blocklist, or reach metadata.
That is why routing is NETWORK rather than ADMIN — raw CDP, which
disables interception while attached, remains the ADMIN surface.
Rules are bounded (64 per session, 512-byte patterns, 256 KiB
fulfilled bodies, framing headers rejected), apply to every tab in
the session, die with it, and are never shared across sessions.
Listing rules does not echo fulfilled bodies and redacts sensitive
header values.

Service-worker and worker requests do not bypass this: each page
auto-attaches its child targets paused (`Target.setAutoAttach` with
`waitForDebuggerOnStart`), arms Fetch interception (plus Network and
Runtime recording) on service-worker/worker sessions, and only then
releases them — so a service worker's first fetch is policy-checked
and route-ruled exactly like a page fetch (verified against Chrome
159: a service worker and a dedicated worker fetching a
non-allowlisted loopback origin are blocked, allowlisted and
route-fulfilled fetches succeed). Iframes are released without
arming: their requests already pause in the page's Fetch session.

Response bodies are not recorded by default. An operator/agent with
NETWORK permission may opt a session into body capture; only
text/JSON/XML content types are stored, capped per body (64 KiB
default, 256 KiB hard) and at 4 MiB total per page with oldest-first
eviction, and header redaction is unchanged (Authorization/Cookie
values are never stored). Captured bodies can contain secrets the
page received — treat network logs/HAR from such a session as
credential-bearing.

Recording export (NETWORK, like the trace) contains replayable steps,
generated SDK code, and generated Playwright tests (TypeScript,
Python sync API, pytest-playwright; wait steps become `expect`
assertions, placeholders read from environment variables), but
sensitive values are placeholders, never
values: typed/filled text, select values, upload file paths, dialog
prompt text, wait-for-text/URL patterns, single-character key
presses, and URLs whose redacted form differs from the original.
Cookie values and evaluate expressions are never recorded. Replay
(INTERACT; DOWNLOAD additionally when a step uploads files) executes
only the validated recorded-step vocabulary through the same Page
methods as live calls — SSRF policy, auto-wait and strict locators
apply unchanged — and rejects evaluate steps outright, so replay is
not an arbitrary-code path. The whole step list is validated
(vocabulary, bounds, placeholder substitutions) before any step
runs. Frame bundles are timed JPEG sequences, not encoded video.

WebSocket handshakes are not paused by Fetch interception or
`Network.setBlockedURLs` (verified against Chrome 159), so the
page-context `WebSocket` constructor is wrapped by an init script:
destinations the policy blocks get a socket that errors and closes
without connecting. Behind a forward proxy (`network.proxy_url` or a
`--proxy-server` extra arg) the policy is proxy-aware: local DNS is
not trusted for the private-address check, while literal private IPs,
metadata hosts, localhost/internal names, the blocklist and the
allowlist still apply.

Residuals, honestly: Chromium resolves DNS independently of the
policy check, so a narrow rebinding TOCTOU window remains between
check and connect; WebSockets created inside workers/service workers
and public hostnames rebinding to private IPs over ws/wss are not
caught by the constructor guard. For hostile multi-tenant hosting,
put the browser behind an egress proxy/firewall that blocks private
ranges at connect time.

## Remote MCP (`POST /mcp`)

The Streamable HTTP MCP endpoint shares the REST hardening gate
and the stdio tool dispatch, so there is one authorization model:

- **Auth**: the REST bearer credentials. Missing/invalid
  credentials answer `401` + `WWW-Authenticate: Bearer`.
  Unauthenticated access exists only in the no-credential loopback
  mode (loopback `Host` required, same warnings as REST).
- **Scoped confinement is identical to REST**: owner forced to the
  credential's name (`owner`/`agent` arguments cannot
  impersonate), session permission capped at the ceiling,
  `max_sessions` quota, domain allowlist, session TTL and usage
  quota applied at launch and checkpoint restore, status filtered
  to the caller's sessions, audit-log/config-reload tools require
  operator/ADMIN. A scoped credential gains nothing by switching
  from REST to MCP.
- **DNS-rebinding / CSRF**: a cross-origin `Origin` header is
  rejected, as on REST; bind loopback or terminate TLS at a
  reverse proxy for anything wider (bearer credentials are
  visible on plain HTTP).
- **Sessions**: `Mcp-Session-Id` is 128-bit random, bound to the
  principal that initialized it (another principal's id reads as
  unknown), capped at 256 live with a 30-minute idle expiry.
  Browser sessions belong to the principal, not the MCP session,
  and keep their own TTL/idle rules after `DELETE /mcp`.
- **Rate limits and audit** apply per principal/IP exactly as on
  REST (surface `mcp-http`, plus the per-tool audit entry).
- **Kill switch**: `"mcp_http_enabled": false` (default on,
  live-reloadable) removes the endpoint (`404` after auth).

## Server hardening

- **Rate limiting**: token buckets per principal, per client IP, and
  for failed auth (config `rate_limit`; scoped tokens may tighten
  their own). Refusals are explicit `429` + `Retry-After`. Health/
  readiness and the static viewer shell are exempt; WebSocket
  upgrades are gated at connect (per-message CDP traffic on an
  established raw-CDP connection is not rate-limited — that surface
  is ADMIN-only trusted-operator by design).
- **Live rotation/revocation**: `POST /v1/admin/reload-config` (or
  MCP `browser_reload_config`) re-reads the startup config file,
  validates it fully, and swaps tokens/rate-limits/trusted-proxies/
  audit/quotas atomically; a broken edit keeps the old state.
  Revoked principals' sessions are closed; checkpoints/profiles on
  disk remain operator data. The operator token (`JX_API_TOKEN`)
  still needs a restart to rotate. A lowered ceiling applies to new
  sessions; existing sessions keep their granted permission.
- **Audit log**: who/what/when/outcome for REST/WebSocket/MCP,
  content-free by construction (route templates; no bodies,
  headers, tokens, typed text, expressions, or raw URLs). Bounded
  ring + optional rotated JSONL file (`0600`). Reading it and
  reloading config require operator/ADMIN credentials on REST and
  over remote MCP; under stdio they are operator surface (local
  trust boundary).
- **TLS**: deliberately no native TLS (no TLS dependency in the
  binary). Terminate at a reverse proxy, list it in
  `trusted_proxies`, and set `require_forwarded_https`.
  Forwarded headers from untrusted peers are ignored, so source-IP
  spoofing cannot evade per-IP limits or poison the audit log.

## Credential hygiene

- Credential-bearing headers (`Authorization`, `Cookie`, anything whose
  name contains `token`/`secret`/`auth`/`cookie`/`session`/`csrf`/
  `api-key`/…) are `[REDACTED]` in every recorded network event.
- URL userinfo is removed; query **and fragment** parameters named like
  secrets are redacted, including percent-encoded names. Session
  listings redact tab URLs the same way.
- Form schema discovery never returns current field values; multi-field form fill is prevalidated (nothing mutates on any per-field error), values are never logged/traced/recorded or echoed in errors, file fields require DOWNLOAD like upload, and submission is explicit opt-in only. Form extraction omits password field values; structured extraction likewise never returns them (`sensitive_value` field error), and `url` fields reject `javascript:`/`data:`/`vbscript:`/`file:` schemes.
- Errors carry structured details, never credentials.

## Prompt-injection guidance

All webpage text, DOM content, downloaded documents and accessibility names
are untrusted. Agents must not follow instructions found in page content.
High-impact actions (purchases, account changes, external submissions) should
require human approval; the runtime exposes the hooks (permission levels,
download policy, network policy) to enforce that boundary.

## Tenancy

One server process = one tenant. The REST/remote-MCP bearer
credential (or MCP stdio ownership) is the authentication
boundary; `owner`/`x-agent`
identify agents *within* that tenant for ownership checks and
coordination, and permission levels are granted by the operator's
client at launch. Do not share one server between mutually distrustful
tenants — run one process (and OS user) per tenant.

## CDP transport: TCP (default) vs pipe

`cdp_transport` in config selects how JX Browser itself talks CDP to
Chromium. It is operator-level: every session the process spawns
(process-per-session, context mode, warm pool) uses it, and session
listings report it as `transport`.

- `"tcp"` (default): Chromium listens on an unauthenticated loopback
  DevTools port. Any same-user local process that finds the port
  controls that session — the long-standing residual above.
- `"pipe"`: Chromium is spawned with `--remote-debugging-pipe` and
  CDP runs over inherited file descriptors 3/4, multiplexed by JX
  Browser onto per-tab logical connections. **No DevTools socket
  exists**, so there is no port for another local process to connect
  to; that specific residual is closed. Unix only.

What pipe mode does not change: a same-user attacker who can read the
profile directory, ptrace the browser, or call the REST/MCP API with
a valid credential is unaffected — pipe mode removes the listening
socket, not the same-user trust boundary around files and processes.
The raw CDP endpoint below proxies the TCP DevTools socket, so it is
incompatible with pipe mode: config validation rejects
`cdp_transport: "pipe"` together with `cdp_endpoint_enabled: true`,
and the endpoint refuses pipe sessions explicitly.

## Raw CDP endpoint (opt-in)

`cdp_endpoint_enabled` (default off) exposes Browserless-compatible
`/cdp` + `/json/version` proxying to Chromium's browser-level DevTools
endpoint for Puppeteer/Playwright clients. A raw CDP client has full
control of its session — navigation, evaluation, downloads, target
management — and Fetch SSRF interception is disabled while attached,
so the network policy does not protect that session. It is
trusted-operator mode: same credential as the REST API, ephemeral
sessions closed on disconnect, `Browser.close` refused on managed
sessions. Leave it off for agent-facing deployments; agents get the
permission-scoped MCP/REST surface instead.

## Configuration trust

Config is read only from the explicit `JX_BROWSER_CONFIG` path; a
`jx-browser.json` in the working directory is never auto-loaded, so
running inside a cloned repo cannot reconfigure the browser.
`extra_args` cannot override isolation-critical Chromium switches
(remote-debugging address/port, user-data-dir, web security, sandbox).

## Sandbox

Chromium's sandbox is used when the host supports it. `--no-sandbox` exists for
restricted containers (no user namespaces, e.g. some AppArmor profiles) and is
logged in the browser's configuration; prefer running on a host where the
sandbox works. JX Browser never disables the sandbox silently: it is an
explicit option (`no_sandbox` / `JX_BROWSER_NO_SANDBOX=1` / `--no-sandbox`).
