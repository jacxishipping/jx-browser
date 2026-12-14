"""End-to-end tests against the real `jx-browser mcp start` and Chromium.

Run with the CLI on PATH and pytest installed:

    PATH=../../target/debug:$PATH \\
    JX_BROWSER_EXECUTABLE=/path/to/chrome pytest -q
"""

from __future__ import annotations

import os

import pytest

from jx_browser import JXBrowser, JXError

CHROMIUM = os.environ.get("JX_BROWSER_EXECUTABLE")

pytestmark = pytest.mark.skipif(not CHROMIUM, reason="set JX_BROWSER_EXECUTABLE to run browser tests")

ENV = {"JX_BROWSER_EXECUTABLE": CHROMIUM or "", "JX_BROWSER_NO_SANDBOX": "1"}


@pytest.fixture()
def browser() -> JXBrowser:
    b = JXBrowser.launch(owner="pytest", permission="NETWORK", env=ENV)
    yield b
    b.close()


def test_navigate_inspect_and_screenshot(browser: JXBrowser) -> None:
    session = browser.new_session(permission="NETWORK")
    nav = session.goto("https://example.com")
    assert "example.com" in nav["url"]

    html = session.content()
    assert "<title>Example Domain</title>" in html

    elements = session.interactive_elements()
    assert isinstance(elements, list)

    shot = session.screenshot()
    assert shot.mime_type == "image/png"
    assert shot.data.startswith(b"\x89PNG\r\n\x1a\n")

    links = session.links()
    assert any("iana.org" in link["href"] for link in links)

    logs = session.network_logs()
    assert any(e["event"] == "request" and "example.com" in e["url"] for e in logs)


def test_permissions_enforced(browser: JXBrowser) -> None:
    session = browser.new_session(owner="readonly", permission="READ")
    assert session.content()  # read works on the blank page
    with pytest.raises(JXError) as exc:
        session.goto("https://example.com")
    assert exc.value.kind == "permission_denied"


def test_tabs_and_close(browser: JXBrowser) -> None:
    session = browser.new_session()
    assert len(session.list_tabs()) == 1
    tab_id = session.new_page()
    assert len(session.list_tabs()) == 2
    session.close_page(tab_id)
    assert len(session.list_tabs()) == 1
    with pytest.raises(JXError):
        session.close_page(session.list_tabs()[0]["id"])  # last tab cannot close
