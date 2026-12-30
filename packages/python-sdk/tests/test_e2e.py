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
import time
from collections.abc import Iterator
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer

import pytest

from jx_browser import JXBrowser, JXError

CHROMIUM = os.environ.get("JX_BROWSER_EXECUTABLE")

pytestmark = pytest.mark.skipif(not CHROMIUM, reason="set JX_BROWSER_EXECUTABLE to run browser tests")

PAGE = """<!doctype html><html><head><meta name="viewport" content="width=device-width, initial-scale=1"><title>SDK E2E</title><style>
#src{width:120px;height:60px;background:#cde;position:absolute;left:20px;top:420px}
#dst{width:160px;height:80px;background:#dec;position:absolute;left:300px;top:420px}
</style></head><body>
<h1>SDK E2E</h1>
<form id="sdk-form"><label>Your name <input name="your_name" required></label><label>Plan <select name="sdk_plan"><option value="free">Free</option><option value="pro">Pro</option></select></label></form>
<a href='/more'>More</a>
<input id="up" type="file" multiple style="display:none">
<div id="files"></div>
<button id="dbl" type="button">Double</button><div id="dblout">0</div>
<input id="cb" type="checkbox">
<select id="sel"><option value="a">Alpha</option><option value="b">Beta</option></select>
<div id="src" draggable="true">drag me</div>
<div id="dst">drop here</div><div id="dropout"></div>
<div id="root">starting</div><div id="gone">temporary</div>
<button id="confirm" type="button">Confirm</button>
<button id="prompt" type="button">Prompt</button>
<div id="dialogout"></div>
<a id="dl" href="/file" download>download</a>
<button id="fetch" type="button">Fetch</button><div id="fetchout"></div>
<button id="boom" type="button">Boom</button>
<button id="popup" type="button" onclick="window.open('/more','_blank')">Popup</button>
<iframe name="kid" width="300" height="120" srcdoc="&lt;p&gt;kid-content&lt;/p&gt;&lt;input id=&quot;kn&quot;&gt;&lt;button id=&quot;kb&quot; onclick=&quot;document.getElementById('ko').innerText='kid:'+document.getElementById('kn').value&quot;&gt;Kid Go&lt;/button&gt;&lt;div id=&quot;ko&quot;&gt;&lt;/div&gt;"></iframe>
<div id="env"></div>
<script>
  document.getElementById('up').addEventListener('change', e => {
    document.getElementById('files').innerText =
      'up:' + Array.from(e.target.files).map(f => f.name + '=' + f.size).join(',');
  });
  let n = 0;
  document.getElementById('dbl').addEventListener('dblclick', () => {
    document.getElementById('dblout').innerText = String(++n);
  });
  const dst = document.getElementById('dst');
  dst.addEventListener('dragover', e => e.preventDefault());
  dst.addEventListener('drop', e => { e.preventDefault();
    document.getElementById('dropout').innerText = 'dropped'; });
  setTimeout(() => {
    const b = document.createElement('button');
    b.id = 'late'; b.textContent = 'Ready Now';
    document.getElementById('root').appendChild(b);
    document.getElementById('gone').remove();
    history.pushState({}, '', '/done');
  }, 300);
  document.getElementById('confirm').addEventListener('click', () => {
    document.getElementById('dialogout').innerText = 'confirm:' + confirm('sure?');
  });
  document.getElementById('prompt').addEventListener('click', () => {
    document.getElementById('dialogout').innerText = 'prompt:' + prompt('name?', 'default-name');
  });
  document.getElementById('fetch').addEventListener('click', async () => {
    try {
      const r = await fetch('/api/data', { cache: 'no-store' });
      document.getElementById('fetchout').innerText = 'fetch:' + r.status + ':' + (await r.text());
    } catch (e) {
      document.getElementById('fetchout').innerText = 'fetch-error';
    }
  });
  document.getElementById('boom').addEventListener('click', () => {
    setTimeout(() => { throw new Error('sdk e2e boom'); }, 10);
  });
  console.log('sdk-console-hello');
  document.getElementById('env').innerText =
    'env:' + window.innerWidth + ':' + navigator.language + ':' +
    Intl.DateTimeFormat().resolvedOptions().timeZone + ':' + navigator.userAgent;
</script></body></html>"""


class _Handler(BaseHTTPRequestHandler):
    def do_GET(self) -> None:  # noqa: N802 - http.server API
        if self.path == "/file":
            body = b"report-body"
            self.send_response(200)
            self.send_header("Content-Type", "text/plain")
            self.send_header(
                "Content-Disposition", "attachment; filename=report.txt"
            )
        elif self.path == "/api/data":
            body = b"real-api"
            self.send_response(200)
            self.send_header("Content-Type", "text/plain")
        else:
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

    extracted = session.extract(
        [
            {"name": "title", "css": "h1", "required": True},
            {
                "name": "links",
                "type": "list",
                "css": "a[href]",
                "fields": [
                    {"name": "label", "required": True},
                    {"name": "url", "type": "url"},
                ],
            },
            {"name": "missing", "css": ".nope", "required": True},
        ]
    )
    assert extracted["data"]["title"] == "SDK E2E"
    assert any(
        link["label"] == "More" and "/more" in link["url"]
        for link in extracted["data"]["links"]
    )
    assert [(e["path"], e["code"]) for e in extracted["errors"]] == [
        ("missing", "missing_required")
    ]

    schema = session.form_schema()
    field_names = {f["name"] for f in schema["fields"]}
    assert {"your_name", "sdk_plan"} <= field_names, schema
    dry = session.fill_form({"Your name": "Grace"}, dry_run=True)
    assert dry["ok"] and dry["filled"] == [], dry
    bad_fill = session.fill_form({"your_name": "Grace", "sdk_plan": "nope"})
    assert not bad_fill["ok"], bad_fill
    assert bad_fill["errors"][0]["code"] == "invalid_option", bad_fill
    filled = session.fill_form({"Your name": "Grace", "sdk_plan": "Pro"})
    assert filled["ok"] and len(filled["filled"]) == 2, filled

    logs = session.network_logs()
    assert any(e["event"] == "request" and "127.0.0.1" in e["url"] for e in logs)

    audit = session.a11y_audit()
    checks = {f["check"] for f in audit["findings"]}
    assert "form_control_missing_label" in checks, audit
    assert "html_missing_lang" in checks, audit
    assert "not a WCAG" in audit["note"]

    console = session.console_logs(level="log")
    assert any("sdk-console-hello" in e["text"] for e in console["logs"]), console
    assert all(e["level"] == "log" for e in console["logs"])

    # Clipboard write is INTERACT; read is ADMIN, so this NETWORK
    # session can write but not read back.
    assert session.clipboard_write("sdk-clip")["written"] is True
    with pytest.raises(JXError) as exc:
        session.clipboard_read()
    assert exc.value.kind == "permission_denied"
    admin = browser.new_session(permission="ADMIN")
    admin.goto(page_url)
    admin.clipboard_write("sdk-clip-admin")
    assert admin.clipboard_read()["text"] == "sdk-clip-admin"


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


def test_actions_waits_dialogs_downloads_emulation_cookies_routes_errors(
    browser: JXBrowser, page_url: str, tmp_path: object
) -> None:
    # Emulation at launch: viewport + locale + user agent on first load.
    session = browser.new_session(
        permission="ADMIN",
        emulation={
            "viewport": {
                "width": 800,
                "height": 600,
                "device_scale_factor": 2,
                "mobile": True,
                "touch": True,
            },
            "locale": "de-DE",
            "user_agent": "SdkTestAgent/1.0",
        },
    )
    session.goto(page_url)
    session.wait_for_load_state("load")
    text = session.text("#env")
    assert "env:800:de-DE:" in text
    assert "SdkTestAgent/1.0" in text

    # Waits: delayed element, text, url, detached, timeout kind.
    waited = session.wait_for_selector("#late", timeout_ms=5000)
    assert waited["matched"] is True
    assert waited["tag"] == "button"
    session.wait_for_text("ready now", timeout_ms=5000)
    session.wait_for_url("/done", timeout_ms=5000)
    session.wait_for_selector("#gone", state="detached", timeout_ms=5000)
    with pytest.raises(JXError) as exc:
        session.wait_for_selector("#never", timeout_ms=300)
    assert exc.value.kind == "timeout"

    # Actions.
    session.double_click({"css": "#dbl"})
    session.wait_for_text("1", selector="#dblout")
    session.check({"css": "#cb"})
    session.uncheck({"css": "#cb"})
    selected = session.select_option({"css": "#sel"}, "Beta")
    assert selected["element"]["tag"] == "select"
    f1 = tmp_path / "alpha.txt"  # type: ignore[operator]
    f2 = tmp_path / "beta.txt"  # type: ignore[operator]
    f1.write_text("hello")
    f2.write_text("world!")
    up = session.upload_files({"css": "#up"}, [str(f1), str(f2)])
    assert up["files"] == 2
    session.wait_for_text("up:alpha.txt=5,beta.txt=6", selector="#files")
    drag = session.drag_and_drop({"css": "#src"}, {"css": "#dst"})
    assert drag["source"]["selector"] and drag["target"]["selector"]
    session.wait_for_text("dropped", selector="#dropout")

    # Dialogs: default dismiss, then accept with prompt text.
    session.click({"css": "#confirm"})
    session.wait_for_text("confirm:false", selector="#dialogout")
    policy = session.set_dialog_policy("accept", prompt_text="ada")
    assert policy == {"policy": "accept", "prompt_text_set": True}
    session.click({"css": "#prompt"})
    session.wait_for_text("prompt:ada", selector="#dialogout")
    dialogs = session.dialogs()
    assert dialogs["policy"] == "accept"
    assert len(dialogs["dialogs"]) == 2
    assert dialogs["dialogs"][0]["action"] == "dismiss"
    assert dialogs["dialogs"][1]["type"] == "prompt"
    assert "ada" not in json.dumps(dialogs)

    # Download + listing.
    dl = session.download({"css": "#dl"})
    assert dl["bytes"] == len("report-body")
    downloads = session.downloads()
    assert any(
        d["filename"] == "report.txt" and d["state"] == "completed"
        for d in downloads["downloads"]
    )

    # Emulation update merges and applies after reload; clear resets.
    state = session.set_emulation({"timezone": "Europe/Berlin"})
    assert state["timezone"] == "Europe/Berlin"
    assert state["locale"] == "de-DE"
    session.goto(page_url)
    assert "Europe/Berlin" in session.text("#env")
    cleared = session.set_emulation({"clear": True})
    assert cleared["timezone"] is None
    assert cleared["viewport"] is None

    # Cookies + storage.
    assert (
        session.set_cookie({"name": "sdk_cookie", "value": "v1", "url": page_url})
        == "sdk_cookie"
    )
    cookies = session.cookies([page_url])
    assert any(
        c["name"] == "sdk_cookie" and c["value"] == "v1" for c in cookies["cookies"]
    )
    assert session.delete_cookies("sdk_cookie", url=page_url) == "sdk_cookie"
    cookies = session.cookies([page_url])
    assert not any(c["name"] == "sdk_cookie" for c in cookies["cookies"])
    session.set_cookie({"name": "sdk_cookie2", "value": "v2", "url": page_url})
    cleared_storage = session.clear_storage()
    assert "127.0.0.1" in cleared_storage["cleared_origin"]
    cookies = session.cookies([page_url])
    assert not any(c["name"] == "sdk_cookie2" for c in cookies["cookies"])

    # Playwright storage state: export shape, launch import.
    origin = page_url.rsplit("/", 1)[0]
    session.set_cookie({"name": "state_cookie", "value": "sv", "url": page_url})
    session.evaluate("localStorage.setItem('state_token', 'tv'); 'ok'")
    storage_state = session.export_storage_state()
    assert sorted(storage_state.keys()) == ["cookies", "origins"]
    assert any(
        c["name"] == "state_cookie" and c["value"] == "sv" and c["expires"] == -1
        for c in storage_state["cookies"]
    )
    assert any(
        o["origin"] == origin
        and {"name": "state_token", "value": "tv"} in o["localStorage"]
        for o in storage_state["origins"]
    )
    restored = browser.new_session(permission="ADMIN", storage_state=storage_state)
    restored.goto(page_url)
    assert (
        restored.evaluate(
            "document.cookie.includes('state_cookie=sv')"
            " && localStorage.getItem('state_token') === 'tv'"
        )
        is True
    )
    assert restored.import_storage_state(storage_state)["origins"] == 1
    restored.close()

    # Route rules: fulfill mocks, abort blocks, clear restores.
    rule = session.add_route_rule(
        {
            "pattern": "*/api/data",
            "action": "fulfill",
            "status": 201,
            "content_type": "text/plain",
            "body": "mocked-api",
        }
    )
    assert rule["action"] == "fulfill"
    assert rule["body_bytes"] == len("mocked-api")
    session.click({"css": "#fetch"})
    session.wait_for_text("fetch:201:mocked-api", selector="#fetchout")
    assert len(session.list_route_rules()) == 1
    assert session.clear_route_rules(rule["id"])["removed"] is True
    session.add_route_rule(
        {"pattern": "*/api/data", "action": "abort", "error_reason": "BlockedByClient"}
    )
    session.click({"css": "#fetch"})
    session.wait_for_text("fetch-error", selector="#fetchout")
    assert session.clear_route_rules()["removed"] == 1
    session.click({"css": "#fetch"})
    session.wait_for_text("fetch:200:real-api", selector="#fetchout")

    # HAR import mocks the exact recorded URL; secrets and bodies
    # never appear in the rule list.
    har_report = session.import_har(
        {
            "log": {
                "version": "1.2",
                "entries": [
                    {
                        "request": {
                            "method": "GET",
                            "url": f"{origin}/api/data",
                            "headers": [],
                        },
                        "response": {
                            "status": 200,
                            "headers": [
                                {"name": "Content-Type", "value": "text/plain"},
                                {
                                    "name": "Authorization",
                                    "value": "Bearer har-secret",
                                },
                            ],
                            "content": {
                                "size": 10,
                                "mimeType": "text/plain",
                                "text": "har-mocked",
                            },
                        },
                    }
                ],
            }
        }
    )
    assert har_report["imported"] == 1
    assert har_report["headers_dropped"] == 1
    har_rules = json.dumps(session.list_route_rules())
    assert "har-secret" not in har_rules and "har-mocked" not in har_rules
    session.click({"css": "#fetch"})
    session.wait_for_text("fetch:200:har-mocked", selector="#fetchout")
    session.clear_route_rules()

    # ARIA snapshot + strict semantic locators.
    aria = session.aria_snapshot()
    assert '- button "Boom"' in aria["snapshot"], aria["snapshot"]
    assert aria["nodes"] > 0
    boom = session.click({"role": "button", "accessible_name": "Boom", "exact": True})
    assert boom["strategy"] == "role+name"

    # Page errors.
    session.click({"css": "#boom"})
    errors = session.page_errors()
    for _ in range(50):
        if any("sdk e2e boom" in e["message"] for e in errors["errors"]):
            break
        time.sleep(0.1)
        session.text()  # any call pumps CDP events into the ring
        errors = session.page_errors()
    assert any("sdk e2e boom" in e["message"] for e in errors["errors"])
    assert len(session.page_errors(clear=True)["errors"]) >= 1
    assert session.page_errors()["errors"] == []

    # Output: PDF, element/clip screenshot, evaluate, get_emulation.
    pdf = session.pdf(landscape=True, print_background=True)
    assert pdf.mime_type == "application/pdf"
    assert pdf.data.startswith(b"%PDF-")
    shot = session.element_screenshot({"css": "#fetch"})
    assert shot.data.startswith(b"\x89PNG")
    clip = session.screenshot(clip={"x": 0, "y": 0, "width": 60, "height": 45})
    assert int.from_bytes(clip.data[16:20], "big") == 60
    assert int.from_bytes(clip.data[20:24], "big") == 45
    assert session.evaluate("1 + 2") == 3
    assert session.evaluate("document.title") != ""
    state = session.set_emulation({"locale": "fr-FR"})
    assert session.get_emulation()["locale"] == "fr-FR" == state["locale"]
    # Frames: list, wait, fill + click + text inside the iframe.
    assert session.wait_for_frame(url_pattern="srcdoc")["matched"] is True
    frames = session.list_frames()
    kid = next(f for f in frames["frames"] if f["name"] == "kid")
    assert kid["main"] is False
    session.fill({"css": "#kn"}, "sdk", frame_id=kid["id"])
    session.click({"css": "#kb"}, frame_id=kid["id"])
    assert session.text("#ko", frame_id=kid["id"]) == "kid:sdk"
    kid_compact = session.compact_page(frame_id=kid["id"])
    assert any("Kid Go" in e["label"] for e in kid_compact["elements"])
    # Opt-in response-body capture.
    capture = session.set_body_capture(True, 1024)
    assert capture["enabled"] is True
    assert capture["max_body_bytes"] == 1024
    session.click({"css": "#fetch"})
    session.wait_for_text("fetch:200:real-api", selector="#fetchout")
    logs = session.network_logs()
    for _ in range(50):
        if any(e.get("body") == "real-api" for e in logs):
            break
        time.sleep(0.1)
        logs = session.network_logs()
    assert any(
        e.get("body") == "real-api" and e.get("body_encoding") == "utf-8" for e in logs
    ), logs
    assert session.set_body_capture(False)["enabled"] is False

    # Recording export (placeholders, never values), replay, frames.
    session.reload()
    recording = session.export_recording()
    assert len(recording["steps"]) > 5
    assert len(recording["placeholders"]) > 0
    assert "alpha.txt" not in json.dumps(recording), "upload paths must not leak"
    assert "process.env." in recording["typescript"]
    assert "os.environ.get" in recording["python"]
    assert "@playwright/test" in recording["playwright_typescript"]
    assert "sync_playwright" in recording["playwright_python"]
    assert "def test_recorded_flow(page" in recording["pytest"]
    replay = session.replay(
        [
            {"action": "goto", "url": page_url},
            {"action": "check", "locator": {"css": "#cb"}},
            {"action": "wait_for_selector", "selector": "#cb", "state": "visible"},
        ],
        step_timeout_ms=10000,
    )
    assert replay["failed_at"] is None, replay
    assert replay["steps_run"] == 3
    try:
        session.replay([{"action": "evaluate", "expression": "1"}])
        raise AssertionError("evaluate step must be rejected")
    except Exception:
        pass
    bundle = session.capture_frames(duration_ms=600, max_frames=5)
    assert bundle["format"] == "jpeg-frame-bundle"
    assert 1 <= bundle["frame_count"] <= 5
    assert len(bundle["frames"][0]["data"]) > 100
    # Popups: captured with opener, adopted, focusable; tab events.
    opener = session.list_tabs()[0]["id"]
    session.click({"css": "#popup"})
    popup = session.wait_for_popup(url_pattern="/more", timeout_ms=10000)
    assert popup["state"] == "adopted", popup
    assert popup["opener_tab_id"] == opener
    session.focus_tab(popup["tab_id"])
    session.wait_for_text("SDK E2E", timeout_ms=10000)
    session.focus_tab(opener)
    assert session.list_popups()["popups"][-1]["state"] == "adopted"
    kinds = [e["type"] for e in session.tab_events()["events"]]
    assert "popup_opened" in kinds and "tab_opened" in kinds, kinds
    # Auto-close policy.
    session.set_popup_policy("auto_close")
    session.click({"css": "#popup"})
    popup = session.wait_for_popup(since_seq=popup["seq"], timeout_ms=10000)
    assert popup["state"] == "auto_closed", popup
    session.set_popup_policy("allow")

    # Checkpoints: capture, list, restore into a new session, delete.
    meta = session.checkpoint(name="sdk-resume", ttl_seconds=3600)
    assert meta["checkpoint_id"].startswith("chk_"), meta
    assert meta["owner"] == "pytest", meta
    assert len(meta["tabs"]) >= 1, meta
    listed = browser.list_checkpoints()
    assert any(c["checkpoint_id"] == meta["checkpoint_id"] for c in listed["checkpoints"])
    assert browser.list_checkpoints("someone-else")["checkpoints"] == []
    restored, report = browser.restore_checkpoint(
        meta["checkpoint_id"], permission="ADMIN"
    )
    assert report["checkpoint_id"] == meta["checkpoint_id"], report
    assert report["tabs_restored"] >= 1, report
    assert len(restored.list_tabs()) >= 1
    restored.close()
    browser.delete_checkpoint(meta["checkpoint_id"])
    assert not any(
        c["checkpoint_id"] == meta["checkpoint_id"]
        for c in browser.list_checkpoints()["checkpoints"]
    )

    # Visual baselines: capture, identical diff, change, mask, delete.
    baseline = session.capture_baseline("sdk-home")
    assert baseline["name"] == "sdk-home", baseline
    assert baseline["width"] > 0 and baseline["png_bytes"] > 0, baseline
    same_diff = session.visual_diff("sdk-home", max_diff_ratio=0.01)
    assert same_diff["passed"] is True, same_diff
    session.evaluate("document.querySelector('h1').style.background = '#cc2222'; 'ok'")
    changed_diff = session.visual_diff("sdk-home", include_diff_image=True)
    assert changed_diff["changed_pixels"] > 0, changed_diff
    assert len(changed_diff["regions"]) >= 1, changed_diff
    assert len(changed_diff.get("diff_image_base64", "")) > 100, changed_diff
    masked_diff = session.visual_diff("sdk-home", mask_selectors=["h1"])
    assert masked_diff["masked_pixels"] > 0, masked_diff
    assert masked_diff["changed_pixels"] < changed_diff["changed_pixels"], masked_diff
    assert any(b["name"] == "sdk-home" for b in browser.list_baselines()["baselines"])
    assert browser.list_baselines("someone-else")["baselines"] == []
    browser.delete_baseline("sdk-home")
    assert not any(
        b["name"] == "sdk-home" for b in browser.list_baselines()["baselines"]
    )

    # Browser permissions (ADMIN session): grant/deny/list/reset.
    session.set_permission("geolocation", "granted")
    assert session.evaluate(
        "navigator.permissions.query({name:'geolocation'}).then(p => p.state)"
    ) == "granted"
    assert any(
        p["permission"] == "geolocation"
        for p in session.list_permissions()["permissions"]
    )
    session.reset_permissions()
    assert session.list_permissions()["permissions"] == []

    # Usage accounting: counters moved through the whole flow.
    usage = session.usage()
    assert usage["actions_total"] > 20, usage
    assert usage["actions_by_type"]["navigate"] >= 1, usage
    assert usage["compact_bytes"] > 0, usage
    assert usage["screenshot_bytes"] > 0, usage
    assert usage["pdf_bytes"] > 0, usage
    assert usage["network_requests"] > 0, usage
    assert usage["network_bytes_in"] > 0, usage
    assert usage["tabs_peak"] >= 2, usage
    assert session.status()["usage"]["actions_total"] == usage["actions_total"]
    # Human takeover (agent side): request, bounded wait, timeout.
    req = session.request_human("captcha", message="solve", timeout_ms=400)
    assert req["takeover"]["status"] == "awaiting_human", req
    assert session.takeover_state()["takeover"]["reason"] == "captcha"
    assert session.wait_for_human(50)["takeover"]["status"] == "awaiting_human"
    assert session.wait_for_human()["takeover"]["status"] == "timeout"
    assert len(session.takeover_state()["audit"]) == 1
    # Page-change watch: baseline, mutation event, list, stop.
    watch = session.start_watch(
        {"kind": "locator", "selector": "#dblout", "interval_ms": 250}
    )["watch"]
    assert watch["state"] == "active", watch
    session.double_click({"css": "#dbl"})
    changed = session.wait_for_change(watch["watch_id"], timeout_ms=10000)
    assert changed["timed_out"] is False, changed
    assert changed["events"][0]["type"] == "page.changed", changed
    assert changed["events"][0]["previous_hash"] != changed["events"][0]["hash"]
    assert "text" not in changed["events"][0], changed
    listed = session.list_watches()
    assert any(w["watch_id"] == watch["watch_id"] for w in listed["watches"]), listed
    assert session.stop_watch(watch["watch_id"])["watch"]["state"] == "stopped"
    # Audit log + live config reload (operator surface).
    audit = browser.audit_log(1000)
    assert any(
        e["action"] == "browser_navigate" and e["surface"] == "mcp"
        for e in audit["entries"]
    ), audit
    assert all(e["principal"] == "operator" for e in audit["entries"])
    reload = browser.reload_config()
    assert "api_tokens" in reload["applied"], reload
    assert reload["revoked"] == [], reload
