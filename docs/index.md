---
layout: home
title: JX Browser — Agent-Native Chromium Runtime for AI Agents
description: >-
  Open-source agent-native Chromium browser runtime in Rust. 97 MCP tools
  over stdio and remote Streamable HTTP, REST/WebSocket API, isolated
  sessions per agent, SSRF policy on every request, TypeScript and Python
  SDKs, Docker image.
---

# JX Browser — the web, built for agents

**JX Browser is an open-source, agent-native browser runtime written in
Rust.** It turns Chromium into a programmable, observable, isolated
resource that AI agents can drive safely — over the Model Context Protocol
(MCP), a REST/WebSocket API, a CLI, or TypeScript and Python SDKs.

- **97 MCP tools** over stdio and remote Streamable HTTP (MCP 2025-06-18)
- **Isolated session per agent** — separate cookies, storage, auth, profile
- **SSRF-safe by default** — private-network and metadata requests blocked
  on every request; downloads denied unless explicitly enabled
- **Permissions & ownership** — READ / INTERACT / DOWNLOAD / NETWORK /
  ADMIN grants, scoped per-agent API tokens, quotas, audit log
- **Small and auditable** — no async runtime, three dependencies total

## Install

```bash
curl -fsSL https://raw.githubusercontent.com/jacxishipping/jx-browser/master/install.sh | sh
jx-browser doctor
```

Docker:

```bash
docker run --rm -p 8080:8080 -e JX_API_TOKEN=change-me \
  --cap-add=SYS_ADMIN -v jx-browser-data:/data \
  ghcr.io/jacxishipping/jx-browser:latest
```

## MCP quick start

```json
{
  "mcpServers": {
    "jx-browser": { "command": "jx-browser", "args": ["mcp", "start"] }
  }
}
```

Works with Claude Code, Cursor, VS Code, Windsurf, and any MCP-capable
client.

## Documentation

- [Getting started](getting-started.md)
- [REST API](api/rest.md)
- [TypeScript SDK](sdk/typescript.md) · [Python SDK](sdk/python.md)
- [Architecture](architecture/overview.md)
- [Security model](security/security-model.md)
- [Deployment on Linux](deployment/linux.md)
- [Benchmarks](benchmarks.md) · [Troubleshooting](troubleshooting/README.md)

Full README, releases, and source:
[github.com/jacxishipping/jx-browser](https://github.com/jacxishipping/jx-browser)
— if it helps your agent, a ⭐ on GitHub helps other builders find it.
