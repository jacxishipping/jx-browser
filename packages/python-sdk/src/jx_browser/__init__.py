"""jx-browser: Python SDK for the JX Browser MCP server.

The SDK spawns ``jx-browser mcp start`` and speaks MCP over stdio, or
connects to a running server's remote MCP endpoint (Streamable HTTP,
``JXBrowser.connect``), and exposes the browser operations as typed
Python methods. All browser behavior is implemented by the Rust
engine; this package only speaks the protocol.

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
import urllib.error
import urllib.request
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
                "clientInfo": {"name": "jx-browser-python", "version": "0.6.0"},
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


class HttpMcpClient:
    """Low-level remote MCP client: Streamable HTTP (MCP 2025-06-18)
    against a running ``jx-browser serve`` (or the MCP viewer's HTTP
    surface). The URL is the ``/mcp`` endpoint, e.g.
    ``http://127.0.0.1:8080/mcp``. Auth is the REST bearer token:
    operator, or a scoped token confined exactly as over REST.
    Same surface as :class:`McpClient`."""

    def __init__(
        self,
        url: str,
        token: Optional[str] = None,
        headers: Optional[dict[str, str]] = None,
        timeout: float = 120.0,
    ) -> None:
        self._url = url
        self._token = token
        self._headers = headers or {}
        self._timeout = timeout
        self._next_id = 1
        self._session_id: Optional[str] = None
        self._closed = False

    def _post(self, payload: dict[str, Any]) -> Optional[dict[str, Any]]:
        if self._closed:
            raise JXError("MCP client is closed")
        headers = {
            "Content-Type": "application/json",
            "Accept": "application/json, text/event-stream",
            **self._headers,
        }
        if self._token:
            headers["Authorization"] = f"Bearer {self._token}"
        if self._session_id:
            headers["Mcp-Session-Id"] = self._session_id
            headers["MCP-Protocol-Version"] = PROTOCOL_VERSION
        req = urllib.request.Request(
            self._url,
            data=json.dumps(payload).encode(),
            headers=headers,
            method="POST",
        )
        try:
            with urllib.request.urlopen(req, timeout=self._timeout) as resp:
                status = resp.status
                issued = resp.headers.get("Mcp-Session-Id")
                text = resp.read().decode("utf-8", "replace")
        except urllib.error.HTTPError as exc:
            status = exc.code
            issued = exc.headers.get("Mcp-Session-Id") if exc.headers else None
            text = exc.read().decode("utf-8", "replace")
        if issued:
            self._session_id = issued
        if status == 202:
            return None
        # JSON body, or a single SSE event carrying the reply.
        data = "\n".join(
            line[5:].strip() for line in text.splitlines() if line.startswith("data:")
        )
        msg = None
        try:
            msg = json.loads(data or text)
        except json.JSONDecodeError:
            msg = None
        if status >= 400:
            detail = (msg or {}).get("error", {}).get("message") or text[:200]
            raise JXError(f"remote MCP HTTP {status}: {detail}")
        return msg

    def request(self, method: str, params: Any = None) -> Any:
        req_id = self._next_id
        self._next_id += 1
        msg: dict[str, Any] = {"jsonrpc": "2.0", "id": req_id, "method": method}
        if params is not None:
            msg["params"] = params
        resp = self._post(msg)
        if resp is None:
            raise JXError(f"no response to {method}")
        if "error" in resp:
            raise JXError(resp["error"].get("message", "unknown error"))
        return resp.get("result")

    def notify(self, method: str, params: Any = None) -> None:
        msg: dict[str, Any] = {"jsonrpc": "2.0", "method": method}
        if params is not None:
            msg["params"] = params
        self._post(msg)

    def initialize(self) -> None:
        self.request(
            "initialize",
            {
                "protocolVersion": PROTOCOL_VERSION,
                "capabilities": {},
                "clientInfo": {"name": "jx-browser-python", "version": "0.6.0"},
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
        """Terminate the MCP session (DELETE). Browser sessions
        created through it belong to the principal and are closed
        by JXBrowser.close() first."""
        if self._closed:
            return
        self._closed = True
        if not self._session_id:
            return
        headers = {**self._headers, "Mcp-Session-Id": self._session_id}
        if self._token:
            headers["Authorization"] = f"Bearer {self._token}"
        req = urllib.request.Request(self._url, headers=headers, method="DELETE")
        try:
            urllib.request.urlopen(req, timeout=self._timeout).read()
        except Exception:
            pass
        self._session_id = None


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
class Pdf:
    """Raw PDF bytes and their mime type."""

    data: bytes
    mime_type: str

    def save(self, path: str) -> str:
        with open(path, "wb") as fh:
            fh.write(self.data)
        return path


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
        storage_state: Optional[dict[str, Any]] = None,
        isolation: Optional[str] = None,
        emulation: Optional[dict[str, Any]] = None,
        viewer_addr: Optional[str] = None,
        command: str = "jx-browser",
        args: Optional[list[str]] = None,
        env: Optional[dict[str, str]] = None,
    ) -> "JXBrowser":
        """Start the MCP server and open a first session.

        viewer_addr also serves REST/viewer inside the MCP process
        sharing the same sessions, so a human can take over
        (captcha/login/2FA); token via env JX_API_TOKEN."""
        if args is None and viewer_addr:
            args = ["mcp", "start", "--viewer-addr", viewer_addr]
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
                    "storage_state": storage_state,
                    "isolation": isolation,
                    "emulation": emulation,
                }.items()
                if v is not None
            },
        )
        browser.new_session()
        return browser

    @classmethod
    def connect(
        cls,
        url: str,
        token: Optional[str] = None,
        owner: Optional[str] = None,
        permission: Optional[str] = None,
        mode: Optional[str] = None,
        profile: Optional[str] = None,
        storage_state: Optional[dict[str, Any]] = None,
        isolation: Optional[str] = None,
        emulation: Optional[dict[str, Any]] = None,
        headers: Optional[dict[str, str]] = None,
    ) -> "JXBrowser":
        """Connect to a running server's remote MCP endpoint
        (Streamable HTTP) and open a first session. ``url`` is the
        ``/mcp`` endpoint, e.g. ``http://127.0.0.1:8080/mcp``;
        ``token`` is the REST bearer token (operator or scoped — a
        scoped token is confined exactly as over REST, so owner/
        permission beyond its scope fail)."""
        client = HttpMcpClient(url, token=token, headers=headers)
        client.initialize()
        browser = cls(
            client,  # type: ignore[arg-type]
            {
                k: v
                for k, v in {
                    "owner": owner,
                    "permission": permission,
                    "mode": mode,
                    "profile": profile,
                    "storage_state": storage_state,
                    "isolation": isolation,
                    "emulation": emulation,
                }.items()
                if v is not None
            },
        )
        browser.new_session()
        return browser

    def new_session(self, **overrides: Any) -> "Session":
        """Open a new isolated session."""
        if self._closed:
            raise JXError("browser is closed")
        args = {
            **self._launch_args,
            **{k: v for k, v in overrides.items() if v is not None},
        }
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

    def list_checkpoints(self, owner: Optional[str] = None) -> dict[str, Any]:
        """List the owner's session checkpoints (metadata only)."""
        args = {}
        owner = owner or self._launch_args.get("owner")
        if owner:
            args["owner"] = owner
        return _json_of(self._client.call_tool("browser_list_checkpoints", args))

    def restore_checkpoint(
        self, checkpoint_id: str, **overrides: Any
    ) -> tuple["Session", dict[str, Any]]:
        """Restore a checkpoint into a new session (resume after a
        server restart). Returns (session, restore report)."""
        if self._closed:
            raise JXError("browser is closed")
        args: dict[str, Any] = {"checkpoint_id": checkpoint_id}
        owner = overrides.get("owner") or self._launch_args.get("owner")
        if owner:
            args["owner"] = owner
        for key in ("mode", "permission", "isolation"):
            if overrides.get(key):
                args[key] = overrides[key]
        report = _json_of(self._client.call_tool("browser_restore_checkpoint", args))
        session = Session(self._client, report["session_id"])
        self._sessions.append(session)
        return session, report

    def delete_checkpoint(
        self, checkpoint_id: str, owner: Optional[str] = None
    ) -> dict[str, Any]:
        """Delete one of the owner's session checkpoints."""
        args: dict[str, Any] = {"checkpoint_id": checkpoint_id}
        owner = owner or self._launch_args.get("owner")
        if owner:
            args["owner"] = owner
        return _json_of(self._client.call_tool("browser_delete_checkpoint", args))

    def list_baselines(self, owner: Optional[str] = None) -> dict[str, Any]:
        """List the owner's visual baselines (metadata only)."""
        args = {}
        owner = owner or self._launch_args.get("owner")
        if owner:
            args["owner"] = owner
        return _json_of(self._client.call_tool("browser_list_baselines", args))

    def delete_baseline(
        self, name: str, owner: Optional[str] = None
    ) -> dict[str, Any]:
        """Delete one of the owner's visual baselines."""
        args: dict[str, Any] = {"name": name}
        owner = owner or self._launch_args.get("owner")
        if owner:
            args["owner"] = owner
        return _json_of(self._client.call_tool("browser_delete_baseline", args))

    def audit_log(self, limit: int = 100, since_seq: int = 0) -> dict[str, Any]:
        """Content-free audit log (operator surface): who/what/when/
        outcome for REST and MCP calls. ``since_seq`` pages forward."""
        return _json_of(
            self._client.call_tool(
                "browser_get_audit_log", {"limit": limit, "since_seq": since_seq}
            )
        )

    def reload_config(self) -> dict[str, Any]:
        """Live-reload the startup config file without restarting:
        token rotation/revocation (revoked principals' sessions
        close), rate limits, trusted proxies, audit, quotas."""
        return _json_of(self._client.call_tool("browser_reload_config", {}))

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

    def reload(self) -> dict[str, Any]:
        return _json_of(self._call("browser_reload"))

    # ----- Tabs -----

    def new_page(self) -> str:
        return _json_of(self._call("browser_new_tab"))["tab_id"]

    def close_page(self, tab_id: str) -> None:
        self._call("browser_close_tab", {"tab_id": tab_id})

    def list_tabs(self) -> list[dict[str, Any]]:
        return _json_of(self._call("browser_list_tabs"))


    def focus_tab(self, tab_id: str) -> dict[str, Any]:
        """Make a tab the active tab."""
        return _json_of(self._call("browser_focus_tab", {"tab_id": tab_id}))

    def list_popups(self) -> dict[str, Any]:
        """Popup tabs the page opened; pending popups are adopted as
        tabs (not auto-focused). SSRF-intercepted pre-navigation."""
        return _json_of(self._call("browser_list_popups"))

    def wait_for_popup(
        self,
        since_seq: Optional[int] = None,
        url_pattern: Optional[str] = None,
        timeout_ms: Optional[int] = None,
    ) -> dict[str, Any]:
        """Wait for the next popup and adopt it."""
        args: dict[str, Any] = {}
        if since_seq is not None:
            args["since_seq"] = since_seq
        if url_pattern is not None:
            args["url_pattern"] = url_pattern
        if timeout_ms is not None:
            args["timeout_ms"] = timeout_ms
        return _json_of(self._call("browser_wait_for_popup", args))

    def set_popup_policy(self, policy: str) -> dict[str, Any]:
        """Popup policy: "allow" (default) or "auto_close"."""
        return _json_of(self._call("browser_set_popup_policy", {"policy": policy}))

    def tab_events(self) -> dict[str, Any]:
        """Bounded tab lifecycle event log."""
        return _json_of(self._call("browser_tab_events"))

    def request_human(
        self,
        reason: str,
        message: Optional[str] = None,
        timeout_ms: Optional[int] = None,
    ) -> dict[str, Any]:
        """Pause and ask a human to take over (captcha/login/2fa/other).
        The operator drives the page in the authenticated viewer and
        marks done; then wait_for_human(). Requires the viewer:
        launch with viewer_addr, or use the serve process."""
        args: dict[str, Any] = {"reason": reason}
        if message is not None:
            args["message"] = message
        if timeout_ms is not None:
            args["timeout_ms"] = timeout_ms
        return _json_of(self._call("browser_request_human", args))

    def wait_for_human(self, timeout_ms: Optional[int] = None) -> dict[str, Any]:
        """Block until the human completes/cancels or the request
        times out. timeout_ms bounds this wait only."""
        args = {"timeout_ms": timeout_ms} if timeout_ms else {}
        return _json_of(self._call("browser_wait_for_human", args))

    def takeover_state(self) -> dict[str, Any]:
        """Takeover state + audit trail (never input content)."""
        return _json_of(self._call("browser_get_takeover"))


    def start_watch(self, spec: dict[str, Any]) -> dict[str, Any]:
        """Start a page-change watch (kind locator/text/url).

        Changes become hash events; optional webhook_url POSTs them
        HMAC-signed to an operator-allowlisted host. NETWORK."""
        return _json_of(self._call("browser_start_watch", dict(spec)))

    def list_watches(self) -> dict[str, Any]:
        """Watches on this session with retained change events."""
        return _json_of(self._call("browser_list_watches"))

    def wait_for_change(
        self,
        watch_id: str,
        since_seq: Optional[int] = None,
        timeout_ms: Optional[int] = None,
    ) -> dict[str, Any]:
        """Block until a watch records a change, ends, or times out."""
        args: dict[str, Any] = {"watch_id": watch_id}
        if since_seq is not None:
            args["since_seq"] = since_seq
        if timeout_ms is not None:
            args["timeout_ms"] = timeout_ms
        return _json_of(self._call("browser_wait_for_change", args))

    def stop_watch(self, watch_id: str) -> dict[str, Any]:
        """Stop a watch; its events stay readable. NETWORK."""
        return _json_of(self._call("browser_stop_watch", {"watch_id": watch_id}))

    def set_permission(
        self, permission: str, setting: str, origin: Optional[str] = None
    ) -> dict[str, Any]:
        """Grant/deny/prompt a browser permission (geolocation,
        notifications, camera, microphone, clipboard-read/write, or
        a CDP PermissionType name) for an origin (default: active
        page). Requires ADMIN permission."""
        args: dict[str, Any] = {"permission": permission, "setting": setting}
        if origin is not None:
            args["origin"] = origin
        return _json_of(self._call("browser_set_permission", args))

    def list_permissions(self) -> dict[str, Any]:
        return _json_of(self._call("browser_list_permissions"))

    def reset_permissions(self) -> dict[str, Any]:
        """Reset all DevTools-set permissions (ADMIN). Active
        geolocation emulation re-applies its grant."""
        return _json_of(self._call("browser_reset_permissions"))

    # ----- Interaction -----

    def list_frames(self) -> dict[str, Any]:
        """Frames of the active tab (main + iframes).

        Pass a frame id as frame_id to click/fill/text/compact_page
        to work inside that iframe. Ids change on navigation.
        """
        return _json_of(self._call("browser_list_frames"))

    def wait_for_frame(
        self,
        frame_id: Optional[str] = None,
        url_pattern: Optional[str] = None,
        timeout_ms: Optional[int] = None,
    ) -> dict[str, Any]:
        """Wait for a frame to exist and finish loading."""
        args: dict[str, Any] = {}
        if frame_id is not None:
            args["frame_id"] = frame_id
        if url_pattern is not None:
            args["url_pattern"] = url_pattern
        if timeout_ms is not None:
            args["timeout_ms"] = timeout_ms
        return _json_of(self._call("browser_wait_for_frame", args))

    def click(
        self, locator: dict[str, Any], frame_id: Optional[str] = None
    ) -> dict[str, Any]:
        args: dict[str, Any] = {"locator": locator}
        if frame_id is not None:
            args["frame_id"] = frame_id
        r = _json_of(self._call("browser_click", args))
        return {"element": r["clicked"], "strategy": r["strategy"]}

    def fill(
        self, locator: dict[str, Any], text: str, frame_id: Optional[str] = None
    ) -> dict[str, Any]:
        args: dict[str, Any] = {"locator": locator, "text": text}
        if frame_id is not None:
            args["frame_id"] = frame_id
        return _json_of(self._call("browser_fill", args))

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

    def double_click(self, locator: dict[str, Any]) -> dict[str, Any]:
        return _json_of(self._call("browser_double_click", {"locator": locator}))

    def select_option(self, locator: dict[str, Any], value: str) -> dict[str, Any]:
        """Select a <select> option by value or label."""
        return _json_of(
            self._call("browser_select_option", {"locator": locator, "value": value})
        )

    def check(self, locator: dict[str, Any]) -> dict[str, Any]:
        return _json_of(self._call("browser_check", {"locator": locator}))

    def uncheck(self, locator: dict[str, Any]) -> dict[str, Any]:
        return _json_of(self._call("browser_uncheck", {"locator": locator}))

    def drag_and_drop(
        self, source: dict[str, Any], target: dict[str, Any]
    ) -> dict[str, Any]:
        """Drag source onto target; both must be visible together."""
        return _json_of(
            self._call("browser_drag_and_drop", {"source": source, "target": target})
        )

    def upload_files(
        self, locator: dict[str, Any], files: list[str]
    ) -> dict[str, Any]:
        """Set files on a file input (which may be hidden).

        Local paths, max 32 regular files, 512 MiB each. Requires
        DOWNLOAD permission: uploading exposes local files to the page.
        """
        return _json_of(
            self._call("browser_upload_files", {"locator": locator, "files": files})
        )

    # ----- Waits, dialogs, downloads -----

    def wait_for_selector(
        self,
        selector: str,
        state: Optional[str] = None,
        timeout_ms: Optional[int] = None,
    ) -> dict[str, Any]:
        """Wait for a selector state (visible/hidden/attached/detached).

        Timeouts raise JXError naming what was awaited and the last
        observed state.
        """
        args: dict[str, Any] = {"selector": selector}
        if state is not None:
            args["state"] = state
        if timeout_ms is not None:
            args["timeout_ms"] = timeout_ms
        return _json_of(self._call("browser_wait_for_selector", args))

    def wait_for_text(
        self,
        text: str,
        selector: Optional[str] = None,
        case_sensitive: bool = False,
        timeout_ms: Optional[int] = None,
    ) -> dict[str, Any]:
        """Wait for visible text (case-insensitive unless case_sensitive)."""
        args: dict[str, Any] = {"text": text, "case_sensitive": case_sensitive}
        if selector is not None:
            args["selector"] = selector
        if timeout_ms is not None:
            args["timeout_ms"] = timeout_ms
        return _json_of(self._call("browser_wait_for_text", args))

    def wait_for_url(
        self, pattern: str, timeout_ms: Optional[int] = None
    ) -> dict[str, Any]:
        """Wait for the URL to match a substring, or a *-glob over the whole URL."""
        args: dict[str, Any] = {"pattern": pattern}
        if timeout_ms is not None:
            args["timeout_ms"] = timeout_ms
        return _json_of(self._call("browser_wait_for_url", args))

    def wait_for_load_state(
        self, state: str = "load", timeout_ms: Optional[int] = None
    ) -> dict[str, Any]:
        """Wait for domcontentloaded / load / networkidle."""
        args: dict[str, Any] = {"state": state}
        if timeout_ms is not None:
            args["timeout_ms"] = timeout_ms
        return _json_of(self._call("browser_wait_for_load_state", args))

    def set_dialog_policy(
        self, policy: str, prompt_text: Optional[str] = None
    ) -> dict[str, Any]:
        """How JavaScript dialogs are answered (default "dismiss").

        Dialogs are answered the moment they open, never left to
        freeze the page. prompt_text is used only when accepting a
        prompt and is never echoed back.
        """
        args: dict[str, Any] = {"policy": policy}
        if prompt_text is not None:
            args["prompt_text"] = prompt_text
        return _json_of(self._call("browser_set_dialog_policy", args))

    def dialogs(self) -> dict[str, Any]:
        """Recent dialogs across the session's tabs, with the current policy."""
        return _json_of(self._call("browser_get_dialogs"))

    def download(self, locator: dict[str, Any]) -> dict[str, Any]:
        """Click a locator and wait for the resulting download.

        Downloads are denied by default; enabled for this call only.
        Returns the clicked element, saved file path and byte count.
        """
        return _json_of(self._call("browser_download", {"locator": locator}))

    def downloads(self) -> dict[str, Any]:
        """Downloads in the session directory: filename/bytes/state, no paths."""
        return _json_of(self._call("browser_list_downloads"))

    # ----- Emulation and cookies -----

    def set_emulation(self, emulation: dict[str, Any]) -> dict[str, Any]:
        """Merge test-emulation overrides into the session.

        Viewport/locale/timezone/geolocation/user_agent; new tabs
        inherit them, {"clear": True} resets. Returns the stored
        state. Locale/timezone/user-agent overrides apply to pages
        loaded after the change — reload to see them on the current
        page. For testing your own sites, not anti-detection.
        """
        return _json_of(self._call("browser_set_emulation", {"emulation": emulation}))[
            "emulation"
        ]

    def get_emulation(self) -> dict[str, Any]:
        """Current test-emulation state."""
        return _json_of(self._call("browser_get_emulation"))["emulation"]

    def cookies(self, urls: Optional[list[str]] = None) -> dict[str, Any]:
        """Session cookies (all, or only those for urls). Values are credentials."""
        return _json_of(self._call("browser_get_cookies", {"urls": urls} if urls else {}))

    def set_cookie(self, cookie: dict[str, Any]) -> str:
        """Set one cookie; returns its name (the value is never echoed)."""
        return _json_of(self._call("browser_set_cookie", {"cookie": cookie}))["set"]

    def delete_cookies(
        self,
        name: str,
        url: Optional[str] = None,
        domain: Optional[str] = None,
        path: Optional[str] = None,
    ) -> str:
        """Delete cookies matching name; returns the name."""
        args: dict[str, Any] = {"name": name}
        for key, value in (("url", url), ("domain", domain), ("path", path)):
            if value is not None:
                args[key] = value
        return _json_of(self._call("browser_delete_cookies", args))["deleted"]

    def clear_storage(self) -> dict[str, Any]:
        """Clear cookies + web storage for the active page's origin."""
        return _json_of(self._call("browser_clear_storage"))

    def export_storage_state(self) -> dict[str, Any]:
        """Export Playwright storage state (cookies + per-origin
        localStorage; never sessionStorage/IndexedDB). ADMIN
        session; the result is a credential."""
        return _json_of(self._call("browser_export_storage_state"))

    def import_storage_state(self, state: dict[str, Any]) -> dict[str, Any]:
        """Import Playwright storage state; returns counts only."""
        return _json_of(
            self._call("browser_import_storage_state", {"storage_state": state})
        )

    # ----- Inspection -----

    def content(self, selector: Optional[str] = None) -> str:
        return _text_of(self._call("browser_get_dom", {"selector": selector} if selector else {}))

    def text(
        self, selector: Optional[str] = None, frame_id: Optional[str] = None
    ) -> str:
        args: dict[str, Any] = {}
        if selector:
            args["selector"] = selector
        if frame_id is not None:
            args["frame_id"] = frame_id
        return _text_of(self._call("browser_extract_text", args))

    def accessibility_tree(self) -> Any:
        return _json_of(self._call("browser_get_accessibility_tree"))

    def aria_snapshot(self, max_nodes: Optional[int] = None) -> dict[str, Any]:
        """Compact ARIA snapshot text (role/name/state), bounded nodes."""
        args = {"max_nodes": max_nodes} if max_nodes else {}
        return _json_of(self._call("browser_aria_snapshot", args))

    def interactive_elements(self, **query: Any) -> list[dict[str, Any]]:
        return _json_of(self._call("browser_get_interactive_elements", query))

    def links(self) -> list[dict[str, Any]]:
        return _json_of(self._call("browser_extract_links"))

    def tables(self) -> list[Any]:
        return _json_of(self._call("browser_extract_tables"))

    def extract(
        self,
        fields: list[dict[str, Any]],
        frame_id: Optional[str] = None,
    ) -> dict[str, Any]:
        """Structured extraction with a declarative field schema.

        Each field: {name, css|locator, type, required, multiple,
        max_items, attr, item_type, fields}; type is one of
        text/number/bool/url/attr/html/table/object/list. Returns
        {"data": ..., "errors": [{path, code, message}]} — field
        problems never fail the call. READ permission; no
        arbitrary JS.
        """
        args: dict[str, Any] = {"fields": fields}
        if frame_id is not None:
            args["frame_id"] = frame_id
        return _json_of(self._call("browser_extract", args))

    def form_schema(self, frame_id: Optional[str] = None) -> dict[str, Any]:
        """Form schema discovery (READ): fillable fields with
        label/name/type/required/options/constraints,
        shadow-piercing. Current values are never included."""
        args: dict[str, Any] = {}
        if frame_id is not None:
            args["frame_id"] = frame_id
        return _json_of(self._call("browser_get_form_schema", args))

    def fill_form(
        self,
        values: dict[str, Any],
        dry_run: bool = False,
        submit: bool = False,
        form_index: Optional[int] = None,
        frame_id: Optional[str] = None,
    ) -> dict[str, Any]:
        """Fill many form fields at once (INTERACT; file fields
        also require DOWNLOAD). values maps field name/label/id to
        string/number/bool/list. Everything is validated before
        anything mutates; per-field errors mean nothing was
        filled. dry_run returns the plan; submit is explicit
        opt-in. Values are never logged or echoed."""
        args: dict[str, Any] = {"values": values, "dry_run": dry_run, "submit": submit}
        if form_index is not None:
            args["form_index"] = form_index
        if frame_id is not None:
            args["frame_id"] = frame_id
        return _json_of(self._call("browser_fill_form", args))

    def a11y_audit(
        self,
        max_findings: Optional[int] = None,
        frame_id: Optional[str] = None,
    ) -> dict[str, Any]:
        """Accessibility audit (READ): bounded subset of checks
        over the accessibility tree + composed DOM — not a WCAG
        verdict. Returns findings plus totals by severity/check,
        checks_run and scanned counts."""
        args: dict[str, Any] = {}
        if max_findings is not None:
            args["max_findings"] = max_findings
        if frame_id is not None:
            args["frame_id"] = frame_id
        return _json_of(self._call("browser_a11y_audit", args))

    # ----- Visual -----

    def screenshot(
        self,
        format: str = "png",
        quality: int = 80,
        full_page: bool = False,
        element: Optional[str] = None,
        locator: Optional[dict[str, Any]] = None,
        clip: Optional[dict[str, Any]] = None,
    ) -> Screenshot:
        args: dict[str, Any] = {"format": format, "quality": quality, "full_page": full_page}
        if element:
            args["element"] = element
        if locator:
            args["locator"] = locator
        if clip:
            args["clip"] = clip
        for block in self._call("browser_screenshot", args):
            if block.get("type") == "image":
                return Screenshot(base64.b64decode(block["data"]), block["mimeType"])
        raise JXError("expected an image content block")

    def element_screenshot(
        self, locator: dict[str, Any], format: str = "png", quality: int = 80
    ) -> Screenshot:
        """Capture one element's bounding box by locator."""
        return self.screenshot(format=format, quality=quality, locator=locator)

    def pdf(self, **options: Any) -> Pdf:
        """Render the page to PDF (headless modes only).

        Options (inches): landscape, print_background, scale,
        paper_width, paper_height, margin_top/bottom/left/right.
        """
        r = _json_of(self._call("browser_pdf", options))
        return Pdf(base64.b64decode(r["data"]), r["mime_type"])

    def evaluate(self, expression: str) -> Any:
        """Evaluate JS in the page (ADMIN permission).

        Arbitrary JS is full page control; expression and result
        are size-bounded and the expression is never logged.
        """
        return _json_of(self._call("browser_evaluate", {"expression": expression}))["value"]

    # ----- Network -----

    def network_logs(self, clear: bool = False) -> list[dict[str, Any]]:
        return _json_of(self._call("browser_get_network_logs", {"clear": clear}))

    def console_logs(
        self,
        level: Optional[str] = None,
        limit: Optional[int] = None,
        since_seq: Optional[int] = None,
        clear: bool = False,
    ) -> dict[str, Any]:
        """Console messages from the bounded ring (500 entries).

        Returns {"logs": [{seq, level, type, text, source, line,
        column, timestamp}], "dropped", "total", "next_seq"}.
        Text is bounded with credential-bearing URLs scrubbed.
        """
        args: dict[str, Any] = {"clear": clear}
        if level is not None:
            args["level"] = level
        if limit is not None:
            args["limit"] = limit
        if since_seq is not None:
            args["since_seq"] = since_seq
        return _json_of(self._call("browser_get_console_logs", args))

    def clipboard_write(self, text: str) -> dict[str, Any]:
        """Write text to the page clipboard (INTERACT, max
        256KiB; never logged or traced)."""
        return _json_of(self._call("browser_clipboard_write", {"text": text}))

    def clipboard_read(self) -> dict[str, Any]:
        """Read the page clipboard (ADMIN: may hold copied
        secrets; never logged). Returns {text, chars, truncated}."""
        return _json_of(self._call("browser_clipboard_read"))

    def add_route_rule(self, rule: dict[str, Any]) -> dict[str, Any]:
        """Add a request routing rule; returns the stored rule.

        pattern is an anchored URL glob, first match wins;
        fulfill/abort answer locally, continue is still
        SSRF-policy-checked. Bodies are not echoed back.
        """
        return _json_of(self._call("browser_add_route_rule", rule))["rule"]

    def import_har(
        self,
        har: dict[str, Any],
        url_pattern: Optional[str] = None,
        not_found: Optional[str] = None,
    ) -> dict[str, Any]:
        """Import a HAR recording as exact-URL fulfill route rules.

        GET entries only; sensitive headers are dropped and bodies
        are never echoed. Unmatched requests fall back to the
        network unless not_found="abort".
        """
        args: dict[str, Any] = {"har": har}
        if url_pattern is not None:
            args["url_pattern"] = url_pattern
        if not_found is not None:
            args["not_found"] = not_found
        return _json_of(self._call("browser_import_har", args))

    def list_route_rules(self) -> list[dict[str, Any]]:
        return _json_of(self._call("browser_list_route_rules"))["rules"]

    def clear_route_rules(self, rule_id: Optional[int] = None) -> dict[str, Any]:
        """Clear all route rules, or one by id."""
        args = {"rule_id": rule_id} if rule_id is not None else {}
        return _json_of(self._call("browser_clear_route_rules", args))

    def set_body_capture(
        self, enabled: bool, max_body_bytes: Optional[int] = None
    ) -> dict[str, Any]:
        """Enable/disable opt-in response-body capture (off by default).

        Captured bodies (text/JSON/XML only, per-body cap default
        64KiB / hard cap 256KiB, 4MiB total per page) appear on
        network_logs() events and in HAR content.text. Bodies can
        contain secrets the page received; NETWORK permission.
        """
        args: dict[str, Any] = {"enabled": enabled}
        if max_body_bytes is not None:
            args["max_body_bytes"] = max_body_bytes
        return _json_of(self._call("browser_set_body_capture", args))

    def page_errors(self, clear: bool = False) -> dict[str, Any]:
        """Captured page errors (uncaught exceptions + Log errors, redacted)."""
        return _json_of(self._call("browser_get_page_errors", {"clear": clear}))

    def export_recording(self) -> dict[str, Any]:
        """Export recorded actions as a replayable step list plus
        generated TypeScript/Python SDK code. Sensitive values are
        placeholders, never values; supply them as replay
        substitutions. NETWORK permission, like the trace bundle."""
        return _json_of(self._call("browser_export_recording"))

    def replay(
        self,
        steps: list[dict[str, Any]],
        substitutions: Optional[dict[str, Any]] = None,
        step_timeout_ms: Optional[int] = None,
        stop_on_error: bool = True,
    ) -> dict[str, Any]:
        """Replay a recorded step list against this session. Steps
        are validated before anything runs; evaluate steps are
        rejected. A replay containing upload_files also requires
        DOWNLOAD permission."""
        args: dict[str, Any] = {"steps": steps, "stop_on_error": stop_on_error}
        if substitutions is not None:
            args["substitutions"] = substitutions
        if step_timeout_ms is not None:
            args["step_timeout_ms"] = step_timeout_ms
        return _json_of(self._call("browser_replay", args))

    def capture_frames(self, **options: Any) -> dict[str, Any]:
        """Timed JPEG frame bundle from the screencast (relative
        at_ms timestamps + manifest). Not an encoded video
        container; frames arrive on visual change."""
        return _json_of(self._call("browser_capture_frames", options))

    def compact_page(self, **options: Any) -> Any:
        """Compact page; pass since=<snapshot_id> for a diff, or
        frame_id=<id> for an iframe's compact page."""
        blocks = self._call("browser_get_compact_page", options)
        if options.get("format") == "markdown":
            return _text_of(blocks)
        return _json_of(blocks)

    def capture_baseline(self, name: str) -> dict[str, Any]:
        """Capture the viewport as a named visual baseline for this
        session's owner (INTERACT; overwrites the same name)."""
        return _json_of(self._call("browser_capture_baseline", {"name": name}))

    def visual_diff(self, name: str, **options: Any) -> dict[str, Any]:
        """Pixel-diff the current viewport against a named baseline.
        Options: threshold, max_diff_ratio, mask_selectors,
        include_diff_image."""
        return _json_of(
            self._call("browser_visual_diff", {"name": name, **options})
        )

    def checkpoint(
        self, name: Optional[str] = None, ttl_seconds: Optional[int] = None
    ) -> dict[str, Any]:
        """Checkpoint this session for resume after a server restart
        (ADMIN session). Typed text, permission grants, body capture
        and fulfill bodies are never persisted."""
        args: dict[str, Any] = {}
        if name is not None:
            args["name"] = name
        if ttl_seconds is not None:
            args["ttl_seconds"] = ttl_seconds
        return _json_of(self._call("browser_checkpoint_session", args))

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

    def usage(self) -> dict[str, Any]:
        """Per-session usage counters and quota (counts/bytes only)."""
        return _json_of(self._call("browser_get_usage"))

    def close(self) -> None:
        if self._closed:
            return
        self._call("browser_close")
        self._closed = True
