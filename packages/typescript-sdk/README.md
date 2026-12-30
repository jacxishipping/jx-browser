# @jx-browser/sdk

TypeScript SDK for [JX Browser](https://github.com/jacxishipping/jx-browser),
the agent-native Chromium runtime. The SDK spawns `jx-browser mcp start`
and speaks MCP over stdio, or connects to a running server's remote
MCP endpoint (`JXBrowser.connect("http://127.0.0.1:8080/mcp", { token })`,
Streamable HTTP, REST bearer auth); all browser logic runs in the
Rust engine. Zero runtime dependencies; wire types are bundled.

```ts
import { JXBrowser } from "@jx-browser/sdk";

const browser = await JXBrowser.launch({ owner: "my-agent", permission: "NETWORK" });
const session = await browser.newSession();
await session.goto("https://example.com");
console.log(await session.text());
const shot = await session.screenshot({ full_page: true });
console.log(shot.mimeType, shot.data.length);
await browser.close();
```

Requires Node 20+ and, for `launch`, the `jx-browser` binary on PATH
(or pass its path/command), plus a Chromium-compatible browser for
the engine to drive (`jx-browser doctor` checks). `connect` needs
only a running server. Apache-2.0.

## Session methods

Navigation/tabs: `goto`, `back`, `forward`, `newPage`, `closePage`,
`listTabs`, `focusTab`, `listPopups`, `waitForPopup`, `setPopupPolicy`, `tabEvents`, `setPermission` (ADMIN), `listPermissions`, `resetPermissions` (ADMIN), `startWatch`/`listWatches`/`waitForChange`/`stopWatch` (page-change watching), `requestHuman`/`waitForHuman`/`takeoverState` (human takeover; launch with `viewerAddr` so the operator can drive the page in the viewer). Actions: `click`, `doubleClick`, `fill`, `type`, `hover`,
`press`, `scroll`, `selectOption`, `check`, `uncheck`, `dragAndDrop`,
`uploadFiles`. Waits/dialogs/downloads: `waitForSelector`,
`waitForText`, `waitForUrl`, `waitForLoadState`, `setDialogPolicy`,
`dialogs`, `download`, `downloads`. Emulation/cookies: `setEmulation`, `getEmulation`
(also a launch option), `cookies`, `setCookie`, `deleteCookies`,
`clearStorage`, `exportStorageState` (ADMIN), `importStorageState` (launch option `storageState`, mutually exclusive with `profile`). Inspection: `content`, `text`, `accessibilityTree`, `ariaSnapshot`,
`interactiveElements`, `links`, `tables`, `compactPage`, `screenshot`,
`fullPageScreenshot`, `elementScreenshot`, `pdf`, `evaluate` (ADMIN), `listFrames`, `waitForFrame`. Network: `networkLogs`, `consoleLogs`, `a11yAudit`, `clipboardRead` (ADMIN), `clipboardWrite`,
`addRouteRule`, `importHar`, `listRouteRules`, `clearRouteRules`, `setBodyCapture`, `pageErrors`, `exportRecording`, `replay`, `captureFrames`, `reload`,
`har`, `trace`. Plus `captureBaseline`, `visualDiff`, `saveProfile`, `checkpoint` (ADMIN), `status`, `close`; browser-level `listCheckpoints` / `restoreCheckpoint` / `deleteCheckpoint` resume sessions after a server restart; `listBaselines` / `deleteBaseline` manage visual baselines.
