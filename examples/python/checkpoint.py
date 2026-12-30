"""Session checkpoint: capture and restore a session.

Captures tabs, cookies/localStorage, emulation, dialog/popup policy
and route rules, then restores into a new session — including after
a server restart, since checkpoints are per-owner credential files
(0600) in the data directory. Checkpointing needs an ADMIN session;
typed text, permission grants, body capture and fulfill bodies are
never persisted.

    pip install -e packages/python-sdk   # from the repo root
    python3 examples/python/checkpoint.py

Target page: JX_EXAMPLE_URL (default https://example.com).
"""

from __future__ import annotations

import os
from datetime import datetime, timezone

from jx_browser import JXBrowser


def main() -> None:
    url = os.environ.get("JX_EXAMPLE_URL", "https://example.com")
    browser = JXBrowser.launch(owner="example", permission="ADMIN")
    try:
        first = browser.list_sessions()[0]
        session = browser.attach(first["id"])

        session.goto(url)
        meta = session.checkpoint(name="example-checkpoint", ttl_seconds=3600)
        expires = datetime.fromtimestamp(
            meta["expires_at_ms"] / 1000, tz=timezone.utc
        ).isoformat()
        print(
            f"checkpoint {meta['checkpoint_id']} "
            f"({len(meta['tabs'])} tab(s), expires {expires})"
        )

        # In production this restore can happen in a later process,
        # after a restart: list_checkpoints() finds it by owner.
        listed = browser.list_checkpoints()
        print(f"owner has {len(listed['checkpoints'])} checkpoint(s)")

        restored, report = browser.restore_checkpoint(
            meta["checkpoint_id"], permission="INTERACT"
        )
        print(f"restored {report['tabs_restored']} tab(s); warnings: {report['warnings']}")
        print("restored page text:\n", restored.text()[:300])

        browser.delete_checkpoint(meta["checkpoint_id"])
        print("checkpoint deleted")
    finally:
        browser.close()


if __name__ == "__main__":
    main()
