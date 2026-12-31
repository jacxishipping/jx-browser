# Changelog

All notable changes to JX Browser. Versions are shared across the Rust
workspace and both SDKs; bump them together (workspace `Cargo.toml`,
`packages/typescript-sdk/package.json`, `packages/shared-types/package.json`,
`packages/python-sdk/pyproject.toml`, and the SDK `clientInfo` strings).

## [Unreleased]

Discoverability:

- `llms.txt` for AI crawlers, `CITATION.cff`, code of conduct,
  keyword-rich Cargo/npm/PyPI package metadata, terminal demo image,
  comparison table and star call-to-action in the README, and a
  GitHub Pages documentation site (`docs/index.md` + Jekyll config
  with SEO tag and sitemap).

## [0.7.0] - 2027-01-01

Repository design and SEO:

- New JX Browser logo (browser-window JX mark, light/dark lockups,
  favicon, 1280x640 social preview) in `assets/`, with brand notes.
- README rewritten for discoverability: keyword-led title and intro,
  badges, why/features/use-cases, install and MCP/CLI/TypeScript/Python
  quick starts, architecture, security model, documentation index and
  FAQ; full capability status kept in a collapsible section.
- GitHub issue forms (bug/feature, private security reporting link)
  and a pull-request template encoding the repo rules.

Session startup race fix:

- Session creation now waits bounded (10 s, backoff) for Chromium's
  initial page target to be listed, in both TCP (`/json/list`) and
  pipe (`Target.getTargets`) modes. DevTools can answer before the
  first page target appears, and under parallel startup load that
  gap failed sessions with "browser has no page target" (reproduced
  2/2 full-suite runs on a 4-core host, 3/3 clean after the fix).

Remote MCP (Streamable HTTP):

- `POST /mcp` on `serve` (and the MCP viewer's HTTP surface)
  serves the same 97 tools as stdio, MCP revision 2025-06-18:
  `initialize` issues a principal-bound `Mcp-Session-Id`
  (256 live max, 30-minute idle expiry, `DELETE` terminates,
  expired = `404`), `MCP-Protocol-Version` validated, batching
  refused (removed in this revision), notifications `202`,
  `GET` `405` (no server-initiated messages, so no standalone
  SSE stream), SSE single-event replies for SSE-only clients.
  Auth is the REST bearer model end to end — operator/scoped
  credentials, rate limits, failed-auth brake, Origin
  validation, audit — and scoped confinement in the shared
  dispatch (`crates/jx-mcp`, extracted from the CLI) mirrors REST
  exactly: owner forcing, ceiling, session quota, domains, TTL,
  usage quota, admin-tool gating, status filtering.
  `"mcp_http_enabled": false` disables it (default on,
  live-reloadable). SDKs gain `HttpMcpClient` +
  `JXBrowser.connect(url, credential)`.
  Residuals: no OAuth flow (bearer credentials only, as REST),
  no resumable SSE stream, MCP sessions are in-memory per process.

Wave-7 agent feature pass (four parallel branches, MCP tools 91 → 97):

- Examples + onboarding: runnable TypeScript/Python examples
  (quickstart, extraction, checkpoint, takeover, watch webhook),
  a getting-started guide, install-script CI (including a
  PowerShell fixture test for `install.ps1` — first real run is
  in CI), and GitHub Action pin updates superseding the open
  dependabot PRs (close them after this lands).
- Recording codegen: recording export additionally generates
  Playwright TypeScript (`@playwright/test`), Playwright Python
  (sync API) and pytest-playwright code from the same redacted
  steps/placeholders (waits become `expect` assertions).
  Residual: generated Playwright code is syntax-checked, not
  executed against a real Playwright install.
- Form schema + fill: `browser_get_form_schema` (READ) discovers
  fields/labels/types/options/constraints (shadow-piercing,
  frame-scoped variant; current values never returned), and
  `browser_fill_form` (INTERACT; file fields additionally
  require DOWNLOAD) prevalidates a multi-field fill before any
  mutation. Residual: values are set, not typed as keystrokes,
  so key-event-driven page logic may not fire.
- Visual baselines + diff: `browser_capture_baseline` /
  `browser_list_baselines` / `browser_delete_baseline`
  (INTERACT, owner-scoped files) and `browser_visual_diff`
  (READ) compare the current viewport against a stored baseline
  with an in-page canvas pixel diff and optional masks.
  Residuals: viewport-only (no full-page), pixel-count diff
  (no SSIM/perceptual scoring).

## [0.6.0] - 2026-12-31

Waves 3–6 agent feature passes (MCP tools 58 → 91), detailed below.

Wave-6 agent feature pass (four parallel branches, MCP tools 81 → 91):

- Accessibility + console + clipboard: `browser_a11y_audit`
  (READ) runs a labelled subset of checks — AX-tree unnamed
  interactive controls plus composed-DOM checks (alt text, labels,
  heading order, generic link text, duplicate ids, `lang`,
  positive `tabindex`, aria-hidden focusables, contrast only
  where solid colors make it computable) — with bounded findings
  and totals; it is explicitly not a WCAG verdict. The console
  buffer is now a 500-entry ring with sequence numbers, normalized
  levels, bounded scrubbed text and redacted sources, queryable
  by level/`since_seq`/limit/clear; the result shape changed to
  `{logs, dropped, total, next_seq}` (trace bundle and SDKs
  updated). `browser_clipboard_write` (INTERACT) /
  `browser_clipboard_read` (ADMIN — it may hold copied secrets),
  256 KiB caps, content never logged/traced/recorded; permission
  descriptor names fixed for `Browser.setPermission`
  (`camera`/`clipboard-read`, not the `grantPermissions` enum
  names it rejects), consistent with the permissions API.
  Residual: headless `writeText`/`readText` throw
  `NotAllowedError` even when granted and focused (Chrome 159),
  so a real Ctrl+C/Ctrl+V scratch-textarea fallback backs the
  async API.
- Page-change watching: `browser_start_watch` /
  `browser_list_watches` / `browser_wait_for_change` /
  `browser_stop_watch` (start/stop NETWORK, list/wait READ) poll
  a locator/text/URL condition in the background (250 ms–60 s
  interval, TTL, max 16 active per session); changes become
  events with hashes and state (bounded text only on request).
  Optional webhook POSTs each event HMAC-SHA256 signed, only to
  operator-allowlisted hosts (`watch.webhook_allowed_hosts`;
  private destinations need an exact allowlist entry). Watches
  are not persisted in checkpoints — poll threads and webhook
  destinations die with the session. Residuals: polling, not
  push, so detection latency is the poll interval; webhook
  delivery is best-effort with counted failures.
- Playwright compatibility: `browser_export_storage_state`
  (ADMIN, like save-profile) / `browser_import_storage_state`
  (NETWORK) move Playwright `storageState` JSON in and out, also
  accepted as `storage_state` on launch (mutually exclusive with
  `profile`); the whole document is strictly validated before
  anything applies (exact fields, canonical origins, caps,
  sessionStorage/IndexedDB keys rejected, never silently
  dropped), and imported localStorage applies on navigation in
  current and future tabs. `browser_import_har` (NETWORK) turns
  a HAR 1.1/1.2 document into exact-URL fulfill route rules with
  sensitive/framing headers dropped and counted skip reasons.
  Residuals: export captures localStorage for origins of open
  top-level tabs only (origins navigated away from are not
  retained); HAR import is GET-only with UTF-8 text bodies.
- Locator performance: semantic locator scans use native
  composed traversal (`querySelectorAll` per root, identical
  order and caps), per-evaluate visibility/name/label caches,
  streaming text/accessible-name matching with early exit, and
  O(n) smallest-text filtering; candidate infos are enriched
  only for the chosen element and ambiguous-error examples.
  Heavy corpus fixture (10k composed elements, release, p50):
  role+name 40.3 → ~16.3 ms, accessible_name 101 → ~38.5 ms,
  text 107.3 → ~23.3 ms, label 69 → ~7.6 ms, snapshot
  203.6 → ~110 ms (`docs/benchmarks.md`). Residual:
  accessible-name computation remains the slowest locator path
  on very large pages.

Wave-5 agent feature pass (four parallel branches, MCP tools 78 → 81):

- Distribution: `install.sh` / `install.ps1` download the latest or
  a pinned release binary and verify it against the release
  `SHA256SUMS`, failing closed on missing sums/entry or mismatch,
  installing without sudo/admin; unsupported platforms error
  explicitly. The release workflow now generates a CycloneDX 1.5
  SBOM from `Cargo.lock` (`scripts/generate-sbom.py`, no new
  dependencies) into the artifacts before checksumming, so the
  SBOM is covered by `SHA256SUMS`, and attests build provenance
  for all artifacts. Residuals: attestation is `continue-on-error`
  with a loud warning step — OIDC/attestations support is unproven
  on the release runner until a real release run exercises it
  (verify with `gh attestation verify`); `install.ps1` is
  fixture-reviewed but not executed on a Windows host.
- Structured extraction: `browser_extract` (+ REST `POST /extract`,
  SDK `extract()`, `frame_id`) evaluates a declarative field
  schema (text/number/bool/url/attr/html/table/object/list,
  required, multiple, `max_items`) with a fixed in-page program —
  READ permission, no arbitrary JS, locators pierce open shadow
  roots, per-field errors with JSON paths never fail the call,
  password values never extracted, `url` rejects
  script/data/file schemes. Counted as snapshot bytes for usage
  accounting and quotas. Residual: the result-size cap fails
  closed (explicit error) rather than truncating.
- Real-site corpus + snapshot performance: loopback corpus
  fixtures (SPA re-render, infinite scroll, cookie wall, heavy
  DOM, shadow+iframe, tables/forms) with snapshot/locator/action
  and payload-bound assertions, plus an ignored `corpus_perf`
  timing harness. Snapshot script does one composed-tree
  traversal with a read-only visibility phase, per-parent
  nth-of-type caching, and null fields omitted from the CDP
  payload; heavy fixture (5000 interactive, 2000 cap) snapshot
  p50 2102 ms → ~254 ms, compact 2266 ms → ~241 ms (release,
  loaded host; `docs/benchmarks.md`). Residuals: the corpus is
  simulated, not recorded real sites; the locator scan remains
  the next hot path on very large pages.
- Server hardening: per-principal rate limits, live config reload
  (`browser_reload_config` + REST) for scoped-token
  rotation/revocation (revoked principals' sessions are closed),
  rate limits, trusted proxies, audit and quotas — applied
  atomically, a broken edit changes nothing; a content-free audit
  log (`browser_get_audit_log` + REST) covering gated REST and
  MCP calls including `browser_extract`. Residuals: rotating the
  operator token still requires a restart; raw-CDP connections
  are rate-limited at connect, not per CDP message.

Wave-4 agent feature pass (four parallel branches, MCP tools 70 → 78):

- Shadow DOM: snapshots (compact/interactive), every locator
  strategy except `xpath`, text/link/table extraction, and
  selector/text waits pierce open shadow roots (nested, depth 10);
  strict counting/`nth` span boundaries in composed-tree order,
  refs stay stable inside roots, selectors show the boundary
  (`x-login >> #go`). Recorded shadow actions replay through the
  same locators. Residuals: closed roots are inaccessible by
  platform design — invisible to snapshots/text/locators, though
  Chromium's accessibility tree still names their controls;
  `xpath` does not pierce; a CSS descendant selector spanning a
  boundary (`x-login button`) does not match.
- Session checkpoints: `browser_checkpoint_session` (ADMIN) plus
  list/restore/delete, for resume after a server restart — tabs +
  active tab, cookies + current-origin localStorage, emulation,
  dialog/popup policy, route rules, in per-owner `0600` credential
  files (32/owner, TTL default 7 days). Permission, domains, TTL
  and usage quota come from the restoring caller, never the
  checkpoint; usage counters restart at zero and takeover state
  starts `idle`. Residuals: localStorage is active-origin only;
  fulfill route bodies/headers are dropped on restore (empty body,
  `content-type` only, counted and warned); permission grants and
  body capture are not persisted.
- Usage accounting: `browser_get_usage` plus `SessionInfo.usage`
  (actions by type, errors, returned snapshot/compact/screenshot/
  PDF bytes, network requests/bytes, duration, tabs — counts and
  sizes only), per-session quotas (`max_actions`,
  `max_snapshot_bytes`; global config and scoped-token quotas
  intersect), and per-owner `/metrics` gauges. Status, usage,
  close and takeover wait/state are never quota-blocked.
  Residuals: raw-CDP endpoint traffic bypasses accounting (trusted
  operator surface); owner metrics sum live sessions only, so they
  decrease when a session closes; human viewer input is not
  counted as agent actions.
- Human takeover: `browser_request_human` / `browser_wait_for_human`
  / `browser_get_takeover` — the agent pauses for a captcha/login/
  2FA, the human drives the authenticated viewer and marks done;
  input/completion require the operator token or an ADMIN-ceiling
  scoped token, so an agent cannot complete its own request; audit
  carries who/when/reason/outcome/input count, never input content.
  Residuals: the pause is cooperative (the agent must call
  wait; nothing preempts an in-flight action), and the viewer is a
  single-operator surface, not a multi-human queue.

Wave-3 agent feature pass (four parallel branches, MCP tools 58 → 70):

- Recording: export a session's recorded steps as a validated,
  replayable script with secret placeholders (never values),
  `browser_replay` with per-step validation, timed JPEG frame
  bundles (`browser_capture_frames`), and `browser_reload`.
  Recording is per-tab and records attempted steps; the frame
  bundle is timed stills, not a video file.
- CDP pipe transport: opt-in `"cdp_transport": "pipe"`
  (`--remote-debugging-pipe`, no DevTools TCP listener), reported
  as `SessionInfo.transport`. Config-only (no per-session switch),
  Unix only — Windows pipe mode is unsupported and errors
  explicitly; incompatible with the raw CDP endpoint.
- Popups/tabs/permissions: `target=_blank`/`window.open` popups are
  captured paused, SSRF-intercepted before first navigation, and
  adopted as tabs or auto-closed by policy (verified in process,
  context, and pipe modes); tab focus + lifecycle events; browser
  permissions grant/deny/reset per origin (ADMIN). Popup adoption
  completes on the next tab/popup sync call, and the permissions
  list is the session's own grant record, not a browser-wide query.
- Performance: `docs/benchmarks.md` density/click measurements and a
  faster click auto-wait stability check; the snapshot hot path
  remains the main per-step cost.

## [0.5.0] - 2026-12-30

Wave-2 agent feature pass (four parallel branches, MCP tools 51 → 58):

- Output: PDF printing (`browser_pdf`), element and clip
  screenshots, `browser_evaluate` (ADMIN permission; result
  size-capped), and `browser_get_emulation` state getter.
- Iframes: frame listing/wait (`browser_list_frames`,
  `browser_wait_for_frame`) and `frame_id` scoping on click, fill,
  compact page, interactive elements and text, via isolated-world
  execution contexts.
- Semantic locators: role/accessible-name, label, placeholder and
  test-id strategies with `exact` and `nth`, plus **strict mode** —
  a locator matching more than one element now fails with
  `ambiguous_locator` instead of silently taking the first match
  (behavior change; refine the locator or set `nth`). ARIA snapshot
  (`browser_aria_snapshot`, bounded indented role/name/state text).
- Service-worker/worker interception: auto-attached child targets
  get Fetch interception on their own sessions, so their requests
  pass the same SSRF policy and route rules as page requests.
  Opt-in response-body capture (`browser_set_body_capture`, NETWORK
  permission, off by default, text/JSON/XML only, per-body and
  per-page caps) in network logs and HAR.
- SDK parity: TypeScript and Python SDKs expose all of the above,
  with wire types in `packages/shared-types` and e2e coverage.

Known residuals: true cross-site (OOPIF) frames are untested;
frame-scoped actions cover click/fill only; worker WebSockets and
nested workers are not intercepted; body capture happens at
event-drain time, so very fast responses may be missed; PDF has no
page ranges or header/footer templates; the evaluate result cap is
applied after serialization.

## [0.4.0] - 2026-12-30

Agent feature pass (four parallel branches, MCP tools 29 → 51):

- Actions: file upload (`browser_upload_files`, ≤32 regular files,
  512 MiB each; requires DOWNLOAD permission — uploading exposes
  local files to the page), drag-and-drop (`browser_drag_and_drop`),
  and action parity: double-click, hover, select-option, check,
  uncheck.
- Waits/dialogs/downloads: `browser_wait_for_selector` / `_text` /
  `_url` / `_load_state` (bounded timeouts, blocker named);
  JavaScript dialogs are now always answered immediately in the
  event interceptor under a session policy (`browser_set_dialog_policy`,
  `browser_get_dialogs`) — **default is dismiss**, so `confirm()`
  returns false unless the policy is set to accept; download listing
  (`browser_list_downloads`, filename/bytes/state, no paths).
- Test emulation + cookies/storage: viewport/device, locale,
  timezone, geolocation, user agent (`browser_set_emulation`; for
  testing your own sites, not anti-detection), cookie get/set/delete
  and origin storage clear (NETWORK permission).
- Request routing + page errors: per-session route rules
  (`browser_add_route_rule` / `_list_route_rules` /
  `_clear_route_rules`, NETWORK permission) with anchored URL globs,
  first match wins; fulfill/abort answer locally, continue is still
  SSRF-policy-checked and rules cannot allowlist private addresses.
  Page-error capture (`browser_get_page_errors`: uncaught exceptions
  + Log errors, bounded ring, redacted).

- SDK parity: the TypeScript and Python SDKs expose all of the above
  (actions, waits, dialogs, downloads, emulation incl. at launch,
  cookies/storage, route rules, page errors), with wire types in
  `packages/shared-types` and e2e coverage in both SDKs.

Known residuals: routing covers Fetch-intercepted page requests
only — WebSocket handshakes and service-worker requests are not
routed (the page-context WebSocket guard still applies); response
bodies are not captured (HAR/trace carry metadata only).

## [0.3.0] - 2026-12-27

Roadmap implementation pass (see `ROADMAP.md`):

- Distribution: tag-triggered release workflow (Linux musl, macOS
  arm64/x64, Windows binaries + SDK artifacts + `SHA256SUMS`, notes
  from this changelog), `Dockerfile` (pinned Chrome for Testing,
  non-root, token required off-loopback), `jx-browser install
  --download [--version]` for explicit Chrome-for-Testing provisioning.
  macOS CI installs Chrome and requires real-browser tests.
- Context-mode sessions (`isolation: "context"`): isolated browser
  contexts in a shared Chromium process. Measured 10 sessions:
  1.05 s / 1242 MB vs 2.33 s / 3889 MB process mode (dev host).
  Process-per-session remains the default.
- Agent actionability: auto-wait (visible + enabled + stable box,
  blocker named on timeout), stable element refs across snapshots,
  compact-page snapshot diffs (`snapshot_id` + `since`).
- Named auth-state profiles: save/restore cookies + localStorage per
  owner (`browser_save_profile`, `POST /v1/sessions/{id}/profile`).
- Scoped per-agent API tokens (`api_tokens`, SHA-256 digests):
  forced owner identity, permission ceiling, session quota, domain
  allowlist, TTL cap; raw CDP requires ADMIN ceiling.
- Observability: HAR 1.2 export, trace bundle (action log never
  records typed text), Prometheus `/metrics`.
- Security: proxy-aware SSRF policy (`network.proxy_url`), WebSocket
  constructor guard (Fetch does not pause ws handshakes), bounded
  rotating `chrome.log`, snapshot/screenshot payload caps.
- MCP tools: 26 -> 29 (`browser_get_har`, `browser_get_trace`,
  `browser_save_profile`).

## [0.2.1] - 2026-12-25

- Browserless-compatible raw CDP endpoint (opt-in
  `cdp_endpoint_enabled`, default off): `GET /cdp` launches an
  ephemeral session per WebSocket connection, `GET /json/version`
  discovery for Playwright `connectOverCDP` / Puppeteer `browserURL`,
  `GET /v1/sessions/{id}/cdp` attaches to a managed session
  (`Browser.close` refused there). Verified with real Puppeteer
  (`connect` both styles) and Playwright (`connectOverCDP`) clients.
  Raw CDP is full session control and Fetch SSRF interception is
  disabled while attached; see `docs/api/rest.md`.
- Fixed duplicate `Upgrade`/`Connection` headers in WebSocket
  handshakes, which strict clients (Node `ws`) reject.
- `POST /v1/sessions` accepts optional `mode` and `permission`.

## [0.2.0] - 2026-12-24

Production-hardening release. No new agent-facing tools; the work is
security, lifecycle, operability, and packaging.

### Security

- SSRF policy now enforced on **every** request via CDP Fetch-domain
  interception (redirects, subresources, form posts, page `fetch()`),
  not just the initial `goto`. DNS results are cached (60 s) and
  resolution is deadline-bounded and fail-closed.
- `allowed_domains` no longer waives private-address, metadata-host, or
  blocklist checks; reaching private space requires the explicit
  `allow_private_urls` opt-in.
- Viewer stored-XSS fixed (session owner was interpolated into
  `innerHTML` on the page holding the API token); CSP + `nosniff` added.
  Owner/agent names are validated to a boring charset.
- DNS-rebinding/CSRF guard on the REST API: loopback `Host` required
  when no token is configured; cross-origin `Origin` rejected. Query
  -string tokens accepted only on WebSocket upgrades.
- Config in the working directory is no longer auto-loaded (a cloned
  repo must not reconfigure your browser); an explicit
  `JX_BROWSER_CONFIG` that does not exist is an error, not a silent
  fallback to defaults.
- `extra_args` denylist: switches that would undo isolation
  (`--remote-debugging-address`, `--user-data-dir`,
  `--disable-web-security`, …) are rejected at config validation.
- Downloads denied at the browser level by default; `browser_download`
  enables them for one call into a per-session directory with a size
  cap. Previously the download policy was dead code.
- Bounded I/O everywhere: HTTP request/header lines, header count
  counted on raw lines, duplicate `Content-Length` and
  `Transfer-Encoding` rejected, connection cap, read/write timeouts;
  MCP message size cap, bounded worker pool, invalid UTF-8 / oversized
  input reported without killing the server; bounded event-bus queues
  and CDP event buffer.
- Redaction: fragment credentials and percent-encoded parameter names
  covered, broader sensitive-header matching, char-boundary-safe
  truncation (a multibyte header value could panic and poison the
  session lock). Session listings redact tab URLs.
- Data/profile/download directories forced to `0700` on Unix. CDP
  WebSocket handshake uses a random key and verifies
  `Sec-WebSocket-Accept`.

### Lifecycle & operations

- Background reaper (15 s): idle suspension, memory-pressure eviction,
  dead-session eviction, and a new hard session TTL
  (`optimization.session_ttl_seconds`) actually run in `serve`/`mcp`.
  Previously `optimize()` was only called from tests.
- Suspension stops the whole process group and is transparent:
  authorized access resumes automatically. Closing a suspended session
  resumes first for graceful shutdown.
- MCP server handles SIGINT/SIGTERM (Chromium no longer orphans on
  container stop); signal handlers install before any spawn.
- Structured stderr logging (`JX_LOG=error|warn|info|debug`), REST
  access log, `/ready` readiness endpoint alongside `/health`
  liveness, real binary `version` in status/health, graceful REST
  drain on shutdown.
- Dead config wired up: `image_loading`, `cache`, `cache_max_mb`,
  `optimization.enabled` (gates suspension/eviction/warm pool).
  Config validation gained upper bounds (warm pool, sessions, TTL,
  timeouts) and domain-entry validation.
- Orphaned session profiles (owner pid dead) swept at startup.
- Tab cap per session (32). Panic isolation per REST request and MCP
  message; poison-tolerant session locks.
- REST error contract fixed: snake_case `kind`, 429/503/502 mapping.
- CLI: `--version`, unknown-flag rejection, usage exit code 2,
  `doctor --json` with headless-shell/data-dir/config-source checks,
  `status` no longer invents a session count, empty/short API token
  handling, `install --from` can no longer delete the install root.

### Packaging & docs

- TypeScript SDK bundles its wire types (zero runtime dependencies,
  publishable), `prepublishOnly` build, tests excluded from `dist`,
  per-package README/LICENSE for both SDKs, Python package metadata
  completed. Lockfiles are committed.
- Deployment docs rewritten: systemd/Docker run `serve` (MCP stdio
  under systemd cannot work), non-root, Chrome for Testing,
  healthcheck.
- `AGENTS.md`/`CLAUDE.md` replaced with the real project guide (they
  were unrelated boilerplate); `.mcp.json` neutralized.
- Cargo workspace metadata (repository/homepage), release symbol
  stripping, dependabot config, this changelog, `SECURITY.md`.

### Performance (same day, earlier)

- Per-session locks with parallel MCP/REST handling (was fully
  serialized), CDP command pipelining, click resolve+scroll merged
  (16.7 ms → 2.2–3.3 ms vs Playwright), opt-in warm pool
  (`optimization.warm_pool_size`).

## [0.1.0] - 2026-12-18

Initial engineering preview: Rust CDP client, isolated
process-per-session manager, DOM/accessibility/compact snapshots,
network monitoring with redaction, SSRF navigation policy,
permissions, MCP server (26 tools), REST/WebSocket API, TypeScript and
Python SDKs, benchmark harness. Linux x64 tested against real
Chromium; Windows/macOS behind the platform abstraction, not yet
executed on those hosts.
