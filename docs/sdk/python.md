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

## API

- `JXBrowser.launch(...)`, `new_session(...)`, `list_sessions()`, `attach(id)`, `close()`
- `Session`: `goto`/`navigate`, `back`, `forward`, `new_page`, `close_page`,
  `list_tabs`, `click`, `fill`, `type`, `hover`, `press`, `scroll`, `content`,
  `text`, `accessibility_tree`, `interactive_elements`, `links`, `tables`,
  `screenshot` (returns `Screenshot(data, mime_type)`), `network_logs`,
  `console_logs`, `status`, `close`
- `McpClient` for raw MCP access; `JXError` with optional `.kind`.

## Tests

```bash
PATH=../../target/debug:$PATH JX_BROWSER_EXECUTABLE=/path/to/chrome pytest -q
```

Browser tests skip with a message when `JX_BROWSER_EXECUTABLE` is not set.
