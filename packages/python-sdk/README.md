# jx-browser (Python SDK)

Python SDK for [JX Browser](https://github.com/jacxishipping/jx-browser),
the agent-native Chromium runtime. The SDK spawns `jx-browser mcp start`
(or a command you provide) and speaks MCP over stdio; all browser logic
runs in the Rust engine.

```python
from jx_browser import JXBrowser

with JXBrowser.launch(owner="my-agent", permission="NETWORK") as browser:
    session = browser.new_session()
    session.goto("https://example.com")
    print(session.text())
```

Requires Python 3.10+ and the `jx-browser` binary on PATH, plus a
Chromium-compatible browser for the engine to drive
(`jx-browser doctor` checks). Apache-2.0.
