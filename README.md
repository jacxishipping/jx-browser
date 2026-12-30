# JX Browser

**The Web, Built for Agents.**

JX Browser is a cross-platform Chromium-based browser runtime designed for AI
agents: it exposes the browser as a programmable, observable, isolated
resource instead of a human-only GUI.

```
Rust core ──► Chromium (headless shell / full) ──► CDP
    │
    ├── session manager (isolation, ownership, resources)
    ├── agent intelligence (DOM, accessibility, interactive elements, locators)
    ├── network intelligence (monitoring, redaction, SSRF policy)
    ├── MCP server (stdio + remote Streamable HTTP) ──► TypeScript / Python SDKs
    └── CLI (jx-browser)
```

## Status

Version `0.6.0`. Everything below is implemented and tested against a
real Chromium on Linux (see `CHANGELOG.md`):

| Area | State |
|---|---|
| Chromium discovery, spawn, clean shutdown, crash detection + dead-session eviction | Implemented, integration-tested |
| CDP client (own WebSocket + HTTP implementation, no deps) | Implemented, unit-tested |
| Session isolation (cookies, storage, auth per session) | Implemented, integration-tested |
| Navigation, click, double-click, fill, type, keys, scroll, select, check/uncheck, drag-and-drop | Implemented, integration-tested |
| File upload (`DOM.setFileInputFiles`, hidden inputs, bounded paths; DOWNLOAD permission) | Implemented, integration-tested |
| DOM / accessibility / interactive-element snapshot, multi-strategy locators | Implemented, integration-tested |
| Screenshots (viewport, full page, element; PNG/JPEG) | Implemented, integration-tested |
| Visual comparison: named viewport baselines (owner-scoped 0600 files) + in-page canvas pixel diff (threshold, mask selectors, changed-region boxes, optional diff image) | Implemented, integration-tested; viewport only, dimension mismatch fails explicitly, no image decoder dependency (Chromium decodes both PNGs) |
| Network monitoring with header/URL redaction | Implemented, integration-tested |
| SSRF / private-network / metadata policy on every request (Fetch interception) | Implemented, unit + integration-tested |
| Permissions (READ/INTERACT/DOWNLOAD/NETWORK/ADMIN) and ownership | Implemented, integration-tested |
| Resource controller + background reaper (idle suspension, memory pressure, TTL, concurrency cap, warm pool) | Implemented, unit + integration-tested |
| MCP server with 97 tools, stdio + remote Streamable HTTP (`POST /mcp` on `serve`, REST bearer auth, scoped tokens confined as over REST) | Implemented, e2e-tested through the shipped binary and against real Chromium over HTTP |
| REST/WebSocket API service (`jx-browser serve`) | Implemented, e2e-tested against real Chromium |
| Browserless-compatible raw CDP endpoint (`/cdp`, `/json/version`; opt-in) | Implemented, Puppeteer + Playwright verified |
| TypeScript SDK `@jx-browser/sdk` | Implemented, e2e-tested against real Chromium |
| Python SDK `jx-browser` | Implemented, e2e-tested against real Chromium |
| Benchmark harness with JSON output | Implemented, measured on Linux x64 |
| Auto-wait actions, stable refs, snapshot diffs (`since`) | Implemented, integration-tested |
| Wait primitives (selector state, text, URL glob, load/network-idle), dialog policy + records, download listing | Implemented, integration-tested |
| Context-mode sessions (`isolation: "context"`, shared process) | Implemented, integration-tested; 10 sessions 1.05 s / 1242 MB vs 2.33 s / 3889 MB process mode on the dev host |
| Named auth-state profiles (cookies + localStorage) | Implemented, integration-tested |
| Playwright storage-state import/export (`storageState` cookies + per-origin localStorage; launch or live session) + HAR import for route mocking | Implemented, integration-tested; export is ADMIN and the document is a credential, import is strictly validated (caps, exact fields, no sessionStorage/IndexedDB), HAR import is GET-only exact-URL fulfill with sensitive headers dropped and bodies never echoed |
| Session checkpoints (tabs, cookies/localStorage, emulation, dialog/popup policy, route rules) with restore after server restart | Implemented, integration-tested; per-owner 0600 credential files, TTL + caps, fulfill bodies/headers, typed text, permission grants and body capture never persisted |
| Scoped per-agent API tokens (ceiling, quota, domains, TTL) | Implemented, integration-tested |
| HAR export, trace bundle, Prometheus `/metrics` | Implemented |
| Recording export (replayable steps + generated TS/Python SDK code, sensitive values as placeholders), validated replay (no evaluate steps), timed JPEG frame bundles | Implemented, integration-tested; frame bundle is not an encoded video container |
| Test emulation (viewport/device, locale, timezone, geolocation, user agent) + cookies/storage API | Implemented, integration-tested; for testing your own sites, not anti-detection |
| Iframe support: frame listing/wait, frame-scoped compact page, text, interactive elements, click and fill via isolated-world contexts (cross-origin frames included; ids change on navigation) | Implemented, integration-tested |
| Request routing rules (fulfill/abort/continue, NETWORK permission) + page-error capture | Implemented, integration-tested; rules compose with the SSRF policy and cannot allowlist private addresses; service-worker/worker requests are intercepted on their own sessions (auto-attach) and get the same policy + rules |
| Opt-in response-body capture (off by default, NETWORK permission) | Implemented, integration-tested; text/JSON/XML only, per-body cap 64 KiB default / 256 KiB hard, 4 MiB total per page, in network logs + HAR |
| CDP pipe transport (`"cdp_transport": "pipe"`, `--remote-debugging-pipe`, no DevTools TCP listener) | Implemented, integration-tested; Unix only, opt-in, incompatible with the raw CDP endpoint |
| Page change watching (locator/text/url, background polling, hash events + wait) with optional HMAC-signed webhooks to operator-allowlisted hosts only (private destinations need an exact allowlist entry, metadata always refused, no redirects, DNS pinned to validated IPs) | Implemented, integration-tested; https delivery via curl pinned with --resolve (no TLS stack in runtime) |
| Human-in-the-loop takeover: agent requests help (captcha/login/2FA), operator drives the page in the authenticated viewer (mouse/keyboard), marks done, agent resumes; audit without input content; agent cannot self-approve | Implemented, integration-tested |
| Popups (`target=_blank`/`window.open`) captured with opener, SSRF-intercepted before first navigation, adopted as tabs or auto-closed by policy; tab focus + lifecycle events; browser permissions API (grant/deny/reset per origin, ADMIN) | Implemented, integration-tested |
| Server hardening: per-principal/per-IP token-bucket rate limits + failed-auth brake (explicit 429 + Retry-After), live token rotation/revocation via config reload (revoked sessions closed), content-free audit log (ring + optional JSONL file), trusted-proxy forwarded-header handling | Implemented, integration-tested; native TLS deliberately not implemented — terminate at a reverse proxy (see docs/deployment) |
| Release workflow, Docker image (GHCR), `install --download` | Implemented; releases published by the workflow |
| Accessibility audit (AX-tree unnamed controls + composed-DOM checks: alt/labels/headings/contrast where computable; labelled subset, not a WCAG verdict), console ring (levels, seq paging, redacted), clipboard read (ADMIN) / write (INTERACT), never logged | Implemented, integration-tested |
| Install scripts (`install.sh`/`install.ps1`, SHA256SUMS-verified, fail-closed), CycloneDX SBOM + build-provenance attestation in releases | Implemented; install.sh fixture-tested (`scripts/test-install.sh`), attestation first exercised on the next tag |
| Desktop UI, packaged installers (msi/pkg) | Not built yet (see `ROADMAP.md`) |

Windows and macOS support is written behind the platform abstraction but has
not been executed on those hosts yet; only Linux x64 has been tested.

## Measured performance

Measured on this host (Ubuntu 26.04, x86_64, 2 vCPU, 7.7 GiB RAM; Chromium
160.0.8195.19), 3 rounds, p50, `jx-browser benchmark`:

| Metric | Lightweight (headless shell) | Full compatibility mode |
|---|---|---|
| Startup | **111 ms** | 343 ms |
| Idle RSS (one session) | **366 MB** | 1095 MB |
| Navigation | 31 ms | – |
| Screenshot | 57 ms | – |
| DOM snapshot | 112 ms | – |

Lightweight mode uses the Chromium headless shell when installed; Full mode
always uses the full browser. Numbers are host- and page-specific; reproduce
them with `jx-browser benchmark` (see `benchmarks/README.md`). Since these
were measured, a performance pass made MCP/REST handling parallel across
sessions (click 16.7 ms → ~2–3 ms in the same harness, 10-session
navigation burst ~3 s → ~1 s) and added an opt-in warm pool
(`optimization.warm_pool_size`) for instant session checkout on
long-lived servers.

## Requirements

- Linux x64 (tested), macOS, or Windows (see `docs/deployment/linux.md`)
- A Chromium-compatible browser. `jx-browser doctor` finds one, or set
  `JX_BROWSER_EXECUTABLE=/path/to/chrome`.
- Rust 1.85+ to build from source; Node 20+ for the TS SDK; Python 3.10+ for the Python SDK.

Configuration is read only from an explicit `JX_BROWSER_CONFIG` path
(see `jx-browser.example.json`); a `jx-browser.json` in the working
directory is not auto-loaded. `JX_LOG=error|warn|info|debug` controls
stderr logging. `jx-browser doctor` checks the host end to end.

## Install

Linux/macOS (installs the latest release to `~/.local/bin`, no sudo;
the download is verified against the release `SHA256SUMS` and the
install aborts on any mismatch):

```bash
curl -fsSL https://raw.githubusercontent.com/jacxishipping/jx-browser/master/install.sh | sh
# pinned version / custom dir:
curl -fsSL https://raw.githubusercontent.com/jacxishipping/jx-browser/master/install.sh \
  | sh -s -- --version v0.6.0 --install-dir "$HOME/bin"
```

Windows PowerShell (installs to `%LOCALAPPDATA%\Programs\jx-browser`,
same checksum verification):

```powershell
irm https://raw.githubusercontent.com/jacxishipping/jx-browser/master/install.ps1 | iex
```

Release binaries for Linux x86_64 (musl), macOS arm64/x86_64 and
Windows x86_64 are attached to each
[GitHub release](https://github.com/jacxishipping/jx-browser/releases)
with `SHA256SUMS` and a CycloneDX SBOM (`jx-browser-v<version>.cdx.json`,
generated from `Cargo.lock`), alongside the TypeScript SDK tarball and
Python wheel/sdist. Build provenance is attested in the release
workflow; verify a downloaded artifact with
`gh attestation verify <file> --repo jacxishipping/jx-browser`.
Manual install:

```bash
tar -xzf jx-browser-v<version>-x86_64-unknown-linux-musl.tar.gz
./jx-browser-v<version>-x86_64-unknown-linux-musl/jx-browser install --download
./jx-browser-v<version>-x86_64-unknown-linux-musl/jx-browser doctor
```

JX Browser drives your Chromium — it bundles none.

`install --download` fetches the pinned Chrome for Testing build
(full + headless shell) into `JX_BROWSER_HOME`; it is explicit
opt-in only and discovery never downloads implicitly. Or point
`JX_BROWSER_EXECUTABLE` at an existing Chromium. Or run the
Browserless-style Docker image published on each release:

```bash
docker run --rm -p 8080:8080 -e JX_API_TOKEN=<redacted> \
  --cap-add=SYS_ADMIN -v jx-browser-data:/data \
  ghcr.io/jacxishipping/jx-browser:latest
```

See `docs/deployment/linux.md`. New here? Start with
[`docs/getting-started.md`](docs/getting-started.md) (install →
Chromium → MCP client config for Claude Code/Cursor/generic clients),
and see [`examples/`](examples/README.md) for runnable TypeScript and
Python examples.

## Build and test

```bash
cargo build --release --workspace
cargo test --workspace            # unit + real-Chromium integration tests
./target/release/jx-browser doctor
```

Tests that need a browser skip with a message when none is installed.

## Quick start (CLI)

```bash
jx-browser doctor                 # find Chromium, show config and paths
jx-browser screenshot https://example.com --out example.png
jx-browser extract https://example.com --interactive
jx-browser benchmark --json bench.json
```

## Quick start (MCP)

`jx-browser mcp start` speaks MCP over stdio, and `jx-browser serve`
also serves the same 97 tools remotely as Streamable HTTP at
`POST /mcp` (bearer-token auth identical to REST; disable with
`"mcp_http_enabled": false`). Any MCP-capable agent can drive either:

```json
{"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":"2025-06-18","capabilities":{},"clientInfo":{"name":"agent","version":"1"}}}
{"jsonrpc":"2.0","id":2,"method":"tools/call","params":{"name":"browser_launch","arguments":{"owner":"my-agent","permission":"NETWORK"}}}
```

See `docs/api/mcp.md` for the full tool list.

## Quick start (TypeScript)

```ts
import { JXBrowser } from "@jx-browser/sdk";

const browser = await JXBrowser.launch({ owner: "my-agent", permission: "NETWORK" });
const session = await browser.newSession();
await session.goto("https://example.com");
console.log(await session.text());
const shot = await session.screenshot({ full_page: true });
console.log(shot.mimeType, shot.data.length);
await browser.close();
```

## Repository layout

```
apps/cli            jx-browser CLI + MCP stdio transport
crates/jx-core      shared types, errors, ids, configuration
crates/jx-platform  the only OS-specific code: paths, process control, discovery
crates/jx-process   Chromium lifecycle + /proc metrics
crates/jx-cdp       CDP client (own WebSocket + HTTP, zero deps)
crates/jx-dom       DOM/accessibility/interactive snapshot, locators
crates/jx-network   network recorder, redaction, SSRF policy
crates/jx-resource  adaptive resource controller
crates/jx-permission ownership and permission guard
crates/jx-session   Browser/Session/Page automation API, reaper, warm pool
crates/jx-mcp       MCP tool catalog + dispatch (stdio and remote HTTP)
crates/jx-api       REST/WebSocket API service + live viewer + remote MCP
crates/jx-compress  compact agent page representation
packages/…          TypeScript and Python SDKs
tests/integration   end-to-end tests of the shipped binary over MCP
docs/               architecture, API, security, SDK, deployment
benchmarks/         methodology and reproducible measurements
```

## Security

Browser automation is security-sensitive infrastructure. Defaults: session
isolation per agent, private-network requests blocked on every request
(not just navigation), credentials redacted from logs, downloads denied
unless a DOWNLOAD-permission caller enables one, page content treated as
untrusted. One server process is one tenant. See
`docs/security/security-model.md` and `SECURITY.md`.

## License

Apache-2.0. Chromium is not bundled: JX Browser runs an existing
Chromium-compatible browser on the host; see `NOTICE` for third-party terms.
