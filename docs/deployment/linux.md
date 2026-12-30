# Linux deployment

Tested on Ubuntu x86_64. Other distributions work when Chromium's shared
libraries are present.

## Dependencies

- A Chromium-compatible browser. Options:
  - a system package (`chromium`, `google-chrome`) — note Ubuntu's
    `chromium` apt package is a snap transitional package and does not
    work in containers; use Chrome for Testing there,
  - a Chrome-for-Testing / Playwright download (full Chrome plus
    `chrome-headless-shell` for lightweight mode),
  - a provisioned copy under `JX_BROWSER_HOME` (`jx-browser install --from <dir>`),
  - or `jx-browser install --download`, which fetches the pinned
    Chrome for Testing build (full + headless shell) into
    `JX_BROWSER_HOME` — explicit opt-in only; discovery itself never
    downloads. Needs `curl` or `wget`, plus `unzip`/`python3`/`tar`.
- Standard C libraries for Chromium (NSS/fontconfig as required by your
  Chromium build). `jx-browser doctor` reports what it can find,
  whether the data dir is writable, and where config came from.

## Sandbox

Chromium's sandbox needs unprivileged user namespaces. On kernels or
container profiles that forbid them (for example restrictive AppArmor),
Chromium fails to start; run with `--no-sandbox`
(`JX_BROWSER_NO_SANDBOX=1`) only in that case, and prefer fixing the
host configuration for production. Without the sandbox, a compromised
renderer has the service user's full access — compensate with a
dedicated user and container isolation.

## Two ways to run it

- **MCP (`jx-browser mcp start`)** speaks over stdio and is spawned by
  the agent client (or the SDKs). It is not a daemon: under systemd its
  stdin is `/dev/null`, it sees EOF, and exits. Do not put it in a
  service unit.
- **REST (`jx-browser serve`)** is the long-lived service. It binds
  loopback by default; a non-loopback bind requires `JX_API_TOKEN`
  (long random value). The API is plaintext HTTP — put a
  TLS-terminating reverse proxy in front for anything off-host.
  `GET /health` is liveness, `GET /ready` checks Chromium presence.
  Logs go to stderr (`JX_LOG=error|warn|info|debug`).

## systemd

```ini
# /etc/systemd/system/jx-browser.service
[Unit]
Description=JX Browser REST API
After=network.target

[Service]
User=jx-browser
ExecStart=/usr/local/bin/jx-browser serve --addr 127.0.0.1:8080
Environment=JX_BROWSER_EXECUTABLE=/opt/chrome/chrome
Environment=JX_HEADLESS_SHELL=/opt/chrome-headless-shell/chrome-headless-shell
Environment=JX_BROWSER_CONFIG=/etc/jx-browser/config.json
# Put the token in a root-only EnvironmentFile, not the unit:
EnvironmentFile=/etc/jx-browser/env
Restart=on-failure
RestartSec=2
# Hardening
NoNewPrivileges=true
ProtectSystem=strict
ReadWritePaths=/var/lib/jx-browser
PrivateTmp=true

[Install]
WantedBy=multi-user.target
```

`serve` handles SIGTERM: it stops accepting, drains in-flight
requests (10 s), then shuts Chromium down. Set `data_dir` in the config
to `/var/lib/jx-browser` (owned by the service user, mode `0700`).

## Docker

The repo `Dockerfile` builds a static musl binary and packages it
with a pinned Chrome for Testing (full + headless shell) on Debian
slim, running as a non-root user with `tini` as init so Chromium's
children are reaped. Linux amd64 only.

Published on each release as `ghcr.io/jacxishipping/jx-browser`
(`latest` + version tag), or build it yourself:

```bash
docker pull ghcr.io/jacxishipping/jx-browser:latest
# or: docker build -t jx-browser .
docker run --rm -p 8080:8080 \
  -e JX_API_TOKEN=<long-random-value> \
  --cap-add=SYS_ADMIN \
  --cap-drop=ALL \
  -v jx-browser-data:/data \
  ghcr.io/jacxishipping/jx-browser:latest
```

- The image serves on `0.0.0.0:8080`; a non-loopback bind refuses to
  start without `JX_API_TOKEN`, so the operator must set it. The API
  is plaintext HTTP — terminate TLS in front for anything off-host.
- Chromium's sandbox needs user namespaces: `--cap-add=SYS_ADMIN`
  lets it work under Docker's default profile. Without it, pass
  `-e JX_BROWSER_NO_SANDBOX=1` instead and treat the container
  boundary (non-root user, dropped capabilities) as the sandbox; a
  compromised renderer then has the container user's full access.
- Session profiles and downloads land in `/data/jx-browser`; mount a
  volume at `/data` only if they must survive restarts, otherwise let
  them die with the container.
- `GET /ready` is the healthcheck. For MCP instead of REST, override
  the command: `docker run -i --rm jx-browser mcp start` (stdio; the
  token/sandbox notes above still apply to spawned sessions).

## TLS via reverse proxy (recommended off-host)

JX Browser deliberately ships no native TLS. Terminate HTTPS at a
reverse proxy on the same host/network, bind `serve` to loopback,
and tell it which proxies to believe:

```json
{
  "trusted_proxies": ["127.0.0.1"],
  "require_forwarded_https": true
}
```

```nginx
server {
    listen 443 ssl;
    server_name browser.example.com;
    ssl_certificate     /etc/ssl/browser.example.com.crt;
    ssl_certificate_key /etc/ssl/browser.example.com.key;
    location / {
        proxy_pass http://127.0.0.1:8080;
        proxy_http_version 1.1;
        proxy_set_header Upgrade $http_upgrade;
        proxy_set_header Connection "upgrade";
        proxy_set_header Host $host;
        proxy_set_header X-Forwarded-For $remote_addr;
        proxy_set_header X-Forwarded-Proto $scheme;
    }
}
```

Notes that matter:

- The proxy must **overwrite** `X-Forwarded-For` (as above), not
  append client-supplied values; only peers in `trusted_proxies`
  are believed, and the client IP is the first untrusted hop.
- Keep `JX_API_TOKEN` set even behind the proxy; the proxy is not
  the auth boundary. Query-string tokens on WebSocket upgrades can
  land in proxy logs — prefer the `Authorization` header, and
  scrub `token=` from proxy access logs if you use them.
- Rate limits, the failed-auth brake, audit logging and live token
  rotation/revocation (`POST /v1/admin/reload-config`) are built
  in; see docs/api/rest.md.

## Data directories

`$XDG_DATA_HOME/jx-browser` (default `~/.local/share/jx-browser`), or
`data_dir` from config: `profiles/` (one directory per session, swept
when orphaned), `downloads/` (per-session subdirectories), `logs/`.
Directories are forced to `0700` on Unix.

## Configuration & resource limits

Config is read only from the explicit `JX_BROWSER_CONFIG` path
(`jx-browser config` prints effective values; see
`jx-browser.example.json`). A `jx-browser.json` in the working
directory is not auto-loaded. Size `optimization.max_concurrent_sessions`
and `memory_budget_mb` to the host (a headless-shell session is roughly
60–80 MB PSS idle, more on heavy pages); the manager's reaper suspends
idle sessions after `idle_session_timeout`, evicts under memory
pressure, removes dead sessions, and enforces
`session_ttl_seconds` when set.

For a long-lived MCP/REST server, `optimization.warm_pool_size` keeps
that many pre-spawned sessions ready so new sessions start instantly
instead of waiting ~100–300 ms for Chromium; each warm session costs
roughly 60–80 MB PSS on top of the live-session cap. Leave it at `0`
for one-shot CLI use.
