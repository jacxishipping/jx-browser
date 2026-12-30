/**
 * Page-change watching: poll a locator/text/url condition in the
 * background, get hash events, optionally POST them HMAC-signed to a
 * webhook. Start/stop need NETWORK permission.
 *
 *   npm install && npm run build && node dist/watch-webhook.js
 *
 * Without JX_EXAMPLE_WEBHOOK_URL this just waits for one change.
 * Webhooks are operator-gated: the host must be allowlisted in the
 * config file (JX_BROWSER_CONFIG) under watch.webhook_allowed_hosts,
 * private/loopback destinations need an exact entry, metadata hosts
 * are always refused, and the signing secret comes from the env var
 * named by watch.webhook_secret_env (default
 * JX_WATCH_WEBHOOK_SECRET, >= 16 chars). Verify deliveries with
 * HMAC-SHA256 over the raw body against the X-JX-Signature header.
 *
 * Target page: JX_EXAMPLE_URL; watched text: JX_EXAMPLE_WATCH_TEXT.
 */
import { JXBrowser } from "@jx-browser/sdk";

const url = process.env.JX_EXAMPLE_URL ?? "https://example.com";
const needle = process.env.JX_EXAMPLE_WATCH_TEXT ?? "Example Domain";
const webhookUrl = process.env.JX_EXAMPLE_WEBHOOK_URL;

const browser = await JXBrowser.launch({ owner: "example", permission: "NETWORK" });
try {
  const [first] = await browser.listSessions();
  if (!first) throw new Error("launch did not create a session");
  const session = await browser.attach(first.id);

  // Start the watch before navigating so the page load itself is
  // the first change event; in production you would watch a page
  // that changes on its own (price, stock, status).
  const started = await session.startWatch({
    kind: "text",
    text: needle,
    interval_ms: 1000,
    ttl_seconds: 3600,
    ...(webhookUrl ? { webhook_url: webhookUrl } : {}),
  });
  const watchId = started.watch.watch_id;
  console.log(`watching for text ${JSON.stringify(needle)} (watch ${watchId})`);
  if (webhookUrl) console.log("change events will be POSTed, HMAC-signed, to the webhook");
  await session.goto(url);

  // Events carry SHA-256 fingerprints, not page content, unless the
  // watch was started with include_text: true.
  const change = await session.waitForChange(watchId, { timeout_ms: 60_000 });
  console.log("events:", JSON.stringify(change.events, null, 2));

  await session.stopWatch(watchId);
} finally {
  await browser.close();
}
