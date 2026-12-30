# jx-browser (Python SDK)

Python SDK for [JX Browser](https://github.com/jacxishipping/jx-browser),
the agent-native Chromium runtime. The SDK spawns `jx-browser mcp start`
and speaks MCP over stdio, or connects to a running server's remote
MCP endpoint (`JXBrowser.connect("http://127.0.0.1:8080/mcp", token=...)`,
Streamable HTTP, REST bearer auth); all browser logic runs in the
Rust engine.

```python
from jx_browser import JXBrowser

with JXBrowser.launch(owner="my-agent", permission="NETWORK") as browser:
    session = browser.new_session()
    session.goto("https://example.com")
    print(session.text())
```

Requires Python 3.10+ and, for `launch`, the `jx-browser` binary on
PATH, plus a Chromium-compatible browser for the engine to drive
(`jx-browser doctor` checks). `connect` needs only a running
server. Apache-2.0.

## Session methods

Navigation/tabs: `goto`, `back`, `forward`, `new_page`, `close_page`,
`list_tabs`, `focus_tab`, `list_popups`, `wait_for_popup`, `set_popup_policy`, `tab_events`, `set_permission` (ADMIN), `list_permissions`, `reset_permissions` (ADMIN), `start_watch`/`list_watches`/`wait_for_change`/`stop_watch` (page-change watching), `request_human`/`wait_for_human`/`takeover_state` (human takeover; launch with `viewer_addr` so the operator can drive the page in the viewer). Actions: `click`, `double_click`, `fill`, `type`, `hover`,
`press`, `scroll`, `select_option`, `check`, `uncheck`, `drag_and_drop`,
`upload_files`. Waits/dialogs/downloads: `wait_for_selector`,
`wait_for_text`, `wait_for_url`, `wait_for_load_state`, `list_frames`, `wait_for_frame`,
`set_dialog_policy`, `dialogs`, `download`, `downloads`.
Emulation/cookies: `set_emulation` (also a launch option), `get_emulation`, `cookies`,
`set_cookie`, `delete_cookies`, `clear_storage`, `export_storage_state` (ADMIN), `import_storage_state` (launch option `storage_state`, mutually exclusive with `profile`). Inspection: `content`,
`text`, `accessibility_tree`, `aria_snapshot`, `interactive_elements`, `links`, `tables`,
`compact_page`, `screenshot`, `element_screenshot`, `pdf`, `evaluate` (ADMIN). Network: `network_logs`, `console_logs`, `a11y_audit`, `clipboard_read` (ADMIN), `clipboard_write`,
`add_route_rule`, `import_har`, `list_route_rules`, `clear_route_rules`,
`set_body_capture`, `page_errors`, `export_recording`, `replay`, `capture_frames`, `reload`, `har`, `trace`. Plus `capture_baseline`, `visual_diff`, `save_profile`, `checkpoint` (ADMIN), `status`, `close`; browser-level `list_checkpoints` / `restore_checkpoint` / `delete_checkpoint` resume sessions after a server restart; `list_baselines` / `delete_baseline` manage visual baselines.
