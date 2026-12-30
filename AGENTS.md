# AGENTS.md — JX Browser

Rust Chromium runtime for AI agents: CDP client, isolated
process-per-session manager, MCP server (stdio), REST/WebSocket API,
TypeScript + Python SDKs. No async runtime, minimal dependencies
(serde/serde_json/libc only) — keep it that way unless there's a
measured reason.

## Layout

- `apps/cli` — `jx-browser` binary: CLI commands + MCP stdio transport (`mcp.rs`)
- `crates/jx-core` — types, errors, config, logging, ids
- `crates/jx-platform` — OS specifics: paths, process control, Chromium discovery
- `crates/jx-process` — Chromium spawn/lifecycle/metrics
- `crates/jx-cdp` — CDP over own WebSocket/HTTP implementation
- `crates/jx-dom` — DOM/accessibility/interactive snapshots, locators
- `crates/jx-network` — SSRF policy, network recorder, redaction
- `crates/jx-resource` — adaptive resource controller (suspend/evict plan)
- `crates/jx-permission` — ownership + permission guard
- `crates/jx-session` — Browser/Session/Page API, reaper, warm pool
- `crates/jx-mcp` — MCP tool catalog + JSON-RPC dispatch (shared by stdio and remote HTTP; principal confinement lives here)
- `crates/jx-api` — REST/WebSocket server + viewer + remote MCP (`POST /mcp`, Streamable HTTP)
- `crates/jx-compress` — compact page representation
- `packages/` — TypeScript SDK (bundles its wire types; canonical copy in
  `packages/shared-types/src/index.ts`, keep in sync), Python SDK
- `tests/integration` — MCP e2e against the shipped binary

## Build & test

```bash
cargo build --workspace        # BEFORE cargo test: the MCP e2e drives
                               # target/debug/jx-browser, and cargo test
                               # alone may not relink it (stale binary)
cargo test --workspace         # real-Chromium tests skip without one
cargo fmt --all -- --check
cargo clippy --workspace --all-targets -- -D warnings
```

Real-browser tests need Chromium. Point them at one explicitly:

```bash
export JX_BROWSER_EXECUTABLE=/path/to/chrome
export JX_HEADLESS_SHELL=/path/to/chrome-headless-shell
export JX_BROWSER_NO_SANDBOX=1   # containers/CI without user namespaces
```

SDK e2e tests spawn `jx-browser` from PATH (put `target/debug` on it)
and serve loopback pages allowlisted via a temp `JX_BROWSER_CONFIG`;
no test may require public internet or DNS.

## Rules that matter

- **Never weaken the security defaults to make a test pass.** SSRF
  policy, Fetch-domain request interception, download denial, session
  isolation, and redaction are the product. Fix the test's allowlist
  instead (see `allow_private_urls` usage in e2e tests).
- **No mock implementations.** Config fields, CLI flags, and docs must
  describe behavior that exists. If it isn't wired, don't ship the knob.
- **Measured claims only.** Benchmark before optimizing; report
  before/after on the same host/harness. Comparative claims need the
  same Chromium and page for both sides.
- **Bounded everything.** Queues, lines, frames, threads, tabs,
  sessions, payloads: every input from a page, client, or config file
  gets a cap and a fail-closed path.
- **stdout is protocol** in MCP mode. Diagnostics go to stderr via
  `jx_core::log` (`JX_LOG` level). Never log credentials, cookies, or
  unredacted URLs.
- **Don't hold a session lock while calling manager methods**
  (`list`/`optimize`/`close_session`/`shutdown`/`get` on the same
  session) — they need the same lock. Close/shutdown bound the wait;
  the rest will deadlock.
- **Version bumps are shared**: workspace `Cargo.toml`, both SDK
  package files, shared-types, SDK `clientInfo` strings, CHANGELOG.
- **Don't auto-commit or push** without the owner's go-ahead. Dash
  pushes over SSH with a repo deploy key (real history/tags/workflow
  files); the older Muse GitHub App snapshot pushes are obsolete.

## Known limitations (documented, don't paper over)

- Linux x64 is the tested platform. Windows/macOS code exists behind
  `jx-platform`; Windows has a known session-info CDP hang (see
  `docs/troubleshooting/`).
- Chromium's DevTools endpoint is unauthenticated loopback in the
  default `tcp` transport; same-user local processes are inside the
  trust boundary (see `SECURITY.md`). The opt-in `pipe` transport
  (`cdp_transport: "pipe"`, `--remote-debugging-pipe`) removes the
  listener; raw CDP endpoint and Windows require `tcp`.
- Fetch interception checks each request, but Chromium resolves DNS
  independently — a narrow rebinding TOCTOU remains. WebSocket
  handshakes from pages are not Fetch-intercepted.
