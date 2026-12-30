"""Quickstart: launch, navigate, read text, take a screenshot.

    pip install -e packages/python-sdk   # from the repo root
    python3 examples/python/quickstart.py

Requires `jx-browser` on PATH and a Chromium (`jx-browser doctor`).
Target page: JX_EXAMPLE_URL (default https://example.com).
"""

from __future__ import annotations

import os

from jx_browser import JXBrowser


def main() -> None:
    url = os.environ.get("JX_EXAMPLE_URL", "https://example.com")
    browser = JXBrowser.launch(owner="example", permission="INTERACT")
    try:
        # launch() already opened a first session; attach to it.
        first = browser.list_sessions()[0]
        session = browser.attach(first["id"])

        session.goto(url)
        print("page text:\n", session.text()[:500])

        links = session.links()
        print(f"\n{len(links)} link(s):")
        for link in links[:10]:
            print(f"  {link['text']} -> {link['href']}")

        shot = session.screenshot(full_page=True)
        shot.save("quickstart.png")
        print(f"\nscreenshot: quickstart.png ({shot.mime_type}, {len(shot.data)} bytes)")
    finally:
        browser.close()


if __name__ == "__main__":
    main()
