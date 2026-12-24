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
  - a provisioned copy under `JX_BROWSER_HOME` (`jx-browser install --from <dir>`).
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

Use Chrome for Testing, a non-root user, and an init process so
Chromium's children are reaped:

```dockerfile
FROM debian:bookworm-slim
# Chrome for Testing + headless shell (pin a version; see
# https://googlechromelabs.github.io/chrome-for-testing/)
ARG CFT_VERSION=131.0.6778.204
RUN apt-get update && apt-get install -y --no-install-recommends \
      ca-certificates curl unzip tini \
      libnss3 libatk1.0-0 libatk-bridge2.0-0 libcups2 libdrm2 \
      libxkbcommon0 libxcomposite1 libxdamage1 libxfixes3 libxrandr2 \
      libgbm1 libasound2 libpango-1.0-0 libcairo2 fonts-liberation \
    && cd /opt \
    && curl -fsSLO https://storage.googleapis.com/chrome-for-testing-public/${CFT_VERSION}/linux64/chrome-linux64.zip \
    && curl -fsSLO https://storage.googleapis.com/chrome-for-testing-public/${CFT_VERSION}/linux64/chrome-headless-shell-linux64.zip \
    && unzip -q chrome-linux64.zip && unzip -q chrome-headless-shell-linux64.zip \
    && rm *.zip && rm -rf /var/lib/apt/lists/* \
    && useradd --create-home --uid 10001 jx
COPY jx-browser /usr/local/bin/jx-browser
USER jx
ENV JX_BROWSER_EXECUTABLE=/opt/chrome-linux64/chrome \
    JX_HEADLESS_SHELL=/opt/chrome-headless-shell-linux64/chrome-headless-shell \
    JX_BROWSER_NO_SANDBOX=1 \
    XDG_DATA_HOME=/home/jx/.local/share
EXPOSE 8080
HEALTHCHECK --interval=30s --timeout=5s \
  CMD curl -fsS http://127.0.0.1:8080/ready || exit 1
ENTRYPOINT ["/usr/bin/tini", "--", "jx-browser", "serve", "--addr", "0.0.0.0:8080"]
```

A non-loopback bind requires `JX_API_TOKEN` at runtime
(`docker run -e JX_API_TOKEN=...`). Mount a volume at
`/home/jx/.local/share/jx-browser` only if profiles/downloads must
survive restarts; otherwise let them die with the container.
`JX_BROWSER_NO_SANDBOX=1` is typical in containers without user
namespaces — the container boundary is then your sandbox, so keep the
non-root user and drop capabilities (`--cap-drop=ALL`).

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
