"""End-to-end tests against the real `jx-browser mcp start` and Chromium.

Run with the CLI on PATH and pytest installed:

    PATH=../../target/debug:$PATH \\
    JX_BROWSER_EXECUTABLE=/path/to/chrome pytest -q

The page under test is served locally and allowlisted through
``JX_BROWSER_CONFIG``, so the suite needs no public internet or DNS.
"""

from __future__ import annotations

import json
import os
import tempfile
import threading
from collections.abc import Iterator
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer

import pytest

from jx_browser import JXBrowser, JXError

CHROMIUM = os.environ.get("JX_BROWSER_EXECUTABLE")

pytestmark = pytest.mark.skipif(not CHROMIUM, reason="set JX_BROWSER_EXECUTABLE to run browser tests")

PAGE = (
    "<!doctype html><html><head><title>SDK E2E</title></head>"
    "<body><h1>SDK E2E</h1><a href='/more'>More</a></body></html>"
)


class _Handler(BaseHTTPRequestHandler):
    def do_GET(self) -> None:  # noqa: N802 - http.server API
        body = PAGE.encode()
        self.send_response(200)
        self.send_header("Content-Type", "text/html")
        self.send_header("Content-Length", str(len(body)))
        self.end_headers()
        self.wfile.write(body)

    def log_message(self, *args: object) -> None:
        pass


@pytest.fixture(scope="module")
def page_url() -> Iterator[str]:
    server = ThreadingHTTPServer(("127.0.0.1", 0), _Handler)
    threading.Thread(target=server.serve_forever, daemon=True).start()
    yield f"http://127.0.0.1:{server.server_address[1]}/"
    server.shutdown()


@pytest.fixture()
def browser(page_url: str) -> Iterator[JXBrowser]:
    # Only this local page is allowlisted; the default private-address
    # policy still blocks every other loopback/private URL.
    with tempfile.NamedTemporaryFile("w", suffix=".json", delete=False) as config:
        json.dump({"network": {"allow_private_urls": [page_url]}}, config)
        config_path = config.name
    env = {
        "JX_BROWSER_EXECUTABLE": CHROMIUM or "",
        "JX_BROWSER_NO_SANDBOX": "1",
        "JX_BROWSER_CONFIG": config_path,
    }
    b = JXBrowser.launch(owner="pytest", permission="NETWORK", env=env)
    yield b
    b.close()
    os.unlink(config_path)


def test_navigate_inspect_and_screenshot(browser: JXBrowser, page_url: str) -> None:
    session = browser.new_session(permission="NETWORK")
    nav = session.goto(page_url)
    assert "127.0.0.1" in nav["url"]

    html = session.content()
    assert "<title>SDK E2E</title>" in html

    elements = session.interactive_elements()
    assert isinstance(elements, list)

    shot = session.screenshot()
    assert shot.mime_type == "image/png"
    assert shot.data.startswith(b"\x89PNG\r\n\x1a\n")

    links = session.links()
    assert any("/more" in link["href"] for link in links)

    logs = session.network_logs()
    assert any(e["event"] == "request" and "127.0.0.1" in e["url"] for e in logs)


def test_permissions_enforced(browser: JXBrowser, page_url: str) -> None:
    session = browser.new_session(owner="readonly", permission="READ")
    assert session.content()  # read works on the blank page
    with pytest.raises(JXError) as exc:
        session.goto(page_url)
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
