/**
 * End-to-end test of the SDK against the real `jx-browser mcp start` server
 * and the Chromium on this host. Run after `npm run build`:
 *
 *   node --test dist/test/e2e.test.js
 *
 * Skips (with a message) when no Chromium is available.
 */
import { test } from "node:test";
import assert from "node:assert/strict";
import { JXBrowser, JXError } from "../index.js";

const CHROMIUM = process.env.JX_BROWSER_EXECUTABLE;

test("launch, navigate, inspect, screenshot, close", { skip: !CHROMIUM && "set JX_BROWSER_EXECUTABLE" }, async () => {
  const browser = await JXBrowser.launch({
    owner: "sdk-test",
    permission: "NETWORK",
    env: { JX_BROWSER_EXECUTABLE: CHROMIUM!, JX_BROWSER_NO_SANDBOX: "1" },
  });
  try {
    const session = await browser.newSession({ permission: "NETWORK" });
    const tabs = await session.listTabs();
    assert.equal(tabs.length, 1);

    // example.com is a stable, tiny public page.
    const nav = await session.goto("https://example.com");
    assert.match(nav.url, /example\.com/);

    const elements = await session.interactiveElements({});
    assert.ok(Array.isArray(elements));

    const html = await session.content();
    assert.match(html, /<title>Example Domain<\/title>/);

    const shot = await session.screenshot({});
    assert.equal(shot.mimeType, "image/png");
    assert.equal(shot.data.subarray(0, 4).toString("hex"), "89504e47");

    const links = await session.links();
    assert.ok(links.some((l) => l.href.includes("iana.org")));

    const logs = await networkLogsWith(session);
    assert.ok(logs.some((e) => e.event === "request" && e.url.includes("example.com")));

    // Clicking a link locator that does not exist must fail with ElementNotFound.
    await assert.rejects(
      () => session.click({ text: "definitely not on the page" }),
      (err: unknown) => err instanceof JXError && (err.kind === "element_not_found" || /no visible element/.test(err.message)),
    );
  } finally {
    await browser.close();
  }
});

test("permissions: READ can inspect but not navigate", { skip: !CHROMIUM && "set JX_BROWSER_EXECUTABLE" }, async () => {
  const browser = await JXBrowser.launch({
    owner: "sdk-readonly",
    permission: "READ",
    env: { JX_BROWSER_EXECUTABLE: CHROMIUM!, JX_BROWSER_NO_SANDBOX: "1" },
  });
  try {
    const session = await browser.newSession({ owner: "sdk-readonly", permission: "READ" });
    // Read operations work on the initial blank page.
    const dom = await session.content();
    assert.match(dom, /<html/i);
    // Navigation requires INTERACT and is denied.
    await assert.rejects(
      () => session.goto("https://example.com"),
      (err: unknown) => err instanceof JXError && err.kind === "permission_denied",
    );
  } finally {
    await browser.close();
  }
});

test("permissions: INTERACT can navigate and click, but not inspect network", { skip: !CHROMIUM && "set JX_BROWSER_EXECUTABLE" }, async () => {
  const browser = await JXBrowser.launch({
    owner: "sdk-interact",
    permission: "INTERACT",
    env: { JX_BROWSER_EXECUTABLE: CHROMIUM!, JX_BROWSER_NO_SANDBOX: "1" },
  });
  try {
    const session = await browser.newSession({ owner: "sdk-interact", permission: "INTERACT" });
    await session.goto("https://example.com");
    const clicked = await session.click({ css: "a" });
    assert.ok(clicked.element.selector);
    // Network logs require the NETWORK permission.
    await assert.rejects(
      () => session.networkLogs(),
      (err: unknown) => err instanceof JXError && err.kind === "permission_denied",
    );
  } finally {
    await browser.close();
  }
});

async function networkLogsWith(session: import("../index.js").Session) {
  return session.networkLogs();
}
