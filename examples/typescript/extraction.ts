/**
 * Structured extraction: a declarative field schema, no arbitrary JS.
 * Field problems come back as per-field errors with JSON paths; they
 * never fail the whole call. Extraction itself is READ; navigating
 * there needs INTERACT, which is what this example requests.
 *
 *   npm install && npm run build && node dist/extraction.js
 *
 * Target page: JX_EXAMPLE_URL (default https://example.com, which
 * matches the heading/paragraph/link schema below). Point it at a
 * product listing and swap the schema for a `list` of objects, e.g.
 * { name: "products", css: ".product", type: "list", fields: [...] }.
 */
import { JXBrowser } from "@jx-browser/sdk";

const url = process.env.JX_EXAMPLE_URL ?? "https://example.com";

const browser = await JXBrowser.launch({ owner: "example", permission: "INTERACT" });
try {
  const [first] = await browser.listSessions();
  if (!first) throw new Error("launch did not create a session");
  const session = await browser.attach(first.id);

  await session.goto(url);
  const result = await session.extract([
    { name: "heading", css: "h1", type: "text", required: true },
    { name: "intro", css: "p", type: "text" },
    // Every link as a list of resolved URLs (javascript:/data: rejected).
    { name: "links", css: "a", type: "url", multiple: true, max_items: 20 },
    // Deliberately absent on the default page: shows a per-field error
    // instead of a thrown exception.
    { name: "price", css: ".price", type: "number", required: true },
  ]);

  console.log("data:", JSON.stringify(result.data, null, 2));
  for (const error of result.errors) {
    console.log(`field error ${error.path}: ${error.code} (${error.message})`);
  }
} finally {
  await browser.close();
}
