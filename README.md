<p align="center">
  <picture>
    <source media="(prefers-color-scheme: dark)" srcset="assets/logo-lockup-dark.svg">
    <source media="(prefers-color-scheme: light)" srcset="assets/logo-lockup-light.svg">
    <img alt="JX Browser — the web, built for agents" src="assets/logo-lockup-light.svg" width="640">
  </picture>
</p>

<p align="center">
  <a href="https://github.com/jacxishipping/jx-browser/actions/workflows/ci.yml"><img alt="CI" src="https://github.com/jacxishipping/jx-browser/actions/workflows/ci.yml/badge.svg"></a>
  <a href="https://github.com/jacxishipping/jx-browser/releases"><img alt="Latest release" src="https://img.shields.io/github/v/release/jacxishipping/jx-browser?sort=semver"></a>
  <a href="LICENSE"><img alt="License: Apache-2.0" src="https://img.shields.io/badge/license-Apache--2.0-blue.svg"></a>
  <a href="https://github.com/jacxishipping/jx-browser/stargazers"><img alt="GitHub stars" src="https://img.shields.io/github/stars/jacxishipping/jx-browser?style=social"></a>
  <a href="https://github.com/jacxishipping/jx-browser/releases"><img alt="GitHub downloads" src="https://img.shields.io/github/downloads/jacxishipping/jx-browser/total"></a>
  <img alt="Rust 1.85+" src="https://img.shields.io/badge/Rust-1.85%2B-orange.svg">
  <img alt="MCP 2025-06-18" src="https://img.shields.io/badge/MCP-2025--06--18-8b5cf6.svg">
  <a href="https://github.com/jacxishipping/jx-browser/pkgs/container/jx-browser"><img alt="Docker image on GHCR" src="https://img.shields.io/badge/Docker-GHCR-2496ed.svg"></a>
</p>

# JX Browser — Agent-Native Chromium Browser Runtime for AI Agents

**JX Browser is an open-source, agent-native browser runtime written in Rust.**
It turns Chromium into a programmable, observable, isolated resource that AI
agents can drive safely — over the **Model Context Protocol (MCP)**, a
**REST/WebSocket API**, a **CLI**, or **TypeScript and Python SDKs**.

Instead of exposing a human-only GUI, JX Browser gives every agent its own
isolated browser session with permissions, ownership, resource limits, and an
SSRF policy enforced on every request. It is built for LLM agents, MCP clients
(Claude Code, Cursor, and other MCP-capable tools), browser automation,
web scraping and extraction, and multi-tenant agent infrastructure.

> **The web, built for agents.** 97 MCP tools, isolated sessions, SSRF-safe by
> default, one small Rust binary — no async runtime, three dependencies total
> (serde, serde_json, libc).

<p align="center">
  <img alt="JX Browser terminal demo — install, doctor, MCP and serve commands" src="assets/demo.png" width="860">
</p>

## Table of contents

- [Why JX Browser?](#why-jx-browser)
- [Features](#features)
- [Install](#install)
- [Quick start](#quick-start)
- [Use cases](#use-cases)
- [Measured performance](#measured-performance)
- [Architecture](#architecture)
- [Security model](#security-model)
- [Documentation](#documentation)
- [FAQ](#faq)
- [Contributing](#contributing)
- [License](#license)

## Why JX Browser?

Most browser automation tools were designed for human-written test scripts.
AI agents need something different: a browser they can reason about, that
cannot be turned against the host by a hostile page, and that many agents can
share without sharing cookies, storage, or credentials.

| Need | JX Browser |
|---|---|
| **Agent-native interface** | 97 MCP tools over stdio *and* remote Streamable HTTP, plus REST/WebSocket, CLI, and TypeScript/Python SDKs with parity |
| **Session isolation** | One Chromium process (or browser context) per session — separate cookies, storage, auth, and profile per agent |
| **Security by default** | SSRF/private-network/metadata blocking on *every* request via Fetch interception, downloads denied unless explicitly enabled, credentials redacted from logs |
| **Permissions & ownership** | READ / INTERACT / DOWNLOAD / NETWORK / ADMIN grants, per-agent scoped API tokens with ceilings, quotas, domain allowlists, and TTLs |
| **Observable** | DOM/accessibility/interactive-element snapshots, compact page representation, network + console logs, HAR/trace export, Prometheus metrics, audit log |
| **Resource-aware** | Concurrency caps, TTL reaper, idle suspension, memory-pressure eviction, warm pool for instant session checkout |
| **Small & auditable** | Pure Rust core, own CDP WebSocket/HTTP implementation, no async runtime, three dependencies; SBOM + build-provenance attestation on releases |
| **Human in the loop** | Agent can request help (captcha/login/2FA); an operator drives the page in the authenticated viewer, then the agent resumes |

JX Browser drives *your* Chromium — it bundles none, and discovery never
downloads one implicitly. `jx-browser install --download` fetches a pinned
Chrome for Testing build only when you explicitly ask.

### How it compares

| | JX Browser | Playwright / Puppeteer | Browserless |
|---|---|---|---|
| Built for | AI agents (MCP-native) | Human-written test scripts | Hosted browser fleet |
| Interface | 97 MCP tools + REST + CLI + TS/Python SDKs | Library API | CDP endpoint |
| Multi-agent isolation | Per-agent process/context, ownership, quotas | Your code manages it | Per-connection |
| SSRF policy | Every request, fail-closed | None built in | Deployment-dependent |
| Permissions | READ/INTERACT/DOWNLOAD/NETWORK/ADMIN grants | None | Token only |
| Self-hosted | One Rust binary or Docker image | Library + browsers | Docker / cloud |
| Raw CDP for existing clients | Yes (opt-in endpoint) | Native | Native |


## Features

### Drive the browser like an agent

- **Navigation & interaction** — goto, back/forward, click, double-click,
  fill, type, keys, hover, scroll, select, check/uncheck, drag-and-drop,
  file upload, auto-wait actions with stable element refs
- **Understanding pages** — DOM, accessibility-tree and interactive-element
  snapshots, ARIA snapshots, multi-strategy locators (CSS, text, role,
  label…), compact page representation sized for LLM context windows,
  declarative structured extraction, form schema discovery + validated fill
- **Waiting & watching** — selector/text/URL/load/network-idle waits,
  page-change watching with HMAC-signed webhooks, snapshot diffs
- **Capture** — viewport/full-page/element screenshots (PNG/JPEG), PDF,
  visual baselines + pixel diff, timed frame bundles, recording export with
  generated TypeScript/Python replay code

### Built for multi-agent infrastructure

- **MCP server** — 97 tools, stdio for local clients and remote Streamable
  HTTP (`POST /mcp`, MCP 2025-06-18) with principal-bound sessions and
  scoped-token confinement identical to REST
- **REST/WebSocket API** (`jx-browser serve`) with a live viewer,
  Browserless-compatible raw CDP endpoint (`/cdp`, `/json/version`, opt-in)
  verified with Puppeteer and Playwright
- **Context-mode sessions** — shared Chromium process, per-context isolation:
  10 sessions in 1.05 s / 1242 MB vs 2.33 s / 3889 MB in process mode on the
  dev host
- **State that survives** — named auth profiles, Playwright `storageState`
  import/export, session checkpoints with restore after server restart,
  HAR import for route mocking and HAR export for debugging
- **Hardening** — per-principal/per-IP rate limits with failed-auth brake,
  live token rotation/revocation, content-free audit log, trusted-proxy
  handling, CDP pipe transport with no DevTools TCP listener (Unix, opt-in)

### Network intelligence

- Request routing rules (fulfill/abort/continue) that compose with — and can
  never bypass — the SSRF policy, including service-worker and worker requests
- Network monitoring with header/URL redaction, opt-in response-body capture
  (off by default, capped), page-error and console capture
- Iframe support including cross-origin frames, popup capture with
  SSRF interception before first navigation, dialog policy, emulation
  (viewport, locale, timezone, geolocation, user agent) for testing your
  own sites

<details>
<summary><strong>Full capability status (v0.7.0)</strong></summary>

Everything below is implemented and tested against a real Chromium on Linux
(see [`CHANGELOG.md`](CHANGELOG.md)):

| Area | State |
|---|---|
| Chromium discovery, spawn, clean shutdown, crash detection + dead-session eviction | Implemented, integration-tested |
| CDP client (own WebSocket + HTTP implementation, no deps) | Implemented, unit-tested |
| Session isolation (cookies, storage, auth per session) | Implemented, integration-tested |
| Navigation, click, double-click, fill, type, keys, scroll, select, check/uncheck, drag-and-drop | Implemented, integration-tested |
| File upload (`DOM.setFileInputFiles`, hidden inputs, bounded paths; DOWNLOAD permission) | Implemented, integration-tested |
| DOM / accessibility / interactive-element snapshot, multi-strategy locators | Implemented, integration-tested |
| Screenshots (viewport, full page, element; PNG/JPEG) | Implemented, integration-tested |
| Visual comparison: named viewport baselines (owner-scoped 0600 files) + in-page canvas pixel diff | Implemented, integration-tested; viewport only, dimension mismatch fails explicitly |
| Network monitoring with header/URL redaction | Implemented, integration-tested |
| SSRF / private-network / metadata policy on every request (Fetch interception) | Implemented, unit + integration-tested |
| Permissions (READ/INTERACT/DOWNLOAD/NETWORK/ADMIN) and ownership | Implemented, integration-tested |
| Resource controller + background reaper (idle suspension, memory pressure, TTL, concurrency cap, warm pool) | Implemented, unit + integration-tested |
| MCP server with 97 tools, stdio + remote Streamable HTTP | Implemented, e2e-tested through the shipped binary and against real Chromium over HTTP |
| REST/WebSocket API service (`jx-browser serve`) | Implemented, e2e-tested against real Chromium |
| Browserless-compatible raw CDP endpoint (`/cdp`, `/json/version`; opt-in) | Implemented, Puppeteer + Playwright verified |
| TypeScript SDK `@jx-browser/sdk` | Implemented, e2e-tested against real Chromium |
| Python SDK `jx-browser` | Implemented, e2e-tested against real Chromium |
| Benchmark harness with JSON output | Implemented, measured on Linux x64 |
| Auto-wait actions, stable refs, snapshot diffs (`since`) | Implemented, integration-tested |
| Wait primitives, dialog policy + records, download listing | Implemented, integration-tested |
| Context-mode sessions (`isolation: "context"`, shared process) | Implemented, integration-tested |
| Named auth-state profiles (cookies + localStorage) | Implemented, integration-tested |
| Playwright storage-state import/export + HAR import for route mocking | Implemented, integration-tested; export is ADMIN, the document is a credential |
| Session checkpoints with restore after server restart | Implemented, integration-tested; per-owner 0600 credential files, secrets never persisted |
| Scoped per-agent API tokens (ceiling, quota, domains, TTL) | Implemented, integration-tested |
| HAR export, trace bundle, Prometheus `/metrics` | Implemented |
| Recording export + validated replay, timed JPEG frame bundles | Implemented, integration-tested; frame bundle is not an encoded video container |
| Test emulation + cookies/storage API | Implemented, integration-tested; for testing your own sites, not anti-detection |
| Iframe support incl. cross-origin frames | Implemented, integration-tested |
| Request routing rules + page-error capture; service-worker/worker interception | Implemented, integration-tested; rules cannot allowlist private addresses |
| Opt-in response-body capture (off by default, NETWORK permission, capped) | Implemented, integration-tested |
| CDP pipe transport (no DevTools TCP listener) | Implemented, integration-tested; Unix only, opt-in |
| Page change watching with HMAC-signed webhooks to allowlisted hosts | Implemented, integration-tested |
| Human-in-the-loop takeover via authenticated viewer | Implemented, integration-tested; agent cannot self-approve |
| Popups, tab lifecycle events, browser permissions API | Implemented, integration-tested |
| Server hardening: rate limits, token rotation/revocation, audit log | Implemented, integration-tested; native TLS deliberately not implemented — terminate at a reverse proxy |
| Accessibility audit (labelled subset, not a WCAG verdict), console ring, clipboard | Implemented, integration-tested |
| Install scripts (SHA256SUMS-verified, fail-closed), CycloneDX SBOM + provenance attestation | Implemented |
| Desktop UI, packaged installers (msi/pkg) | Not built yet (see [`ROADMAP.md`](ROADMAP.md)) |

Linux x64 is the fully tested platform (real-Chromium integration tests gate
CI there). macOS and Windows build and run unit/SDK tests in CI; the Windows
job opts out of real-browser tests because of a known session-info hang that
needs a Windows host to fix.

</details>

## Install

**Linux / macOS** — installs the latest release to `~/.local/bin`, no sudo.
The download is verified against the release `SHA256SUMS` and the install
aborts on any mismatch:

```bash
curl -fsSL https://raw.githubusercontent.com/jacxishipping/jx-browser/master/install.sh | sh
```

**Windows (PowerShell)** — installs to `%LOCALAPPDATA%\Programs\jx-browser`,
same checksum verification:

```powershell
irm https://raw.githubusercontent.com/jacxishipping/jx-browser/master/install.ps1 | iex
```

**Docker** — Browserless-style image published on each release:

```bash
docker run --rm -p 8080:8080 -e JX_API_TOKEN=change-me \
  --cap-add=SYS_ADMIN -v jx-browser-data:/data \
  ghcr.io/jacxishipping/jx-browser:latest
```

**Manual** — release binaries for Linux x86_64 (musl), macOS arm64/x86_64 and
Windows x86_64 are attached to each
[GitHub release](https://github.com/jacxishipping/jx-browser/releases) with
`SHA256SUMS`, a CycloneDX SBOM, the TypeScript SDK tarball and the Python
wheel/sdist. Verify build provenance with
`gh attestation verify <file> --repo jacxishipping/jx-browser`.

Then give it a Chromium and check the host end to end:

```bash
jx-browser doctor                 # find Chromium, show config and paths
jx-browser install --download     # optional: pinned Chrome for Testing
```

Requirements: Linux x64 (tested), macOS, or Windows; a Chromium-compatible
browser (or `JX_BROWSER_EXECUTABLE=/path/to/chrome`); Rust 1.85+ to build
from source; Node 20+ for the TypeScript SDK; Python 3.10+ for the Python SDK.

## Quick start

### MCP (Claude Code, Cursor, any MCP client)

`jx-browser mcp start` speaks MCP over stdio; `jx-browser serve` also serves
the same 97 tools remotely as Streamable HTTP at `POST /mcp` with
bearer-token auth identical to REST. Point your MCP client at:

```json
{
  "mcpServers": {
    "jx-browser": { "command": "jx-browser", "args": ["mcp", "start"] }
  }
}
```

Works with Claude Code, Cursor, VS Code, Windsurf, and any other
MCP-capable client — the same `mcpServers` block goes in each client's
MCP configuration. See [`docs/getting-started.md`](docs/getting-started.md)
for per-client configs and [`docs/api/mcp.md`](docs/api/mcp.md) for the
full tool list.

### CLI

```bash
jx-browser doctor
jx-browser screenshot https://example.com --out example.png
jx-browser extract https://example.com --interactive
jx-browser benchmark --json bench.json
jx-browser serve                  # REST/WebSocket API + remote MCP + viewer
```

### TypeScript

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

### Python

```python
from jx_browser import JXBrowser

browser = JXBrowser.launch(owner="my-agent", permission="NETWORK")
try:
    session = browser.new_session()
    session.goto("https://example.com")
    print(session.text())
    session.screenshot(full_page=True).save("page.png")
finally:
    browser.close()
```

Runnable examples live in [`examples/`](examples/README.md).

## Use cases

- **AI agents that browse** — give an LLM a real browser over MCP with
  permissions, isolation, and SSRF protection instead of raw CDP access
- **Multi-tenant agent platforms** — one server, many agents, scoped tokens,
  quotas, audit log, and human-in-the-loop takeover for login/captcha steps
- **Web extraction & scraping** — compact page representation, structured
  extraction, interactive-element snapshots sized for context windows
- **Browser automation & testing** — Playwright/Puppeteer-compatible raw CDP
  endpoint, storage-state import, HAR mocking, visual diff, emulation
- **Monitoring** — page-change watching with signed webhooks, network and
  console capture, Prometheus metrics

## Measured performance

Measured on the dev host (Ubuntu 26.04, x86_64, 2 vCPU, 7.7 GiB RAM;
Chromium 160.0.8195.19), 3 rounds, p50, `jx-browser benchmark`:

| Metric | Lightweight (headless shell) | Full compatibility mode |
|---|---|---|
| Startup | **111 ms** | 343 ms |
| Idle RSS (one session) | **366 MB** | 1095 MB |
| Navigation | 31 ms | – |
| Screenshot | 57 ms | – |
| DOM snapshot | 112 ms | – |

Numbers are host- and page-specific; reproduce them with
`jx-browser benchmark` (see [`benchmarks/README.md`](benchmarks/README.md)
and [`docs/benchmarks.md`](docs/benchmarks.md)). Since these were measured, a
performance pass made MCP/REST handling parallel across sessions (click
16.7 ms → ~2–3 ms in the same harness, 10-session navigation burst ~3 s →
~1 s) and added an opt-in warm pool (`optimization.warm_pool_size`).

## Architecture

```
AI agent / MCP client / SDK / CLI
              │
              ▼
┌─────────────────────────────────────────────────────────┐
│ JX Browser (Rust, no async runtime)                     │
│  MCP (stdio + HTTP) · REST/WebSocket · viewer            │
│  session manager · permissions · SSRF policy · reaper   │
│  DOM/AX snapshots · locators · network intelligence     │
└──────────────────────────┬──────────────────────────────┘
                           │ CDP (own WebSocket/HTTP, or pipe)
                           ▼
              Chromium (headless shell or full)
              one isolated process/context per session
```

| Path | What it is |
|---|---|
| `apps/cli` | `jx-browser` binary: CLI + MCP stdio transport |
| `crates/jx-session` | Browser/Session/Page automation API, reaper, warm pool |
| `crates/jx-mcp` | MCP tool catalog + dispatch (stdio and remote HTTP) |
| `crates/jx-api` | REST/WebSocket service + live viewer + remote MCP |
| `crates/jx-cdp` | CDP client (own WebSocket + HTTP, zero deps) |
| `crates/jx-dom` | DOM/accessibility/interactive snapshots, locators |
| `crates/jx-network` | Network recorder, redaction, SSRF policy |
| `crates/jx-process` | Chromium lifecycle + metrics |
| `crates/jx-platform` | The only OS-specific code: paths, process control, discovery |
| `crates/jx-core` | Shared types, errors, ids, configuration |
| `crates/jx-permission` | Ownership and permission guard |
| `crates/jx-resource` | Adaptive resource controller |
| `crates/jx-compress` | Compact agent page representation |
| `packages/` | TypeScript and Python SDKs |
| `tests/integration` | End-to-end tests of the shipped binary over MCP |

## Security model

Browser automation is security-sensitive infrastructure, so the defaults are
the product:

- **Isolation per agent** — separate process/context, cookies, storage, auth
- **SSRF policy on every request**, not just navigation — private networks
  and cloud metadata endpoints are blocked via Fetch interception, and
  routing rules can never allowlist them back
- **Downloads denied** unless a DOWNLOAD-permission caller enables one
- **Credentials redacted** from logs; page content treated as untrusted
- **Bounded everything** — queues, lines, frames, threads, tabs, sessions,
  and payloads all have caps with fail-closed paths
- **One server process is one tenant**; scoped tokens confine each agent
  inside it

Read [`docs/security/security-model.md`](docs/security/security-model.md)
and [`SECURITY.md`](SECURITY.md) before deploying. Known residuals are
documented there, not hidden — including the unauthenticated loopback CDP
endpoint in TCP mode (same-user trust boundary; the pipe transport removes
the listener) and the DNS-rebinding TOCTOU inherent to Fetch interception.

## Documentation

- [Getting started](docs/getting-started.md) — install → Chromium → MCP client
- [MCP API](docs/api/mcp.md) — all 97 tools
- [REST API](docs/api/rest.md)
- [TypeScript SDK](docs/sdk/typescript.md) · [Python SDK](docs/sdk/python.md)
- [Architecture overview](docs/architecture/overview.md)
- [Security model](docs/security/security-model.md)
- [Deployment on Linux](docs/deployment/linux.md)
- [Benchmarks](docs/benchmarks.md) · [Troubleshooting](docs/troubleshooting/README.md)
- [Changelog](CHANGELOG.md) · [Roadmap](ROADMAP.md) · [Examples](examples/README.md)

Configuration is read only from an explicit `JX_BROWSER_CONFIG` path (see
[`jx-browser.example.json`](jx-browser.example.json)); a `jx-browser.json`
in the working directory is not auto-loaded. `JX_LOG=error|warn|info|debug`
controls stderr logging.

## FAQ

**What is JX Browser?**
An open-source, agent-native Chromium browser runtime in Rust. It exposes a
real browser to AI agents over MCP, REST/WebSocket, CLI, and TypeScript/Python
SDKs, with per-agent session isolation, permissions, and SSRF protection.

**How is it different from Playwright or Puppeteer?**
Playwright and Puppeteer are libraries for human-written automation scripts.
JX Browser is a *server/runtime* for agents: MCP-native tools, multi-agent
session isolation, ownership and permission grants, scoped API tokens, rate
limits, audit, and an SSRF policy enforced on every request. It also offers a
Browserless-compatible raw CDP endpoint, so existing Puppeteer/Playwright
clients can connect to it.

**Does it bundle Chromium?**
No. It drives an existing Chromium-compatible browser on the host, or a
pinned Chrome for Testing build you explicitly fetch with
`jx-browser install --download`. Discovery never downloads implicitly.

**Can I use it remotely / self-host it?**
Yes. `jx-browser serve` exposes REST/WebSocket plus remote MCP (Streamable
HTTP) with bearer-token auth, and a Docker image is published to GHCR on each
release. Terminate TLS at a reverse proxy; see
[`docs/deployment/linux.md`](docs/deployment/linux.md).

**Is it safe to let an LLM drive it?**
That is the design goal: isolated sessions, least-privilege permission
grants, private-network blocking on every request, download denial,
redacted logs, bounded inputs, and human-in-the-loop takeover for steps an
agent should not do alone. Read the
[security model](docs/security/security-model.md) for the full picture and
its documented residuals.

**Which platforms are supported?**
Linux x64 is fully tested against real Chromium in CI. macOS and Windows
build and run unit/SDK tests in CI; Windows real-browser tests currently opt
out over a known session-info hang.

## Contributing

Build and test:

```bash
cargo build --workspace   # first: MCP e2e drives target/debug/jx-browser
cargo test --workspace    # real-Chromium tests skip without a browser
cargo fmt --all -- --check
cargo clippy --workspace --all-targets -- -D warnings
```

See [`CONTRIBUTING.md`](CONTRIBUTING.md) for the rules that matter — measured
claims only, no mock implementations, never weaken the security defaults to
make a test pass.

## License

Apache-2.0 — see [`LICENSE`](LICENSE). Chromium is not bundled: JX Browser
runs an existing Chromium-compatible browser on the host; see
[`NOTICE`](NOTICE) for third-party terms.

<p align="center">
  <img alt="JX Browser logo" src="assets/logo-mark.svg" width="72"><br>
  <sub><strong>JX Browser</strong> — the web, built for agents.</sub>
</p>

---

<p align="center">
  <strong>If JX Browser saves your agent from raw CDP plumbing, consider giving it a ⭐</strong><br>
  Stars help other agent builders find it — and tell us to keep shipping.
</p>
