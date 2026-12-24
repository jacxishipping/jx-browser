# Linux deployment

Tested on Ubuntu 26.04 x86_64. Other distributions work when Chromium's shared
libraries are present.

## Dependencies

- A Chromium-compatible browser. Options:
  - a system package (`chromium`, `google-chrome`),
  - a Chrome-for-Testing / Playwright download,
  - a provisioned copy under `JX_BROWSER_HOME` (`jx-browser install --from <dir>`).
- Standard C libraries for Chromium (GTK/NSS/fontconfig as required by your
  Chromium package). `jx-browser doctor` reports what it can find.

## Sandbox

Chromium's sandbox needs unprivileged user namespaces. On kernels or container
profiles that forbid them (for example restrictive AppArmor), Chromium fails to
start; run with `--no-sandbox` (`JX_BROWSER_NO_SANDBOX=1`) only in that case,
and prefer fixing the host configuration for production.

## Running as a service

A systemd user unit keeps the MCP/HTTP server available:

```ini
# ~/.config/systemd/user/jx-browser.service
[Unit]
Description=JX Browser MCP server
After=network.target

[Service]
ExecStart=/usr/local/bin/jx-browser mcp start
Environment=JX_BROWSER_EXECUTABLE=/usr/bin/chromium
Restart=on-failure
RestartSec=2

[Install]
WantedBy=default.target
```

```bash
systemctl --user daemon-reload
systemctl --user enable --now jx-browser
journalctl --user -u jx-browser -f
```

## Docker

```dockerfile
FROM ubuntu:26.04
RUN apt-get update && apt-get install -y --no-install-recommends \
    chromium ca-certificates && rm -rf /var/lib/apt/lists/*
COPY jx-browser /usr/local/bin/jx-browser
ENV JX_BROWSER_EXECUTABLE=/usr/bin/chromium JX_BROWSER_NO_SANDBOX=1
ENTRYPOINT ["jx-browser", "mcp", "start"]
```

Mount a volume for `~/.local/share/jx-browser` to keep profiles and downloads.

## Data directories

`$XDG_DATA_HOME/jx-browser` (default `~/.local/share/jx-browser`):
`profiles/` (one directory per session), `downloads/`, `logs/`.

## Resource limits

Configuration lives in `jx-browser.json` (`jx-browser config` prints the
effective values; see `jx-browser.example.json`). Set `data_dir` to move state
off a small root filesystem, and `optimization.memory_budget_mb` /
`max_concurrent_sessions` to fit the host.

For a long-lived MCP/REST server, `optimization.warm_pool_size` keeps that
many pre-spawned sessions ready so new sessions start instantly instead of
waiting ~100-300 ms for Chromium; each warm session costs roughly 60-80 MB
PSS (headless shell) on top of the live-session cap. Leave it at `0` for
one-shot CLI use.
