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

const PAGE =
  "<!doctype html><html><head><title>SDK E2E</title></head>" +
  "<body><h1>SDK E2E</h1><a href='/more'>More</a></body></html>";

/** Serve PAGE on loopback and write a config allowlisting only that page. */
async function localPage(): Promise<{ url: string; env: Record<string, string>; close: () => void }> {
  const server: Server = createServer((_req, res) => {
    res.writeHead(200, { "Content-Type": "text/html" });
    res.end(PAGE);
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

    const logs = await networkLogsWith(session);
    assert.ok(logs.some((e) => e.event === "request" && e.url.includes("127.0.0.1")));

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
    const clicked = await session.click({ css: "a" });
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
