"""Human-in-the-loop takeover: pause for captcha/login/2FA.

The agent pauses, a human drives the page in the authenticated
viewer and marks done, then the agent resumes. The agent cannot
complete its own request.

    pip install -e packages/python-sdk   # from the repo root
    JX_API_TOKEN=choose-a-token python3 examples/python/takeover.py

viewer_addr serves REST/viewer inside the MCP process, sharing the
same sessions. Open the printed viewer URL, solve the challenge,
click Done. Non-loopback viewer addresses require JX_API_TOKEN.
Target page: JX_EXAMPLE_URL (default https://example.com).
"""

from __future__ import annotations

import os
import sys

from jx_browser import JXBrowser


def main() -> int:
    url = os.environ.get("JX_EXAMPLE_URL", "https://example.com")
    viewer_addr = os.environ.get("JX_EXAMPLE_VIEWER_ADDR", "127.0.0.1:8080")
    if not os.environ.get("JX_API_TOKEN"):
        print("set JX_API_TOKEN: the viewer is authenticated with it", file=sys.stderr)
        return 2

    browser = JXBrowser.launch(
        owner="example", permission="INTERACT", viewer_addr=viewer_addr
    )
    try:
        first = browser.list_sessions()[0]
        session = browser.attach(first["id"])

        session.goto(url)
        print(f"viewer: http://{viewer_addr}/ (sign in with JX_API_TOKEN)")
        print("requesting human help; solve it in the viewer and click Done...")

        session.request_human(
            "captcha",
            message="Please solve the challenge on this page.",
            timeout_ms=5 * 60_000,
        )
        result = session.wait_for_human()
        status = result["takeover"]["status"]
        print("takeover outcome:", status)

        if status == "done":
            print("resuming; page text now:\n", session.text()[:500])
    finally:
        browser.close()
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
