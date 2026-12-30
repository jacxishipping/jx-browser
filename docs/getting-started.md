# Getting started

Install the binary, give it a Chromium, then connect your agent over
MCP (stdio or remote Streamable HTTP) or use an SDK. JX Browser drives your Chromium — it
bundles none, and discovery never downloads one implicitly.

## 1. Install the binary

Linux/macOS (latest release to `~/.local/bin`, no sudo; the download
is verified against the release `SHA256SUMS` and the install aborts
on any mismatch):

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

Or download a release archive manually from
<https://github.com/jacxishipping/jx-browser/releases> and verify it
against `SHA256SUMS` (build provenance:
`gh attestation verify <file> --repo jacxishipping/jx-browser`).
Make sure the install directory is on your `PATH`, then:

```bash
jx-browser --version
```

## 2. Provide a Chromium

```bash
jx-browser doctor
```

`doctor` reports Chromium discovery, config, and paths. If no
Chromium is found, either point at an existing one:

```bash
export JX_BROWSER_EXECUTABLE=/path/to/chrome
```

or explicitly download the pinned Chrome for Testing build (full +
headless shell) into `JX_BROWSER_HOME`:

```bash
jx-browser install --download
jx-browser doctor
```

`install --download` is opt-in only; nothing downloads implicitly.
In containers/CI without user namespaces, set
`JX_BROWSER_NO_SANDBOX=1`.

Quick smoke test:

```bash
jx-browser screenshot https://example.com --out example.png
jx-browser extract https://example.com --interactive
```

## 3. Connect an MCP client

The MCP server speaks stdio:

```bash
jx-browser mcp start
```

stdout is the MCP protocol; diagnostics go to stderr (`JX_LOG`).
Configuration is read only from an explicit `JX_BROWSER_CONFIG` JSON
file (see `jx-browser.example.json`); a `jx-browser.json` in the
working directory is deliberately not auto-loaded.

### Claude Code

```bash
claude mcp add jx-browser -- jx-browser mcp start
```

Or commit a project `.mcp.json`:

```json
{
  "mcpServers": {
    "jx-browser": {
      "command": "jx-browser",
      "args": ["mcp", "start"]
    }
  }
}
```

### Cursor

Add the same server object to `~/.cursor/mcp.json` (or
`.cursor/mcp.json` in a project):

```json
{
  "mcpServers": {
    "jx-browser": {
      "command": "jx-browser",
      "args": ["mcp", "start"]
    }
  }
}
```

### Generic MCP client (stdio)

Any client that launches a stdio MCP server takes the same shape:
command `jx-browser`, args `["mcp", "start"]`. Pass environment
through the client's `env` block when you need it, for example:

```json
{
  "mcpServers": {
    "jx-browser": {
      "command": "jx-browser",
      "args": ["mcp", "start"],
      "env": {
        "JX_BROWSER_CONFIG": "/absolute/path/to/jx-browser.json",
        "JX_BROWSER_EXECUTABLE": "/path/to/chrome"
      }
    }
  }
}
```

Use absolute paths in client configs: the client's working directory
and `PATH` are not your shell's. If `jx-browser` is not found, use
the absolute path to the binary as `command`.

Then ask the agent to launch a session (`browser_launch` with an
`owner` and a `permission` level: READ, INTERACT, DOWNLOAD, NETWORK,
or ADMIN) and navigate. The full tool list is in `docs/api/mcp.md`.

### Remote MCP (Streamable HTTP)

A running server also serves the same 97 tools over MCP's
Streamable HTTP transport (revision 2025-06-18) at `POST /mcp` —
no local binary needed on the client machine:

```bash
JX_API_TOKEN=<long-random-token> jx-browser serve --addr 127.0.0.1:8080
```

Auth is the REST bearer token: the operator token, or a scoped
per-agent token from config (`api_tokens`), which is confined over
remote MCP exactly as over REST (owner forced to the token name,
permission ceiling, session quota, domain allowlist, TTL, rate
limits, audit). Unauthenticated access exists only in the no-token
loopback mode. Disable the endpoint with `"mcp_http_enabled": false`
in config (live-reloadable). For non-loopback exposure terminate
TLS at a reverse proxy (see `docs/deployment/linux.md`) — bearer
tokens over plain HTTP are visible on the wire.

Claude Code:

```bash
claude mcp add --transport http jx-browser http://127.0.0.1:8080/mcp \
  --header "Authorization: Bearer $JX_API_TOKEN"
```

Cursor (`~/.cursor/mcp.json`) and generic Streamable HTTP clients:

```json
{
  "mcpServers": {
    "jx-browser": {
      "url": "http://127.0.0.1:8080/mcp",
      "headers": { "Authorization": "Bearer <token>" }
    }
  }
}
```

The endpoint is stateful per MCP session: `initialize` returns an
`Mcp-Session-Id` header the client sends on later requests (plus
`MCP-Protocol-Version: 2025-06-18`); `DELETE /mcp` terminates the
session, and an expired/unknown id answers `404` so the client
re-initializes. There is no standalone SSE stream (`GET /mcp`
answers `405`) because the server never initiates messages; POST
replies are JSON, or a single SSE event for SSE-only clients.

### Human takeover viewer

To let a human solve a captcha/login/2FA in the page, also serve
the authenticated REST/viewer from the MCP process:

```bash
JX_API_TOKEN=choose-a-token jx-browser mcp start --viewer-addr 127.0.0.1:8080
```

In a client config that is `"args": ["mcp", "start", "--viewer-addr",
"127.0.0.1:8080"]` plus `"JX_API_TOKEN"` in `env`. Open
`http://127.0.0.1:8080/`, paste the token, and use Done/Cancel when
the agent requests help. A non-loopback viewer address requires the
token. Alternatively run the standalone API server:
`jx-browser serve --addr 127.0.0.1:8080` (see `docs/api/rest.md`).

## 4. Or use an SDK

The TypeScript and Python SDKs spawn `jx-browser mcp start` for you,
or connect to a running server's remote MCP endpoint
(`JXBrowser.connect(url, { token })` / `JXBrowser.connect(url, token=...)`).
They ship as artifacts on each GitHub release (npm tarball, Python
wheel/sdist); from a repo checkout:

```bash
cd packages/typescript-sdk && npm ci && npm run build   # @jx-browser/sdk
pip install -e packages/python-sdk                      # jx-browser
```

Runnable examples for both — quickstart, structured extraction,
takeover, page-change watching with webhooks, and checkpoints — are
in [`examples/`](../examples/README.md). SDK references:
`docs/sdk/typescript.md`, `docs/sdk/python.md`.

## Next steps

- `docs/api/mcp.md` — the 97 MCP tools and permission levels
- `docs/api/rest.md` — REST/WebSocket API and the live viewer
- `docs/security/security-model.md` — SSRF policy, isolation, tokens
- `docs/deployment/linux.md` — serving, Docker, reverse-proxy TLS
- `jx-browser.example.json` — annotated-by-example configuration;
  validate yours with `jx-browser config validate <file>`
