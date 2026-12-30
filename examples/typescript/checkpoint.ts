/**
 * Session checkpoint: capture tabs, cookies/localStorage, emulation,
 * dialog/popup policy and route rules, then restore into a new
 * session — including after a server restart, since checkpoints are
 * per-owner credential files (0600) in the data directory.
 * Checkpointing needs an ADMIN session; typed text, permission
 * grants, body capture and fulfill bodies are never persisted.
 *
 *   npm install && npm run build && node dist/checkpoint.js
 *
 * Target page: JX_EXAMPLE_URL (default https://example.com).
 */
import { JXBrowser } from "@jx-browser/sdk";

const url = process.env.JX_EXAMPLE_URL ?? "https://example.com";

const browser = await JXBrowser.launch({ owner: "example", permission: "ADMIN" });
try {
  const [first] = await browser.listSessions();
  if (!first) throw new Error("launch did not create a session");
  const session = await browser.attach(first.id);

  await session.goto(url);
  const meta = await session.checkpoint({ name: "example-checkpoint", ttl_seconds: 3600 });
  console.log(`checkpoint ${meta.checkpoint_id} (${meta.tabs.length} tab(s), expires ${new Date(meta.expires_at_ms).toISOString()})`);

  // In production this restore can happen in a later process, after a
  // restart: listCheckpoints() finds it by owner.
  const listed = await browser.listCheckpoints();
  console.log(`owner has ${listed.checkpoints.length} checkpoint(s)`);

  const { session: restored, report } = await browser.restoreCheckpoint(meta.checkpoint_id, {
    permission: "INTERACT",
  });
  console.log(`restored ${report.tabs_restored} tab(s); warnings:`, report.warnings);
  console.log("restored page text:\n", (await restored.text()).slice(0, 300));

  await browser.deleteCheckpoint(meta.checkpoint_id);
  console.log("checkpoint deleted");
} finally {
  await browser.close();
}
