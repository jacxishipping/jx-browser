"""jx-browser: Python SDK for the JX Browser MCP server.

The SDK spawns ``jx-browser mcp start`` (or a command you provide), speaks
MCP over stdio, and exposes the browser operations as typed Python methods.
All browser behavior is implemented by the Rust engine; this package only
speaks the protocol.

Usage::

    from jx_browser import JXBrowser

    browser = JXBrowser.launch(owner="my-agent")
    session = browser.new_session()
    session.goto("https://example.com")
    print(session.text())
    browser.close()
"""

from __future__ import annotations

import base64
import json
import os
import shutil
import subprocess
import threading
from dataclasses import dataclass
from typing import Any, Optional

PROTOCOL_VERSION = "2025-06-18"


class JXError(Exception):
    """Error returned by the engine or the protocol layer."""

    def __init__(self, message: str, kind: Optional[str] = None) -> None:
        super().__init__(message)
        self.kind = kind


class McpClient:
    """Low-level MCP stdio client: newline-delimited JSON-RPC 2.0."""

    def __init__(
        self,
        command: str = "jx-browser",
        args: Optional[list[str]] = None,
        env: Optional[dict[str, str]] = None,
    ) -> None:
        exe = shutil.which(command)
        if exe is None:
            raise JXError(f"executable not found: {command}. Install jx-browser or pass command=")
        full_env = {**os.environ, **(env or {})}
        self._proc = subprocess.Popen(
            [exe, *(args or ["mcp", "start"])],
            stdin=subprocess.PIPE,
            stdout=subprocess.PIPE,
            stderr=subprocess.DEVNULL,
            env=full_env,
            text=True,
            bufsize=1,
        )
        self._next_id = 1
        self._lock = threading.Lock()
        self._closed = False

    def _write(self, payload: dict[str, Any]) -> None:
        assert self._proc.stdin is not None
        with self._lock:
            self._proc.stdin.write(json.dumps(payload) + "\n")
            self._proc.stdin.flush()

    def request(self, method: str, params: Any = None) -> Any:
        """Send a request and block until its response arrives."""
        if self._closed:
            raise JXError("MCP server is closed")
        req_id = self._next_id
        self._next_id += 1
        msg: dict[str, Any] = {"jsonrpc": "2.0", "id": req_id, "method": method}
        if params is not None:
            msg["params"] = params
        self._write(msg)
        assert self._proc.stdout is not None
        while True:
            line = self._proc.stdout.readline()
            if not line:
                self._closed = True
                raise JXError("MCP server closed the connection")
            line = line.strip()
            if not line:
                continue
            try:
                resp = json.loads(line)
            except json.JSONDecodeError:
                continue
            if resp.get("id") == req_id:
                if "error" in resp:
                    raise JXError(resp["error"].get("message", "unknown error"))
                return resp.get("result")

    def notify(self, method: str, params: Any = None) -> None:
        msg: dict[str, Any] = {"jsonrpc": "2.0", "method": method}
        if params is not None:
            msg["params"] = params
        self._write(msg)

    def initialize(self) -> None:
        self.request(
            "initialize",
            {
                "protocolVersion": PROTOCOL_VERSION,
                "capabilities": {},
                "clientInfo": {"name": "jx-browser-python", "version": "0.3.0"},
            },
        )
        self.notify("notifications/initialized")

    def list_tools(self) -> list[dict[str, Any]]:
        result = self.request("tools/list")
        return list(result.get("tools", []))

    def call_tool(self, name: str, arguments: Optional[dict[str, Any]] = None) -> list[dict[str, Any]]:
        result = self.request("tools/call", {"name": name, "arguments": arguments or {}})
        content = list(result.get("content", []))
        if result.get("isError"):
            message = "\n".join(c.get("text", "") for c in content if c.get("type") == "text")
            kind = None
            if message.startswith("[") and "]" in message:
                kind = message[1 : message.index("]")]
            raise JXError(message, kind)
        return content

    def close(self) -> None:
        if self._closed:
            return
        self._closed = True
        try:
            if self._proc.stdin:
                self._proc.stdin.close()
            self._proc.wait(timeout=5)
        except Exception:
            self._proc.kill()


def _json_of(content: list[dict[str, Any]]) -> Any:
    for block in content:
        if block.get("type") == "text":
            try:
                return json.loads(block["text"])
            except json.JSONDecodeError as exc:
                raise JXError(f"expected JSON, got: {block['text'][:200]}") from exc
    raise JXError("expected a text content block")


def _text_of(content: list[dict[str, Any]]) -> str:
    for block in content:
        if block.get("type") == "text":
            return block["text"]
    return ""


@dataclass
class Screenshot:
    """Raw screenshot bytes and their mime type."""

    data: bytes
    mime_type: str

    def save(self, path: str) -> str:
        with open(path, "wb") as fh:
            fh.write(self.data)
        return path


class JXBrowser:
    """Browser manager: owns the MCP connection and created sessions."""

    def __init__(self, client: McpClient, launch_args: dict[str, Any]) -> None:
        self._client = client
        self._launch_args = launch_args
        self._sessions: list[Session] = []
        self._closed = False

    @classmethod
    def launch(
        cls,
        owner: Optional[str] = None,
        permission: Optional[str] = None,
        mode: Optional[str] = None,
        profile: Optional[str] = None,
        isolation: Optional[str] = None,
        command: str = "jx-browser",
        args: Optional[list[str]] = None,
        env: Optional[dict[str, str]] = None,
    ) -> "JXBrowser":
        """Start the MCP server and open a first session."""
        client = McpClient(command, args, env)
        client.initialize()
        browser = cls(
            client,
            {
                k: v
                for k, v in {
                    "owner": owner,
                    "permission": permission,
                    "mode": mode,
                    "profile": profile,
                    "isolation": isolation,
                }.items()
                if v
            },
        )
        browser.new_session()
        return browser

    def new_session(self, **overrides: Any) -> "Session":
        """Open a new isolated session."""
        if self._closed:
            raise JXError("browser is closed")
        args = {**self._launch_args, **{k: v for k, v in overrides.items() if v}}
        result = _json_of(self._client.call_tool("browser_launch", args))
        session = Session(self._client, result["session_id"])
        self._sessions.append(session)
        return session

    def list_sessions(self) -> list[dict[str, Any]]:
        return _json_of(self._client.call_tool("browser_get_status"))

    def attach(self, session_id: str) -> "Session":
        if not any(s["id"] == session_id for s in self.list_sessions()):
            raise JXError(f"no session {session_id}")
        session = Session(self._client, session_id)
        self._sessions.append(session)
        return session

    def close(self) -> None:
        if self._closed:
            return
        for session in list(self._sessions):
            try:
                session.close()
            except Exception:
                pass
        self._closed = True
        self._client.close()


class Session:
    """One isolated browser session."""

    def __init__(self, client: McpClient, session_id: str) -> None:
        self.id = session_id
        self._client = client
        self._closed = False

    def _call(self, name: str, args: Optional[dict[str, Any]] = None) -> list[dict[str, Any]]:
        if self._closed:
            raise JXError(f"session {self.id} is closed")
        return self._client.call_tool(name, {"session_id": self.id, **(args or {})})

    # ----- Navigation -----

    def goto(self, url: str) -> dict[str, Any]:
        """Navigate the active tab and wait for load."""
        return _json_of(self._call("browser_navigate", {"url": url}))

    navigate = goto

    def back(self) -> dict[str, Any]:
        return _json_of(self._call("browser_back"))

    def forward(self) -> dict[str, Any]:
        return _json_of(self._call("browser_forward"))

    # ----- Tabs -----

    def new_page(self) -> str:
        return _json_of(self._call("browser_new_tab"))["tab_id"]

    def close_page(self, tab_id: str) -> None:
        self._call("browser_close_tab", {"tab_id": tab_id})

    def list_tabs(self) -> list[dict[str, Any]]:
        return _json_of(self._call("browser_list_tabs"))

    # ----- Interaction -----

    def click(self, locator: dict[str, Any]) -> dict[str, Any]:
        r = _json_of(self._call("browser_click", {"locator": locator}))
        return {"element": r["clicked"], "strategy": r["strategy"]}

    def fill(self, locator: dict[str, Any], text: str) -> dict[str, Any]:
        return _json_of(self._call("browser_fill", {"locator": locator, "text": text}))

    def type(self, locator: dict[str, Any], text: str) -> dict[str, Any]:
        return _json_of(self._call("browser_type", {"locator": locator, "text": text}))

    def hover(self, locator: dict[str, Any]) -> dict[str, Any]:
        return _json_of(self._call("browser_hover", {"locator": locator}))

    def press(self, key: str) -> None:
        self._call("browser_press_key", {"key": key})

    def scroll(
        self, selector: Optional[str] = None, dx: float = 0, dy: float = 0
    ) -> None:
        args: dict[str, Any] = {"dx": dx, "dy": dy}
        if selector:
            args["selector"] = selector
        self._call("browser_scroll", args)

    # ----- Inspection -----

    def content(self, selector: Optional[str] = None) -> str:
        return _text_of(self._call("browser_get_dom", {"selector": selector} if selector else {}))

    def text(self, selector: Optional[str] = None) -> str:
        return _text_of(self._call("browser_extract_text", {"selector": selector} if selector else {}))

    def accessibility_tree(self) -> Any:
        return _json_of(self._call("browser_get_accessibility_tree"))

    def interactive_elements(self, **query: Any) -> list[dict[str, Any]]:
        return _json_of(self._call("browser_get_interactive_elements", query))

    def links(self) -> list[dict[str, Any]]:
        return _json_of(self._call("browser_extract_links"))

    def tables(self) -> list[Any]:
        return _json_of(self._call("browser_extract_tables"))

    # ----- Visual -----

    def screenshot(
        self,
        format: str = "png",
        quality: int = 80,
        full_page: bool = False,
        element: Optional[str] = None,
    ) -> Screenshot:
        args: dict[str, Any] = {"format": format, "quality": quality, "full_page": full_page}
        if element:
            args["element"] = element
        for block in self._call("browser_screenshot", args):
            if block.get("type") == "image":
                return Screenshot(base64.b64decode(block["data"]), block["mimeType"])
        raise JXError("expected an image content block")

    # ----- Network -----

    def network_logs(self, clear: bool = False) -> list[dict[str, Any]]:
        return _json_of(self._call("browser_get_network_logs", {"clear": clear}))

    def console_logs(self) -> list[Any]:
        return _json_of(self._call("browser_get_console_logs"))

    def compact_page(self, **options: Any) -> Any:
        """Compact page; pass since=<snapshot_id> for a diff."""
        blocks = self._call("browser_get_compact_page", options)
        if options.get("format") == "markdown":
            return _text_of(blocks)
        return _json_of(blocks)

    def save_profile(self, name: str) -> str:
        """Save auth state under a named profile for the owner."""
        return _text_of(self._call("browser_save_profile", {"name": name}))

    def har(self) -> Any:
        """Network activity as HAR 1.2 JSON (redacted)."""
        return _json_of(self._call("browser_get_har"))

    def trace(self) -> Any:
        """Debugging bundle: trace, compact page, HAR, console, screenshot."""
        return _json_of(self._call("browser_get_trace"))

    # ----- Status -----

    def status(self) -> dict[str, Any]:
        return _json_of(self._call("browser_get_status"))

    def close(self) -> None:
        if self._closed:
            return
        self._call("browser_close")
        self._closed = True
