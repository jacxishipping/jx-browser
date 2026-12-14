# Troubleshooting

## `doctor` says chromium NOT FOUND

Install Chromium/Chrome, or point JX Browser at one:

```bash
export JX_BROWSER_EXECUTABLE=/path/to/chrome
# or provision a directory:
jx-browser install --from /path/to/chrome-linux64
```

## Chromium exits during startup

The error includes the tail of the browser log (`chrome.log` in the profile
directory). Common causes:

- **Sandbox failure** (`No usable sandbox` / SIGABRT): the host forbids
  unprivileged user namespaces. Use `--no-sandbox` / `JX_BROWSER_NO_SANDBOX=1`
  on such hosts, or enable user namespaces.
- **Missing shared libraries**: install the Chromium package's dependencies.
- **No space left on device**: profiles live under the data dir; set
  `data_dir` in `jx-browser.json`.

## Navigation is blocked: "private/reserved address"

That is the SSRF policy working. Loopback and private ranges are blocked by
default. For trusted local development, either use an allowlist
(`network.allowed_domains`) or disable the block explicitly in a development
config (`network.block_private_addresses: false`).

## `permission_denied`

The session's agent holds a lower level than the operation needs. Levels are
cumulative: READ < INTERACT < DOWNLOAD < NETWORK < ADMIN. Launch the session
with a higher `permission` or perform the operation with the session owner.

## Headless shell vs full browser

Lightweight mode uses the Chromium headless shell when installed. If a page
needs WebGL, media codecs, extensions or other full-browser features, use
`--mode full` (`mode: "full"` in the API). Never switch mode mid-session: open
a new session instead, so no authentication state is silently lost.

## MCP client cannot find the server

Use the absolute path to the binary in your MCP client configuration, e.g.
`{"command": "/usr/local/bin/jx-browser", "args": ["mcp", "start"]}`. The
server speaks newline-delimited JSON-RPC over stdio and logs nothing to
stdout except protocol messages.
