# TypeScript SDK (`@jx-browser/sdk`)

Client for the JX Browser MCP server. It spawns `jx-browser mcp start`
and speaks MCP over stdio, or connects to a running server's remote
MCP endpoint (Streamable HTTP), and exposes typed async methods.
All browser behavior is implemented by the Rust engine.

## Install and build

```bash
cd packages/typescript-sdk && npm ci && npm run build
```

The SDK bundles its wire types (zero runtime dependencies). The
canonical type definitions live in `packages/shared-types/`; keep the
bundled copy in `src/types.ts` in sync with them.

## Usage

```ts
import { JXBrowser } from "@jx-browser/sdk";

const browser = await JXBrowser.launch({
  owner: "my-agent",
  permission: "NETWORK",        // READ | INTERACT | DOWNLOAD | NETWORK | ADMIN
  mode: "lightweight",          // lightweight | full | headed
});

const session = await browser.newSession();
await session.goto("https://example.com");

const elements = await session.interactiveElements({ element_type: "link" });
await session.click({ text: "More information..." });

const shot = await session.screenshot({ full_page: true });
await shot.data; // Buffer of PNG bytes

await session.close();
await browser.close();
```

Remote (server already running via `jx-browser serve`; the bearer
credential is the REST one — a scoped credential is confined
exactly as over REST):

```ts
const browser = await JXBrowser.connect("http://127.0.0.1:8080/mcp", {
  token: process.env.JX_API_TOKEN,
  permission: "NETWORK",
});
```

## API

- `JXBrowser.launch(options)` / `JXBrowser.connect(url, options)` (remote MCP) / `newSession()` / `listSessions()` / `attach(id)` / `listCheckpoints()` / `restoreCheckpoint(id)` / `deleteCheckpoint(id)` / `close()`
- `Session`: `goto`, `back`, `forward`, `newPage`, `closePage`, `listTabs`, `focusTab`, `listPopups`, `waitForPopup`, `setPopupPolicy`, `tabEvents`, `startWatch`/`listWatches`/`waitForChange`/`stopWatch` (page-change watching; start/stop NETWORK, webhook hosts operator-allowlisted), `setPermission` (ADMIN), `listPermissions`, `resetPermissions` (ADMIN),
  `click`, `doubleClick`, `fill`, `type`, `hover`, `press`, `scroll`,
  `selectOption`, `check`, `uncheck`, `dragAndDrop`, `uploadFiles`,
  `waitForSelector`, `waitForText`, `waitForUrl`, `waitForLoadState`,
  `setDialogPolicy`, `dialogs`, `download`, `downloads`, `setEmulation`, `getEmulation`,
  `cookies`, `setCookie`, `deleteCookies`, `clearStorage`, `exportStorageState` (ADMIN), `importStorageState`, `content`, `text`,
  `accessibilityTree`, `ariaSnapshot`, `interactiveElements`, `links`, `tables`, `extract` (declarative structured extraction, `{data, errors}`), `formSchema`/`fillForm` (form discovery + prevalidated multi-field fill; file fields DOWNLOAD), `screenshot`,
  `fullPageScreenshot`, `elementScreenshot`, `pdf`, `evaluate` (ADMIN), `networkLogs`, `consoleLogs`, `a11yAudit`, `clipboardRead` (ADMIN), `clipboardWrite`, `addRouteRule`, `importHar`,
  `listFrames`, `waitForFrame` (plus `frame_id` options on `click`/`fill`/`text`/`compactPage`/`interactiveElements`), `listRouteRules`, `clearRouteRules`, `setBodyCapture`, `pageErrors`, `exportRecording`, `replay`, `captureFrames`, `reload`, `compactPage`,
  `captureBaseline`, `visualDiff`, `saveProfile`, `checkpoint` (ADMIN), `har`, `trace`, `status`, `close`; `JXBrowser` also has `listCheckpoints` / `restoreCheckpoint` / `deleteCheckpoint` and `listBaselines` / `deleteBaseline` for resume after a server restart
- Launch options include `profile`, `storageState` (Playwright storage state, mutually exclusive with `profile`), `isolation` and `emulation`
  (viewport/locale/timezone/geolocation/user agent, also settable live
  via `setEmulation`).
- `McpClient`: lower-level access for tools the SDK does not wrap.

Errors throw `JXError` with an optional machine-readable `kind`.

## Tests

`node --test dist/test/e2e.test.js` runs against the real MCP server and
Chromium (`JX_BROWSER_EXECUTABLE` must point at a browser; the CLI must be on
`PATH`).
