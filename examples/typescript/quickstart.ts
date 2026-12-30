/**
 * Quickstart: launch, navigate, read text, take a screenshot.
 *
 *   npm install && npm run build && node dist/quickstart.js
 *
 * Requires `jx-browser` on PATH and a Chromium (`jx-browser doctor`).
 * Target page: JX_EXAMPLE_URL (default https://example.com).
 */
import { writeFileSync } from "node:fs";
import { JXBrowser } from "@jx-browser/sdk";

const url = process.env.JX_EXAMPLE_URL ?? "https://example.com";

const browser = await JXBrowser.launch({ owner: "example", permission: "INTERACT" });
try {
  // launch() already opened a first session; attach to it.
  const [first] = await browser.listSessions();
  if (!first) throw new Error("launch did not create a session");
  const session = await browser.attach(first.id);

  await session.goto(url);
  console.log("title text:\n", (await session.text()).slice(0, 500));

  const links = await session.links();
  console.log(`\n${links.length} link(s):`);
  for (const link of links.slice(0, 10)) console.log(`  ${link.text} -> ${link.href}`);

  const shot = await session.screenshot({ full_page: true });
  writeFileSync("quickstart.png", shot.data);
  console.log(`\nscreenshot: quickstart.png (${shot.mimeType}, ${shot.data.length} bytes)`);
} finally {
  await browser.close();
}
