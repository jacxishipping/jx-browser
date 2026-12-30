/**
 * Human-in-the-loop takeover: the agent pauses on a captcha/login/2FA,
 * a human drives the page in the authenticated viewer and marks done,
 * then the agent resumes. The agent cannot complete its own request.
 *
 *   JX_API_TOKEN=choose-a-token npm install && npm run build
 *   JX_API_TOKEN=choose-a-token node dist/takeover.js
 *
 * viewerAddr serves REST/viewer inside the MCP process, sharing the
 * same sessions. Open the printed viewer URL, solve the challenge,
 * click Done. Non-loopback viewer addresses require JX_API_TOKEN.
 * Target page: JX_EXAMPLE_URL (default https://example.com).
 */
import { JXBrowser } from "@jx-browser/sdk";

const url = process.env.JX_EXAMPLE_URL ?? "https://example.com";
const viewerAddr = process.env.JX_EXAMPLE_VIEWER_ADDR ?? "127.0.0.1:8080";
if (!process.env.JX_API_TOKEN) {
  console.error("set JX_API_TOKEN: the viewer is authenticated with it");
  process.exit(2);
}

const browser = await JXBrowser.launch({
  owner: "example",
  permission: "INTERACT",
  viewerAddr,
});
try {
  const [first] = await browser.listSessions();
  if (!first) throw new Error("launch did not create a session");
  const session = await browser.attach(first.id);

  await session.goto(url);
  console.log(`viewer: http://${viewerAddr}/ (sign in with JX_API_TOKEN)`);
  console.log("requesting human help; solve it in the viewer and click Done...");

  await session.requestHuman("captcha", {
    message: "Please solve the challenge on this page.",
    timeout_ms: 5 * 60_000,
  });
  const result = await session.waitForHuman();
  console.log("takeover outcome:", result.takeover.status);

  if (result.takeover.status === "done") {
    console.log("resuming; page text now:\n", (await session.text()).slice(0, 500));
  }
} finally {
  await browser.close();
}
