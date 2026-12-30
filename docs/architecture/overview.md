# JX Browser architecture

## Goals and constraints

- Agent-native: every capability is a programmatic API, not a GUI workflow.
- Chromium compatibility: the rendering engine is Chromium; JX Browser does
  not fork or patch it.
- Lightweight by default, full-featured when needed, with **measured**
  tradeoffs.
- Cross-platform: OS-specific code lives only in `jx-platform`.
- Secure by default: isolation between agents, SSRF protection, redaction,
  least privilege.

## Process and crate layout

```
┌───────────────────────────────────────────────────────────────────────┐
│ apps/cli  (jx-browser)                                                │
│   CLI commands            MCP server (stdio JSON-RPC)                 │
└───────────────┬───────────────────────────────┬───────────────────────┘
                │                               │
┌───────────────▼─────────────┐   ┌─────────────▼─────────────────────┐
│ jx-session                  │   │ jx-permission                     │
│  Browser  (registry)        │   │  Guard, AgentGrant, Operation     │
│  Session  (isolation)       │   └───────────────────────────────────┘
│  Page     (CDP automation)  │
│  actions  (input events)    │
└──┬──────┬──────┬──────┬─────┘
   │      │      │      │
   │      │      │      └──────────────► jx-resource (adaptive controller)
   │      │      └─────────────────────► jx-network  (recorder, redaction, SSRF policy)
   │      └────────────────────────────► jx-dom      (snapshot, locators)
   │
   ├───────────────────────────────────► jx-process  (Chromium lifecycle, /proc metrics)
   │                                        │
   │                                        └────► jx-cdp (CDP client: own WS + HTTP)
   │
   └───────────────────────────────────► jx-platform (paths, process groups, discovery)

jx-core: shared types/errors/ids/config used by every crate.
```

Dependency rule: `jx-core` depends on nothing; `jx-platform` depends only on
`jx-core`; nothing outside `jx-platform` branches on the operating system.

## Session model

Each **session** is one Chromium process with its own `--user-data-dir`:

```
Browser (manager)
├── Session A (agent A) ── Chromium process ── profile dir A ── tabs
├── Session B (agent B) ── Chromium process ── profile dir B ── tabs
└── Session C (agent C) ── Chromium process ── profile dir C ── tabs
```

Process-per-session costs memory, but gives hard isolation: cookies, local
storage, IndexedDB, cache, permissions, downloads and history cannot leak
between agents, and a crashed or compromised renderer cannot reach another
session's profile. The resource controller bounds the cost: concurrency cap,
idle suspension (`SIGSTOP`/`SIGCONT`, preserving all state), LRU eviction under
memory pressure.

## Runtime selection

| Mode | Binary | Use |
|---|---|---|
| `lightweight` | Chromium headless shell if installed, else full Chromium `--headless=new` | agent browsing, extraction, screenshots |
| `full` | full Chromium `--headless=new` | complex apps, WebGL/WebGPU, media, extensions |
| `headed` | full Chromium | human observation |

Selection happens only at session creation. A session never switches runtime
under an agent, so authentication state and browsing context are never lost.

## Browser lifecycle

1. `jx-browser doctor` / config resolve the Chromium binary.
2. `BrowserProcess::spawn` creates the profile, picks a free loopback port,
   starts Chromium in its own process group, redirects stderr to a log file
   (an unread pipe would deadlock the browser), and waits for the DevTools
   endpoint to answer.
3. `CdpConnection` attaches to a page target.
4. Work happens over CDP.
5. `shutdown`: SIGTERM the process group, wait, SIGKILL, and wait until the
   group is really gone (zygotes and crashpad handlers included).

## Agent intelligence

`jx-dom` runs one self-contained script per snapshot. It walks the DOM,
keeps visible interactive elements, tags each with `data-jx-ref` (`e1`,
`e2`, …) and returns metadata (type, text, accessible name, label,
placeholder, bounding box, selector). Refs are stable until the next
snapshot, which lets an agent inspect once and then act by `ref`.

Locators support CSS, XPath, text, role, accessible name, label, placeholder,
`data-testid`, refs and coordinates, tried in a fixed fallback order; the
result reports which strategy matched. Nothing is assumed to exist: a
missing element is an `element_not_found` error listing every strategy tried.

Snapshots, locators (except XPath), and text extraction traverse the
composed tree, piercing open shadow roots (nested, depth-bounded);
strict-mode counting spans shadow boundaries. Closed shadow roots
stay inaccessible to those surfaces (the CDP accessibility tree still
names their controls).

## Network intelligence

`NetworkRecorder` consumes CDP `Network.*` events into bounded, redacted
`NetworkEvent`s (bounded ring buffer). `NavigationPolicy`
vetoes navigations before they happen: scheme rules, allow/block lists,
private/loopback/link-local/metadata address blocking, DNS rebinding
protection (all resolved addresses are checked, unresolved hosts fail
closed).

## Communication layer

- **MCP over stdio** (implemented): JSON-RPC 2.0, 84 tools, per-session
  permission checks. Each message is handled on its own thread; replies are
  matched by JSON-RPC id and may be written out of order.
- **REST + WebSocket API** (implemented): same operations over HTTP with
  bearer auth, one thread per connection.
- **SDKs** (implemented): TypeScript and Python clients over MCP stdio.

## Concurrency

Sessions are process-per-session for isolation, but nothing serializes
across sessions: the manager's registry lock is held only for map
operations, spawning happens outside it, and each session has its own lock.
Tool calls, navigations and launches for different sessions therefore run
in parallel on both MCP and REST; only calls on the same session queue.

`optimization.warm_pool_size` (default `0`) additionally keeps that many
pre-spawned, never-navigated sessions ready so `new_session` skips Chromium
startup entirely. The pool refills sequentially in the background after a
checkout. Each warm session is a full browser process with a fresh profile,
held in addition to `max_concurrent_sessions` live sessions, so size it
against host memory (roughly 60-80 MB PSS per headless-shell session).

## Error model

One `JxError` type with a stable snake_case `kind` (`invalid_argument`,
`not_found`, `permission_denied`, `element_not_found`, `timeout`,
`browser_unavailable`, `navigation_failed`, `protocol`, `resource_exhausted`,
…), a human message, and optional structured details. The same shape is
serialized over MCP.

## Testing strategy

- Unit tests per crate (pure logic: ids, config, redaction, policy, guard,
  controller, WebSocket framing, base64).
- Integration tests that spawn real Chromium and drive real pages
  (`crates/*/tests/`, `tests/integration`).
- E2E tests of the SDKs against the shipped MCP binary.
- Benchmarks with reproducible JSON output.

Tests that require a browser skip with an explicit message when none is
installed; nothing is ever reported as passing without running.
