# JX Browser Roadmap

Status: items 1-7 and the macOS half of 8 were implemented in the
Unreleased pass after v0.2.1 (see `CHANGELOG.md`). Still open: SDK
registry publishing (needs operator npm/PyPI accounts), the Windows
session-info hang (needs a Windows host), `--remote-debugging-pipe`,
and service-worker request interception. The release workflow and
Docker image are implemented but unproven until the next tag/build.

Where the project stood at v0.2.1: a production-hardened core —
per-request SSRF interception, session isolation, MCP server (26
tools), REST/WebSocket service, Browserless-compatible CDP endpoint,
TypeScript and Python SDKs, and green CI across Linux (real-Chromium
tests required), Windows, macOS, both SDKs, MSRV and audit.

The gaps are distribution, session density, and agent success rate —
not core correctness. Items are ordered by expected impact, not by
effort. Nothing here is a commitment or a date; each item lands only
with tests against a real Chromium and measured claims, per
`AGENTS.md`.

## 1. Distribution

Today a user needs Rust, or a manually uploaded release pack.

- Release workflow: a `v*` tag builds Linux x86_64 (musl), macOS
  arm64/x86_64 and Windows x86_64 binaries and attaches them, with
  `SHA256SUMS`, to the GitHub release automatically.
- Docker image: the binary plus a pinned Chrome for Testing, so
  `docker run` is a working `serve` with no host setup.
- Publish the SDKs: `@jx-browser/sdk` on npm, `jx-browser` on PyPI.
- `jx-browser install --download`: fetch a pinned Chrome for Testing
  build into `$JX_BROWSER_HOME` on explicit request. Discovery still
  never downloads implicitly; first-run friction is the gap versus
  Playwright, not the policy.

## 2. Session density (context mode)

Measured weak spot: 10 concurrent sessions cost roughly 666 MB PSS
and ~5 s to create, versus ~322 MB and ~0.9 s for Playwright browser
contexts, because every session is its own Chromium process.

- Opt-in context mode: multiple isolated browser contexts (separate
  cookies, storage, cache) inside one Chromium process, for trusted
  same-tenant agents.
- Process-per-session stays the default and the security boundary;
  context mode is explicit per session and documented as weaker
  isolation (shared process, shared crash domain).
- Re-run the Playwright head-to-head and publish the numbers either
  way.

## 3. Agent actionability

Fast clicks are not the bottleneck; agents failing on not-yet-ready
pages and re-reading whole pages every step are.

- Auto-wait: click/fill/type wait for the target to be visible,
  stable and enabled, with a timeout error that names what blocked
  the action.
- Snapshot diffs: `browser_get_compact_page` (and the REST/SDK
  equivalents) accept `since=<snapshot_id>` and return only what
  changed, cutting agent token spend per step.
- Stable element refs: refs that survive minor DOM changes, so an
  agent does not need a fresh snapshot after every action.

## 4. Auth-state persistence

- Named profiles: save and restore cookies + localStorage
  (`--profile <name>`, REST/SDK equivalents), so an agent logs in
  once and reuses the state across sessions and restarts.
- Profiles are explicit, stored under the data dir with the same
  `0700` protections as session profiles, and never shared between
  owners.

## 5. Multi-tenancy for `serve`

One shared credential is the ceiling on hosting this for others.

- Per-agent tokens with scopes (permission ceiling, max sessions,
  TTL, allowed domains) and revocation.
- The raw CDP endpoint checks the token's scope, so it can be
  exposed per tenant instead of being all-or-nothing.

## 6. Security residuals

Known and documented; close them in roughly this order.

- Proxy-aware SSRF policy: behind a forward proxy, local DNS answers
  are synthetic and legitimate public sites get blocked. When a
  proxy is configured, policy checks must account for it instead of
  trusting local resolution.
- Intercept page WebSocket handshakes and service-worker requests,
  which Fetch interception does not currently cover.
- `--remote-debugging-pipe` transport, removing the unauthenticated
  loopback CDP listener (same-user trust today).
- Bound `chrome.log` growth; cap snapshot/full-page-screenshot
  payload sizes.

## 7. Debugging and observability

- Session trace recording: actions, screenshots and network log in
  one replayable bundle per session.
- HAR export from the network monitor.
- Prometheus `/metrics`: sessions, launches, failures, reaper
  actions, CDP latency.

## 8. Platform truth

Linux x64 is the tested platform; Windows/macOS code exists behind
the platform abstraction.

- Fix the Windows session-info CDP hang. CI reproduces it on demand
  (remove `JX_SKIP_BROWSER_TESTS` from the Windows job); debugging
  needs a Windows host. Until then Windows real-browser tests stay
  explicitly opted out and unit tests gate.
- Install Chrome in the macOS CI job (as Linux does) and require
  real-browser tests there.

## Explicitly not planned

- Bundling Chromium in the binary, or downloading it implicitly.
- Weakening isolation defaults (single-process, disabled site
  isolation, `--no-sandbox` by default) for benchmark numbers.
- Anti-detection/stealth features. JX Browser is an automation
  runtime for agents acting with permission, not a bot-evasion tool.
