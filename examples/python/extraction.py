"""Structured extraction: a declarative field schema, no arbitrary JS.

Field problems come back as per-field errors with JSON paths; they
never fail the whole call. Extraction itself is READ; navigating
there needs INTERACT, which is what this example requests.

    pip install -e packages/python-sdk   # from the repo root
    python3 examples/python/extraction.py

Target page: JX_EXAMPLE_URL (default https://example.com, which
matches the heading/paragraph/link schema below). Point it at a
product listing and swap the schema for a ``list`` of objects, e.g.
{"name": "products", "css": ".product", "type": "list", "fields": [...]}.
"""

from __future__ import annotations

import json
import os

from jx_browser import JXBrowser


def main() -> None:
    url = os.environ.get("JX_EXAMPLE_URL", "https://example.com")
    browser = JXBrowser.launch(owner="example", permission="INTERACT")
    try:
        first = browser.list_sessions()[0]
        session = browser.attach(first["id"])

        session.goto(url)
        result = session.extract(
            [
                {"name": "heading", "css": "h1", "type": "text", "required": True},
                {"name": "intro", "css": "p", "type": "text"},
                # Every link as a list of resolved URLs
                # (javascript:/data: rejected).
                {"name": "links", "css": "a", "type": "url", "multiple": True, "max_items": 20},
                # Deliberately absent on the default page: shows a
                # per-field error instead of a raised exception.
                {"name": "price", "css": ".price", "type": "number", "required": True},
            ]
        )

        print("data:", json.dumps(result["data"], indent=2))
        for error in result["errors"]:
            print(f"field error {error['path']}: {error['code']} ({error['message']})")
    finally:
        browser.close()


if __name__ == "__main__":
    main()
