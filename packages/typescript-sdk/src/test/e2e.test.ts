/**
 * End-to-end test of the SDK against the real `jx-browser mcp start` server
 * and the Chromium on this host. Run after `npm run build`:
 *
 *   node --test dist/test/e2e.test.js
 *
 * Skips (with a message) when no Chromium is available. The page under test
 * is served locally and allowlisted through `JX_BROWSER_CONFIG`, so the
 * suite needs no public internet or DNS.
 */
import { test } from "node:test";
import assert from "node:assert/strict";
import { createServer, type Server } from "node:http";
import { mkdtempSync, rmSync, writeFileSync } from "node:fs";
import { tmpdir } from "node:os";
import { join } from "node:path";
import { JXBrowser, JXError } from "../index.js";

const CHROMIUM = process.env.JX_BROWSER_EXECUTABLE;

const PAGE = `<!doctype html><html><head><meta name="viewport" content="width=device-width, initial-scale=1"><title>SDK E2E</title><style>
#src{width:120px;height:60px;background:#cde;position:absolute;left:20px;top:420px}
#dst{width:160px;height:80px;background:#dec;position:absolute;left:300px;top:420px}
</style></head><body>
<h1>SDK E2E</h1>
<form id="sdk-form"><label>Your name <input name="your_name" required></label><label>Plan <select name="sdk_plan"><option value="free">Free</option><option value="pro">Pro</option></select></label></form>
<a href='/more'>More</a>
<input id="up" type="file" multiple style="display:none">
<div id="files"></div>
<button id="dbl" type="button">Double</button><div id="dblout">0</div>
<input id="cb" type="checkbox">
<select id="sel"><option value="a">Alpha</option><option value="b">Beta</option></select>
<div id="src" draggable="true">drag me</div>
<div id="dst">drop here</div><div id="dropout"></div>
<div id="root">starting</div><div id="gone">temporary</div>
<button id="confirm" type="button">Confirm</button>
<button id="prompt" type="button">Prompt</button>
<div id="dialogout"></div>
<a id="dl" href="/file" download>download</a>
<button id="fetch" type="button">Fetch</button><div id="fetchout"></div>
<button id="boom" type="button">Boom</button>
<button id="popup" type="button" onclick="window.open('/more','_blank')">Popup</button>
<iframe name="kid" width="300" height="120" srcdoc="&lt;p&gt;kid-content&lt;/p&gt;&lt;input id=&quot;kn&quot;&gt;&lt;button id=&quot;kb&quot; onclick=&quot;document.getElementById('ko').innerText='kid:'+document.getElementById('kn').value&quot;&gt;Kid Go&lt;/button&gt;&lt;div id=&quot;ko&quot;&gt;&lt;/div&gt;"></iframe>
<div id="env"></div>
<script>
  document.getElementById('up').addEventListener('change', e => {
    document.getElementById('files').innerText =
      'up:' + Array.from(e.target.files).map(f => f.name + '=' + f.size).join(',');
  });
  let n = 0;
  document.getElementById('dbl').addEventListener('dblclick', () => {
    document.getElementById('dblout').innerText = String(++n);
  });
  const dst = document.getElementById('dst');
  dst.addEventListener('dragover', e => e.preventDefault());
  dst.addEventListener('drop', e => { e.preventDefault();
    document.getElementById('dropout').innerText = 'dropped'; });
  setTimeout(() => {
    const b = document.createElement('button');
    b.id = 'late'; b.textContent = 'Ready Now';
    document.getElementById('root').appendChild(b);
    document.getElementById('gone').remove();
    history.pushState({}, '', '/done');
  }, 300);
  document.getElementById('confirm').addEventListener('click', () => {
    document.getElementById('dialogout').innerText = 'confirm:' + confirm('sure?');
  });
  document.getElementById('prompt').addEventListener('click', () => {
    document.getElementById('dialogout').innerText = 'prompt:' + prompt('name?', 'default-name');
  });
  document.getElementById('fetch').addEventListener('click', async () => {
    try {
      const r = await fetch('/api/data', { cache: 'no-store' });
      document.getElementById('fetchout').innerText = 'fetch:' + r.status + ':' + (await r.text());
    } catch (e) {
      document.getElementById('fetchout').innerText = 'fetch-error';
    }
  });
  document.getElementById('boom').addEventListener('click', () => {
    setTimeout(() => { throw new Error('sdk e2e boom'); }, 10);
  });
  console.log('sdk-console-hello');
  document.getElementById('env').innerText =
    'env:' + window.innerWidth + ':' + navigator.language + ':' +
    Intl.DateTimeFormat().resolvedOptions().timeZone + ':' + navigator.userAgent;
</script></body></html>`;

/** Serve PAGE on loopback and write a config allowlisting only that page. */
async function localPage(): Promise<{ url: string; env: Record<string, string>; close: () => void }> {
  const server: Server = createServer((req, res) => {
    if (req.url === "/file") {
      res.writeHead(200, {
        "Content-Type": "text/plain",
        "Content-Disposition": "attachment; filename=report.txt",
      });
      res.end("report-body");
    } else if (req.url === "/api/data") {
      res.writeHead(200, { "Content-Type": "text/plain" });
      res.end("real-api");
    } else {
      res.writeHead(200, { "Content-Type": "text/html" });
      res.end(PAGE);
    }
  });
  await new Promise<void>((resolve) => server.listen(0, "127.0.0.1", resolve));
  const address = server.address();
  assert.ok(address && typeof address === "object");
  const url = `http://127.0.0.1:${address.port}/`;

  const dir = mkdtempSync(join(tmpdir(), "jx-browser-sdk-e2e-"));
  const config = join(dir, "config.json");
  writeFileSync(config, JSON.stringify({ network: { allow_private_urls: [url] } }));

  return {
    url,
    env: {
      JX_BROWSER_EXECUTABLE: CHROMIUM!,
      JX_BROWSER_NO_SANDBOX: "1",
      JX_BROWSER_CONFIG: config,
    },
    close: () => {
      server.close();
      rmSync(dir, { recursive: true, force: true });
    },
  };
}

test("launch, navigate, inspect, screenshot, close", { skip: !CHROMIUM && "set JX_BROWSER_EXECUTABLE" }, async () => {
  const page = await localPage();
  const browser = await JXBrowser.launch({ owner: "sdk-test", permission: "NETWORK", env: page.env });
  try {
    const session = await browser.newSession({ permission: "NETWORK" });
    const tabs = await session.listTabs();
    assert.equal(tabs.length, 1);

    const nav = await session.goto(page.url);
    assert.match(nav.url, /127\.0\.0\.1/);

    const elements = await session.interactiveElements({});
    assert.ok(Array.isArray(elements));

    const html = await session.content();
    assert.match(html, /<title>SDK E2E<\/title>/);

    const shot = await session.screenshot({});
    assert.equal(shot.mimeType, "image/png");
    assert.equal(shot.data.subarray(0, 4).toString("hex"), "89504e47");

    const links = await session.links();
    assert.ok(links.some((l) => l.href.includes("/more")));

    const extracted = await session.extract([
      { name: "title", css: "h1", required: true },
      {
        name: "links",
        type: "list",
        css: "a[href]",
        fields: [
          { name: "label", required: true },
          { name: "url", type: "url" },
        ],
      },
      { name: "missing", css: ".nope", required: true },
    ]);
    assert.equal(extracted.data.title, "SDK E2E");
    const exLinks = extracted.data.links as { label: string; url: string }[];
    assert.ok(exLinks.some((l) => l.label === "More" && l.url.includes("/more")));
    assert.deepEqual(
      extracted.errors.map((e) => [e.path, e.code]),
      [["missing", "missing_required"]],
    );

    const schema = await session.formSchema();
    const fieldNames = new Set(schema.fields.map((f) => f.name));
    assert.ok(fieldNames.has("your_name") && fieldNames.has("sdk_plan"), JSON.stringify(schema));
    const dry = await session.fillForm({ "Your name": "Grace" }, { dry_run: true });
    assert.equal(dry.ok, true);
    assert.deepEqual(dry.filled, []);
    const badFill = await session.fillForm({ your_name: "Grace", sdk_plan: "nope" });
    assert.equal(badFill.ok, false);
    assert.equal(badFill.errors[0]?.code, "invalid_option");
    const filled = await session.fillForm({ "Your name": "Grace", sdk_plan: "Pro" });
    assert.equal(filled.ok, true);
    assert.equal(filled.filled.length, 2);

    const logs = await networkLogsWith(session);
    assert.ok(logs.some((e) => e.event === "request" && e.url.includes("127.0.0.1")));

    const audit = await session.a11yAudit();
    const checks = new Set(audit.findings.map((f) => f.check));
    assert.ok(checks.has("form_control_missing_label"), JSON.stringify(audit));
    assert.ok(checks.has("html_missing_lang"), JSON.stringify(audit));
    assert.match(audit.note, /not a WCAG/);

    const consoleLogs = await session.consoleLogs({ level: "log" });
    assert.ok(consoleLogs.logs.some((e) => e.text.includes("sdk-console-hello")));
    assert.ok(consoleLogs.logs.every((e) => e.level === "log"));

    // Clipboard write is INTERACT; read is ADMIN.
    assert.equal((await session.clipboardWrite("sdk-clip")).written, true);
    await assert.rejects(
      () => session.clipboardRead(),
      (err: unknown) => err instanceof JXError && err.kind === "permission_denied",
    );
    const admin = await browser.newSession({ permission: "ADMIN" });
    await admin.goto(page.url);
    await admin.clipboardWrite("sdk-clip-admin");
    assert.equal((await admin.clipboardRead()).text, "sdk-clip-admin");

    // Clicking a locator that never appears auto-waits, then times out
    // naming the blocker.
    await assert.rejects(
      () => session.click({ text: "definitely not on the page" }),
      (err: unknown) => err instanceof JXError && (err.kind === "timeout" || /auto-wait timed out/.test(err.message)),
    );
  } finally {
    await browser.close();
    page.close();
  }
});

test("permissions: READ can inspect but not navigate", { skip: !CHROMIUM && "set JX_BROWSER_EXECUTABLE" }, async () => {
  const page = await localPage();
  const browser = await JXBrowser.launch({ owner: "sdk-readonly", permission: "READ", env: page.env });
  try {
    const session = await browser.newSession({ owner: "sdk-readonly", permission: "READ" });
    // Read operations work on the initial blank page.
    const dom = await session.content();
    assert.match(dom, /<html/i);
    // Navigation requires INTERACT and is denied.
    await assert.rejects(
      () => session.goto(page.url),
      (err: unknown) => err instanceof JXError && err.kind === "permission_denied",
    );
  } finally {
    await browser.close();
    page.close();
  }
});

test("permissions: INTERACT can navigate and click, but not inspect network", { skip: !CHROMIUM && "set JX_BROWSER_EXECUTABLE" }, async () => {
  const page = await localPage();
  const browser = await JXBrowser.launch({ owner: "sdk-interact", permission: "INTERACT", env: page.env });
  try {
    const session = await browser.newSession({ owner: "sdk-interact", permission: "INTERACT" });
    await session.goto(page.url);
    const clicked = await session.click({ css: "a", nth: 0 }); // strict mode: css=a matches 2 links
    assert.ok(clicked.element.selector);
    // Network logs require the NETWORK permission.
    await assert.rejects(
      () => session.networkLogs(),
      (err: unknown) => err instanceof JXError && err.kind === "permission_denied",
    );
  } finally {
    await browser.close();
    page.close();
  }
});

async function networkLogsWith(session: import("../index.js").Session) {
  return session.networkLogs();
}

test("actions, waits, dialogs, downloads, emulation, cookies, routes, page errors", { skip: !CHROMIUM && "set JX_BROWSER_EXECUTABLE" }, async () => {
  const page = await localPage();
  const browser = await JXBrowser.launch({ owner: "sdk-parity", permission: "ADMIN", env: page.env });
  try {
    // Emulation at launch: viewport + locale + user agent on first load.
    const session = await browser.newSession({
      permission: "ADMIN",
      emulation: {
        viewport: { width: 800, height: 600, device_scale_factor: 2, mobile: true, touch: true },
        locale: "de-DE",
        user_agent: "SdkTestAgent/1.0",
      },
    });
    await session.goto(page.url);
    await session.waitForLoadState("load");
    let text = await session.text("#env");
    assert.match(text, /env:800:de-DE:/);
    assert.match(text, /SdkTestAgent\/1\.0/);

    // Waits: delayed element, text, url, detached.
    const waited = await session.waitForSelector("#late", { timeout_ms: 5000 });
    assert.equal(waited.matched, true);
    assert.equal(waited.tag, "button");
    await session.waitForText("ready now", { timeout_ms: 5000 });
    await session.waitForUrl("/done", { timeout_ms: 5000 });
    await session.waitForSelector("#gone", { state: "detached", timeout_ms: 5000 });
    await assert.rejects(
      () => session.waitForSelector("#never", { timeout_ms: 300 }),
      (err: unknown) => err instanceof JXError && err.kind === "timeout",
    );

    // Actions.
    await session.doubleClick({ css: "#dbl" });
    await session.waitForText("1", { selector: "#dblout" });
    await session.check({ css: "#cb" });
    await session.uncheck({ css: "#cb" });
    const selected = await session.selectOption({ css: "#sel" }, "Beta");
    assert.equal(selected.element.tag, "select");
    const dir = mkdtempSync(join(tmpdir(), "jx-sdk-upload-"));
    const f1 = join(dir, "alpha.txt");
    const f2 = join(dir, "beta.txt");
    writeFileSync(f1, "hello");
    writeFileSync(f2, "world!");
    try {
      const up = await session.uploadFiles({ css: "#up" }, [f1, f2]);
      assert.equal(up.files, 2);
      await session.waitForText("up:alpha.txt=5,beta.txt=6", { selector: "#files" });
    } finally {
      rmSync(dir, { recursive: true, force: true });
    }
    const drag = await session.dragAndDrop({ css: "#src" }, { css: "#dst" });
    assert.ok(drag.source.selector && drag.target.selector);
    await session.waitForText("dropped", { selector: "#dropout" });

    // Dialogs: default dismiss, then accept with prompt text.
    await session.click({ css: "#confirm" });
    await session.waitForText("confirm:false", { selector: "#dialogout" });
    const policy = await session.setDialogPolicy("accept", "ada");
    assert.equal(policy.policy, "accept");
    assert.equal(policy.prompt_text_set, true);
    await session.click({ css: "#prompt" });
    await session.waitForText("prompt:ada", { selector: "#dialogout" });
    const dialogs = await session.dialogs();
    assert.equal(dialogs.policy, "accept");
    assert.equal(dialogs.dialogs.length, 2);
    assert.equal(dialogs.dialogs[0]?.action, "dismiss");
    assert.equal(dialogs.dialogs[1]?.type, "prompt");
    assert.ok(!JSON.stringify(dialogs).includes("ada"));

    // Download + listing.
    const dl = await session.download({ css: "#dl" });
    assert.equal(dl.bytes, "report-body".length);
    const downloads = await session.downloads();
    assert.ok(
      downloads.downloads.some((d) => d.filename === "report.txt" && d.state === "completed"),
    );

    // Emulation update merges and applies after reload.
    const state = await session.setEmulation({ timezone: "Europe/Berlin" });
    assert.equal(state.timezone, "Europe/Berlin");
    assert.equal(state.locale, "de-DE");
    await session.goto(page.url);
    text = await session.text("#env");
    assert.match(text, /Europe\/Berlin/);
    const cleared = await session.setEmulation({ clear: true });
    assert.equal(cleared.timezone, null);
    assert.equal(cleared.viewport, null);

    // Cookies + storage.
    assert.equal(await session.setCookie({ name: "sdk_cookie", value: "v1", url: page.url }), "sdk_cookie");
    let cookies = await session.cookies([page.url]);
    assert.ok(cookies.cookies.some((c) => c.name === "sdk_cookie" && c.value === "v1"));
    assert.equal(await session.deleteCookies("sdk_cookie", { url: page.url }), "sdk_cookie");
    cookies = await session.cookies([page.url]);
    assert.ok(!cookies.cookies.some((c) => c.name === "sdk_cookie"));
    await session.setCookie({ name: "sdk_cookie2", value: "v2", url: page.url });
    const clearedStorage = await session.clearStorage();
    assert.match(clearedStorage.cleared_origin, /127\.0\.0\.1/);
    cookies = await session.cookies([page.url]);
    assert.ok(!cookies.cookies.some((c) => c.name === "sdk_cookie2"));

    // Playwright storage state: export shape, launch import.
    await session.setCookie({ name: "state_cookie", value: "sv", url: page.url });
    await session.evaluate("localStorage.setItem('state_token', 'tv'); 'ok'");
    const storageState = await session.exportStorageState();
    assert.deepEqual(Object.keys(storageState).sort(), ["cookies", "origins"]);
    assert.ok(
      storageState.cookies.some(
        (c) => c.name === "state_cookie" && c.value === "sv" && c.expires === -1,
      ),
    );
    assert.ok(
      storageState.origins.some(
        (o) =>
          o.origin === new URL(page.url).origin &&
          o.localStorage.some((e) => e.name === "state_token" && e.value === "tv"),
      ),
    );
    const restoredState = await browser.newSession({ permission: "ADMIN", storageState });
    await restoredState.goto(page.url);
    assert.equal(
      await restoredState.evaluate(
        "document.cookie.includes('state_cookie=sv') && localStorage.getItem('state_token') === 'tv'",
      ),
      true,
    );
    const reimport = await restoredState.importStorageState(storageState);
    assert.equal(reimport.origins, 1);
    await restoredState.close();

    // Route rules: fulfill mocks the API, abort blocks it, clear restores.
    const rule = await session.addRouteRule({
      pattern: "*/api/data",
      action: "fulfill",
      status: 201,
      content_type: "text/plain",
      body: "mocked-api",
    });
    assert.equal(rule.action, "fulfill");
    assert.equal(rule.body_bytes, "mocked-api".length);
    await session.click({ css: "#fetch" });
    await session.waitForText("fetch:201:mocked-api", { selector: "#fetchout" });
    assert.equal((await session.listRouteRules()).length, 1);
    const removed = await session.clearRouteRules(rule.id);
    assert.equal(removed.removed, true);
    await session.addRouteRule({ pattern: "*/api/data", action: "abort", error_reason: "BlockedByClient" });
    await session.click({ css: "#fetch" });
    await session.waitForText("fetch-error", { selector: "#fetchout" });
    const clearedRules = await session.clearRouteRules();
    assert.equal(clearedRules.removed, 1);
    await session.click({ css: "#fetch" });
    await session.waitForText("fetch:200:real-api", { selector: "#fetchout" });

    // HAR import mocks the exact recorded URL; secrets and bodies
    // never appear in the rule list.
    const harReport = await session.importHar({
      log: {
        version: "1.2",
        entries: [
          {
            request: { method: "GET", url: `${new URL(page.url).origin}/api/data`, headers: [] },
            response: {
              status: 200,
              headers: [
                { name: "Content-Type", value: "text/plain" },
                { name: "Authorization", value: "Bearer har-secret" },
              ],
              content: { size: 10, mimeType: "text/plain", text: "har-mocked" },
            },
          },
        ],
      },
    });
    assert.equal(harReport.imported, 1);
    assert.equal(harReport.headers_dropped, 1);
    const harRules = JSON.stringify(await session.listRouteRules());
    assert.ok(!harRules.includes("har-secret") && !harRules.includes("har-mocked"));
    await session.click({ css: "#fetch" });
    await session.waitForText("fetch:200:har-mocked", { selector: "#fetchout" });
    await session.clearRouteRules();

    // ARIA snapshot + strict semantic locators.
    const aria = await session.ariaSnapshot();
    assert.ok(aria.snapshot.includes('- button "Boom"'), aria.snapshot);
    assert.ok(aria.nodes > 0);
    const boom = await session.click({ role: "button", accessible_name: "Boom", exact: true });
    assert.equal(boom.strategy, "role+name");

    // Page errors.
    await session.click({ css: "#boom" });
    let errors = await session.pageErrors();
    for (let i = 0; i < 50 && !errors.errors.some((e) => e.message.includes("sdk e2e boom")); i++) {
      await new Promise((r) => setTimeout(r, 100));
      await session.text(); // any call pumps CDP events into the ring
      errors = await session.pageErrors();
    }
    assert.ok(errors.errors.some((e) => e.message.includes("sdk e2e boom")));
    const clearedErrors = await session.pageErrors({ clear: true });
    assert.ok(clearedErrors.errors.length >= 1);
    assert.equal((await session.pageErrors()).errors.length, 0);

    // Output: PDF, element/clip screenshot, evaluate, getEmulation.
    const pdf = await session.pdf({ landscape: true, print_background: true });
    assert.equal(pdf.mimeType, "application/pdf");
    assert.equal(pdf.data.subarray(0, 5).toString(), "%PDF-");
    const shot = await session.elementScreenshot({ css: "#fetch" });
    assert.equal(shot.data[0], 0x89);
    const clip = await session.screenshot({ clip: { x: 0, y: 0, width: 60, height: 45 } });
    assert.equal(clip.data.readUInt32BE(16), 60);
    assert.equal(clip.data.readUInt32BE(20), 45);
    assert.equal(await session.evaluate("1 + 2"), 3);
    const emu = await session.setEmulation({ locale: "fr-FR" });
    assert.equal((await session.getEmulation()).locale, "fr-FR");
    assert.equal(emu.locale, "fr-FR");
    // Frames: list, wait, fill + click + text inside the iframe.
    const frameWait = await session.waitForFrame({ url_pattern: "srcdoc" });
    assert.equal(frameWait.matched, true);
    const frames = await session.listFrames();
    const kid = frames.frames.find((f) => f.name === "kid");
    assert.ok(kid, `kid frame in ${JSON.stringify(frames)}`);
    assert.equal(kid.main, false);
    await session.fill({ css: "#kn" }, "sdk", { frame_id: kid.id });
    await session.click({ css: "#kb" }, { frame_id: kid.id });
    assert.equal(await session.text("#ko", { frame_id: kid.id }), "kid:sdk");
    const kidCompact = (await session.compactPage({ frame_id: kid.id })) as {
      elements: { label: string }[];
    };
    assert.ok(kidCompact.elements.some((e) => e.label.includes("Kid Go")));
    // Opt-in response-body capture.
    const capture = await session.setBodyCapture(true, 1024);
    assert.equal(capture.enabled, true);
    assert.equal(capture.max_body_bytes, 1024);
    await session.click({ css: "#fetch" });
    await session.waitForText("fetch:200:real-api", { selector: "#fetchout" });
    let logs = await session.networkLogs();
    for (let i = 0; i < 50 && !logs.some((e) => e.body === "real-api"); i++) {
      await new Promise((r) => setTimeout(r, 100));
      logs = await session.networkLogs();
    }
    assert.ok(
      logs.some((e) => e.body === "real-api" && e.body_encoding === "utf-8"),
      `captured body missing: ${JSON.stringify(logs)}`,
    );
    assert.equal((await session.setBodyCapture(false)).enabled, false);

    // Recording export (placeholders, never values), replay, frames.
    await session.reload();
    const recording = await session.exportRecording();
    assert.ok(recording.steps.length > 5);
    assert.ok(recording.placeholders.length > 0);
    assert.ok(!JSON.stringify(recording).includes("alpha.txt"), "upload paths must not leak");
    assert.ok(recording.typescript.includes("process.env."));
    assert.ok(recording.python.includes("os.environ.get"));
    assert.ok(recording.playwright_typescript.includes("@playwright/test"));
    assert.ok(recording.playwright_typescript.includes("process.env."));
    assert.ok(recording.playwright_python.includes("sync_playwright"));
    assert.ok(recording.pytest.includes("def test_recorded_flow(page"));
    const replay = await session.replay(
      [
        { action: "goto", url: page.url },
        { action: "check", locator: { css: "#cb" } },
        { action: "wait_for_selector", selector: "#cb", state: "visible" },
      ],
      { step_timeout_ms: 10000 },
    );
    assert.equal(replay.failed_at, null, JSON.stringify(replay));
    assert.equal(replay.steps_run, 3);
    await assert.rejects(
      () => session.replay([{ action: "evaluate" } as never]),
      (err: unknown) => err instanceof JXError,
    );
    const bundle = await session.captureFrames({ duration_ms: 600, max_frames: 5 });
    assert.equal(bundle.format, "jpeg-frame-bundle");
    assert.ok(bundle.frame_count >= 1 && bundle.frame_count <= 5);
    assert.ok(bundle.frames[0]!.data.length > 100);
    // Popups: captured with opener, adopted, focusable; tab events.
    const opener = (await session.listTabs())[0]!.id;
    await session.click({ css: "#popup" });
    const popup = await session.waitForPopup({ url_pattern: "/more", timeout_ms: 10000 });
    assert.equal(popup.state, "adopted");
    assert.equal(popup.opener_tab_id, opener);
    await session.focusTab(popup.tab_id!);
    await session.waitForText("SDK E2E", { timeout_ms: 10000 });
    await session.focusTab(opener);
    const popups = await session.listPopups();
    assert.equal(popups.popups[popups.popups.length - 1]?.state, "adopted");
    const kinds = (await session.tabEvents()).events.map((e) => e.type);
    assert.ok(kinds.includes("popup_opened") && kinds.includes("tab_opened"), kinds.join(","));
    await session.setPopupPolicy("auto_close");
    await session.click({ css: "#popup" });
    const closed = await session.waitForPopup({ since_seq: popup.seq, timeout_ms: 10000 });
    assert.equal(closed.state, "auto_closed");
    await session.setPopupPolicy("allow");

    // Checkpoints: capture, list, restore into a new session, delete.
    const meta = await session.checkpoint({ name: "sdk-resume", ttl_seconds: 3600 });
    assert.ok(meta.checkpoint_id.startsWith("chk_"), meta.checkpoint_id);
    assert.equal(meta.owner, "sdk-parity");
    assert.ok(meta.tabs.length >= 1);
    const listed = await browser.listCheckpoints();
    assert.ok(listed.checkpoints.some((c) => c.checkpoint_id === meta.checkpoint_id));
    assert.equal((await browser.listCheckpoints("someone-else")).checkpoints.length, 0);
    const { session: restored, report } = await browser.restoreCheckpoint(meta.checkpoint_id, {
      permission: "ADMIN",
    });
    assert.equal(report.checkpoint_id, meta.checkpoint_id);
    assert.ok(report.tabs_restored >= 1);
    assert.ok((await restored.listTabs()).length >= 1);
    await restoredState.close();
    await browser.deleteCheckpoint(meta.checkpoint_id);
    assert.ok(
      !(await browser.listCheckpoints()).checkpoints.some(
        (c) => c.checkpoint_id === meta.checkpoint_id,
      ),
    );

    // Visual baselines: capture, identical diff, change, mask, delete.
    const baseline = await session.captureBaseline("sdk-home");
    assert.equal(baseline.name, "sdk-home");
    assert.ok(baseline.width > 0 && baseline.png_bytes > 0);
    const sameDiff = await session.visualDiff("sdk-home", { max_diff_ratio: 0.01 });
    assert.equal(sameDiff.passed, true, JSON.stringify(sameDiff.regions));
    await session.evaluate("document.querySelector('h1').style.background = '#cc2222'; 'ok'");
    const changedDiff = await session.visualDiff("sdk-home", { include_diff_image: true });
    assert.ok(changedDiff.changed_pixels > 0, JSON.stringify(changedDiff));
    assert.ok(changedDiff.regions.length >= 1);
    assert.ok((changedDiff.diff_image_base64 ?? "").length > 100);
    const maskedDiff = await session.visualDiff("sdk-home", { mask_selectors: ["h1"] });
    assert.ok(maskedDiff.masked_pixels > 0, JSON.stringify(maskedDiff));
    assert.ok(
      maskedDiff.changed_pixels < changedDiff.changed_pixels,
      JSON.stringify(maskedDiff),
    );
    assert.ok(
      (await browser.listBaselines()).baselines.some((b) => b.name === "sdk-home"),
    );
    assert.equal((await browser.listBaselines("someone-else")).baselines.length, 0);
    await browser.deleteBaseline("sdk-home");
    assert.ok(
      !(await browser.listBaselines()).baselines.some((b) => b.name === "sdk-home"),
    );

    // Browser permissions (ADMIN session): grant/list/reset.
    await session.setPermission("geolocation", "granted");
    assert.equal(
      await session.evaluate("navigator.permissions.query({name:'geolocation'}).then(p => p.state)"),
      "granted",
    );
    assert.ok(
      (await session.listPermissions()).permissions.some((p) => p.permission === "geolocation"),
    );
    await session.resetPermissions();
    assert.deepEqual((await session.listPermissions()).permissions, []);

    // Usage accounting: counters moved through the whole flow.
    const usage = await session.usage();
    assert.ok(usage.actions_total > 20, JSON.stringify(usage));
    assert.ok((usage.actions_by_type?.navigate ?? 0) >= 1);
    assert.ok(usage.compact_bytes > 0);
    assert.ok(usage.screenshot_bytes > 0);
    assert.ok(usage.pdf_bytes > 0);
    assert.ok(usage.network_requests > 0);
    assert.ok(usage.network_bytes_in > 0);
    assert.ok(usage.tabs_peak >= 2);
    assert.equal((await session.status()).usage.actions_total, usage.actions_total);
    // Human takeover (agent side): request, bounded wait, timeout.
    const req = await session.requestHuman("captcha", { message: "solve", timeout_ms: 400 });
    assert.equal(req.takeover.status, "awaiting_human");
    assert.equal((await session.takeoverState()).takeover.reason, "captcha");
    assert.equal((await session.waitForHuman(50)).takeover.status, "awaiting_human");
    assert.equal((await session.waitForHuman()).takeover.status, "timeout");
    assert.equal((await session.takeoverState()).audit.length, 1);
    // Page-change watch: baseline, mutation event, list, stop.
    const watch = (await session.startWatch({
      kind: "locator",
      selector: "#dblout",
      interval_ms: 250,
    })).watch;
    assert.equal(watch.state, "active");
    await session.doubleClick({ css: "#dbl" });
    const changed = await session.waitForChange(watch.watch_id, { timeout_ms: 10000 });
    assert.equal(changed.timed_out, false);
    const changeEvent = changed.events[0];
    assert.ok(changeEvent);
    assert.equal(changeEvent.type, "page.changed");
    assert.notEqual(changeEvent.previous_hash, changeEvent.hash);
    assert.equal(changeEvent.text, undefined);
    const watchListed = await session.listWatches();
    assert.ok(watchListed.watches.some((w) => w.watch_id === watch.watch_id));
    assert.equal((await session.stopWatch(watch.watch_id)).watch.state, "stopped");
    // Audit log + live config reload (operator surface).
    const audit = await browser.auditLog(1000);
    assert.ok(audit.entries.some((e) => e.action === "browser_navigate" && e.surface === "mcp"));
    assert.ok(audit.entries.every((e) => e.principal === "operator"));
    const reload = await browser.reloadConfig();
    assert.ok(reload.applied.includes("api_tokens"), JSON.stringify(reload));
    assert.deepEqual(reload.revoked, []);
  } finally {
    await browser.close();
    page.close();
  }
});
