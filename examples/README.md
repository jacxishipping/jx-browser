# Examples

Runnable TypeScript and Python examples for the JX Browser SDKs. Each
example spawns `jx-browser mcp start` over stdio, so the binary must be
installed and on `PATH` (see `docs/getting-started.md`), with a
Chromium available (`jx-browser doctor`, or
`jx-browser install --download`).

| Example | What it shows |
|---|---|
| `quickstart` | Launch, navigate, read text, screenshot |
| `extraction` | Declarative structured extraction (`extract`) with per-field errors |
| `takeover` | Human-in-the-loop: pause for captcha/login/2FA in the viewer |
| `watch-webhook` | Page-change watch with optional HMAC-signed webhook |
| `checkpoint` | Checkpoint a session and restore it (resume after restart) |

Notes that apply to all of them:

- `JXBrowser.launch()` already opens a first session; the examples
  attach to it instead of opening a second one. Call `newSession()`
  when you want an additional isolated session.
- The target page defaults to `https://example.com`; override with
  `JX_EXAMPLE_URL`. Private/loopback URLs are blocked by the SSRF
  policy unless the operator allowlists them in the config
  (`network.allow_private_urls`, via `JX_BROWSER_CONFIG`).
- Permissions matter: navigation/extraction need INTERACT (extraction
  itself is READ), watching is NETWORK,
  checkpointing is ADMIN. The examples request the level they need.

## TypeScript

```bash
cd examples/typescript
npm install        # links the in-repo SDK (../../packages/typescript-sdk)
npm run build      # tsc -> dist/
node dist/quickstart.js
```

In your own project, depend on `@jx-browser/sdk` instead of the
`file:` link used here (the SDK also ships as a tarball on each
GitHub release).

## Python

```bash
pip install -e packages/python-sdk   # from the repo root
python3 examples/python/quickstart.py
```

In your own project, depend on the `jx-browser` package (also shipped
as a wheel/sdist on each GitHub release).
