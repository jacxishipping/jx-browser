"""Page-change watching with an optional HMAC-signed webhook.

Poll a locator/text/url condition in the background, get hash
events, optionally POST them signed to a webhook. Start/stop need
NETWORK permission.

    pip install -e packages/python-sdk   # from the repo root
    python3 examples/python/watch_webhook.py

Without JX_EXAMPLE_WEBHOOK_URL this just waits for one change.
Webhooks are operator-gated: the host must be allowlisted in the
config file (JX_BROWSER_CONFIG) under watch.webhook_allowed_hosts,
private/loopback destinations need an exact entry, metadata hosts
are always refused, and the signing secret comes from the env var
named by watch.webhook_secret_env (default
JX_WATCH_WEBHOOK_SECRET, >= 16 chars). Verify deliveries with
HMAC-SHA256 over the raw body against the X-JX-Signature header.

Target page: JX_EXAMPLE_URL; watched text: JX_EXAMPLE_WATCH_TEXT.
"""

from __future__ import annotations

import json
import os

from jx_browser import JXBrowser


def main() -> None:
    url = os.environ.get("JX_EXAMPLE_URL", "https://example.com")
    needle = os.environ.get("JX_EXAMPLE_WATCH_TEXT", "Example Domain")
    webhook_url = os.environ.get("JX_EXAMPLE_WEBHOOK_URL")

    browser = JXBrowser.launch(owner="example", permission="NETWORK")
    try:
        first = browser.list_sessions()[0]
        session = browser.attach(first["id"])

        # Start the watch before navigating so the page load itself
        # is the first change event; in production you would watch a
        # page that changes on its own (price, stock, status).
        spec = {
            "kind": "text",
            "text": needle,
            "interval_ms": 1000,
            "ttl_seconds": 3600,
        }
        if webhook_url:
            spec["webhook_url"] = webhook_url
        started = session.start_watch(spec)
        watch_id = started["watch"]["watch_id"]
        print(f"watching for text {needle!r} (watch {watch_id})")
        if webhook_url:
            print("change events will be POSTed, HMAC-signed, to the webhook")
        session.goto(url)

        # Events carry SHA-256 fingerprints, not page content, unless
        # the watch was started with include_text=True.
        change = session.wait_for_change(watch_id, timeout_ms=60_000)
        print("events:", json.dumps(change["events"], indent=2))

        session.stop_watch(watch_id)
    finally:
        browser.close()


if __name__ == "__main__":
    main()
