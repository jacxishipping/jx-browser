# Python SDK (`jx-browser`)

```bash
cd packages/python-sdk
uv venv .venv && . .venv/bin/activate
uv pip install -e . pytest
```

## Usage

```python
from jx_browser import JXBrowser

browser = JXBrowser.launch(owner="my-agent", permission="NETWORK")
try:
    session = browser.new_session()
    session.goto("https://example.com")
    print(session.text())

    for el in session.interactive_elements(element_type="link"):
        print(el["text"], el["selector"])

    shot = session.screenshot(full_page=True)
    shot.save("page.png")
finally:
    browser.close()
```

Remote (server already running via `jx-browser serve`; the bearer
credential is the REST one — a scoped credential is confined
exactly as over REST):

```python
browser = JXBrowser.connect(
    "http://127.0.0.1:8080/mcp", token="...", permission="NETWORK"
)
```

## API

- `JXBrowser.launch(...)`, `JXBrowser.connect(url, token=...)` (remote MCP), `new_session(...)`, `list_sessions()`, `attach(id)`, `list_checkpoints()` / `restore_checkpoint(id)` / `delete_checkpoint(id)`, `list_baselines()` / `delete_baseline(name)`, `close()`
- `Session`: `goto`/`navigate`, `back`, `forward`, `new_page`, `close_page`,
  `list_tabs`, `focus_tab`, `list_popups`, `wait_for_popup`, `set_popup_policy`, `tab_events`, `start_watch`/`list_watches`/`wait_for_change`/`stop_watch` (page-change watching; start/stop NETWORK, webhook hosts operator-allowlisted), `set_permission` (ADMIN), `list_permissions`, `reset_permissions` (ADMIN), `click`, `double_click`, `fill`, `type`, `hover`, `press`,
  `scroll`, `select_option`, `check`, `uncheck`, `drag_and_drop`,
  `upload_files`, `wait_for_selector`, `wait_for_text`, `wait_for_url`,
  `wait_for_load_state`, `list_frames`, `wait_for_frame` (plus `frame_id=` on `click`/`fill`/`text`/`compact_page`), `set_dialog_policy`, `dialogs`, `download`,
  `downloads`, `set_emulation`, `get_emulation`, `cookies`, `set_cookie`, `delete_cookies`,
  `clear_storage`, `export_storage_state` (ADMIN), `import_storage_state`, `content`, `text`, `accessibility_tree`, `aria_snapshot`,
  `interactive_elements`, `links`, `tables`, `extract` (declarative structured extraction, `{data, errors}`), `form_schema`/`fill_form` (form discovery + prevalidated multi-field fill; file fields DOWNLOAD),
  `screenshot`/`element_screenshot`, `pdf` (returns `Pdf(data, mime_type)`), `evaluate` (ADMIN), `network_logs`,
  `console_logs`, `a11y_audit`, `clipboard_read` (ADMIN), `clipboard_write`, `add_route_rule`, `import_har`, `list_route_rules`, `clear_route_rules`,
  `set_body_capture`, `page_errors`, `export_recording`, `replay`, `capture_frames`, `reload`, `compact_page`, `capture_baseline`, `visual_diff`, `save_profile`, `checkpoint` (ADMIN), `har`, `trace`, `status`,
  `close`
- Launch options include `profile`, `storage_state` (Playwright storage state, mutually exclusive with `profile`), `isolation` and `emulation`
  (viewport/locale/timezone/geolocation/user_agent, also settable live
  via `set_emulation`).
- `McpClient` for raw MCP access; `JXError` with optional `.kind`.

## Tests

```bash
PATH=../../target/debug:$PATH JX_BROWSER_EXECUTABLE=/path/to/chrome pytest -q
```

Browser tests skip with a message when `JX_BROWSER_EXECUTABLE` is not set.
