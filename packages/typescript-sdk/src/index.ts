/**
 * @jx-browser/sdk: TypeScript client for the JX Browser MCP server.
 *
 * The SDK spawns `jx-browser mcp start` and speaks MCP over stdio, or
 * connects to a running server's remote MCP endpoint (Streamable HTTP,
 * `JXBrowser.connect`), and exposes the browser operations as typed
 * async methods. It never re-implements browser logic: everything is
 * executed by the Rust engine.
 *
 * Usage:
 * ```ts
 * import { JXBrowser } from "@jx-browser/sdk";
 *
 * const browser = await JXBrowser.launch({ mode: "lightweight", owner: "my-agent" });
 * const session = await browser.newSession();
 * await session.navigate("https://example.com");
 * console.log(await session.text());
 * await browser.close();
 * ```
 */

import { spawn, type ChildProcessWithoutNullStreams } from "node:child_process";
import type {
  A11yAuditResult,
  AriaSnapshot,
  ClipboardReadResult,
  ClipboardWriteResult,
  ConsoleLogsResult,
  BodyCaptureState,
  CaptureFramesOptions,
  CheckpointList,
  AuditLogPage,
  ReloadReport,
  CheckpointMeta,
  CheckpointOptions,
  CheckpointRestoreReport,
  BaselineList,
  BaselineMeta,
  VisualDiffOptions,
  VisualDiffResult,
  BrowserPermission,
  BrowserMode,
  ClearRouteRulesResult,
  ClearStorageResult,
  ContentBlock,
  CookieSpec,
  CookiesResult,
  DialogPolicy,
  DialogPolicyResult,
  DialogsResult,
  DownloadOutcome,
  DownloadsResult,
  DragOutcome,
  ElementInfo,
  EmulationOptions,
  EmulationState,
  ExtractField,
  ExtractResult,
  FillFormOptions,
  FormFillResult,
  FormSchema,
  FrameBundle,
  FramesResult,
  HarImportOptions,
  HarImportResult,
  InteractiveQuery,
  LoadState,
  Locator,
  LocatorOutcome,
  NetworkEvent,
  PdfOptions,
  RecordedStep,
  RecordingExport,
  ReplayOptions,
  ReplayReport,
  PageErrorsResult,
  Permission,
  PermissionSetting,
  PermissionsResult,
  PopupInfo,
  PopupPolicy,
  PopupsResult,
  ResetPermissionsResult,
  RouteRule,
  RouteRuleInput,
  ScreenshotOptions,
  SessionInfo,
  SessionUsage,
  StorageState,
  StorageStateImportResult,
  TabEventsResult,
  RequestHumanOptions,
  TakeoverReason,
  TakeoverResult,
  TakeoverStateResult,
  TabInfo,
  UploadOutcome,
  WaitForSelectorOptions,
  WaitForFrameOptions,
  WaitForPopupOptions,
  WaitForTextOptions,
  WaitOptions,
  WaitResult,
  WaitForChangeResult,
  WatchListResult,
  WatchResult,
  WatchSpec,
} from "./types.js";

export type * from "./types.js";

/** Error returned by the engine or the protocol layer. */
export class JXError extends Error {
  /** Machine-readable category when the engine reported one. */
  readonly kind: string | undefined;

  constructor(message: string, kind?: string) {
    super(message);
    this.name = "JXError";
    this.kind = kind;
  }
}

/** A screenshot returned as raw bytes plus mime type. */
export interface Screenshot {
  data: Buffer;
  mimeType: string;
}

/** A generated PDF as raw bytes plus mime type. */
export interface Pdf {
  data: Buffer;
  mimeType: string;
}

interface RpcRequest {
  jsonrpc: "2.0";
  id?: number;
  method: string;
  params?: unknown;
}

interface RpcResponse {
  jsonrpc: "2.0";
  id?: number | null;
  result?: unknown;
  error?: { code: number; message: string };
}

interface ToolCallResult {
  content: ContentBlock[];
  isError?: boolean;
}

const PROTOCOL_VERSION = "2025-06-18";

export interface LaunchOptions {
  /** Execution profile. Defaults to the CLI default (lightweight). */
  mode?: BrowserMode;
  /** Agent that owns the session. */
  owner?: string;
  /** Permission level granted to the owner. */
  permission?: Permission;
  /** Saved auth profile to restore (cookies + localStorage). */
  profile?: string;
  /** Playwright storage state to import at launch. Mutually exclusive with profile. */
  storageState?: StorageState;
  /** "process" (default, dedicated Chromium) or "context" (shared process, denser, weaker isolation). */
  isolation?: "process" | "context";
  /** Test emulation applied at launch (viewport/locale/timezone/geolocation/user agent). */
  emulation?: EmulationOptions;
  /** Also serve REST/viewer on this address inside the MCP process,
   * sharing the same sessions, so a human can take over (captcha/
   * login/2FA). Token via env JX_API_TOKEN. E.g. "127.0.0.1:8080". */
  viewerAddr?: string;
  /** Override the command that starts the MCP server. */
  command?: string;
  args?: string[];
  env?: Record<string, string>;
}

/** Options for connecting to a running server's remote MCP endpoint. */
export interface ConnectOptions extends Omit<LaunchOptions, "command" | "args" | "env" | "viewerAddr"> {
  /** Bearer token (operator or scoped). Omit only for a no-token loopback server. */
  token?: string;
  /** Extra headers sent with every MCP request. */
  headers?: Record<string, string>;
}

/** The transport surface JXBrowser/Session drive: stdio or HTTP. */
export interface McpTransport {
  request<T = unknown>(method: string, params?: unknown): Promise<T>;
  notify(method: string, params?: unknown): void | Promise<void>;
  initialize(): Promise<void>;
  listTools(): Promise<{ name: string; description?: string; inputSchema: unknown }[]>;
  callTool(name: string, args?: Record<string, unknown>): Promise<ContentBlock[]>;
  close(): Promise<void>;
}

function toolResult(content: ContentBlock[], isError?: boolean): ContentBlock[] {
  if (isError) {
    const message = content
      .map((c) => (c.type === "text" ? c.text : `[${c.mimeType} image]`))
      .join("\n");
    throw new JXError(message, parseKind(message));
  }
  return content;
}

/**
 * Low-level MCP stdio client: newline-delimited JSON-RPC 2.0.
 */
export class McpClient implements McpTransport {
  private child: ChildProcessWithoutNullStreams;
  private nextId = 1;
  private pending = new Map<number, { resolve: (v: unknown) => void; reject: (e: Error) => void }>();
  private buffer = "";
  private closed = false;

  constructor(command: string, args: string[], env?: Record<string, string>) {
    this.child = spawn(command, args, {
      stdio: ["pipe", "pipe", "pipe"],
      env: { ...process.env, ...(env ?? {}) },
    });
    this.child.stdout.setEncoding("utf8");
    this.child.stdout.on("data", (chunk: string) => this.onData(chunk));
    this.child.stderr.setEncoding("utf8");
    this.child.stderr.on("data", () => {
      /* diagnostics only; not surfaced to avoid log noise */
    });
    this.child.on("exit", (code) => {
      this.closed = true;
      const err = new JXError(`MCP server exited with code ${code ?? "null"}`);
      for (const p of this.pending.values()) p.reject(err);
      this.pending.clear();
    });
  }

  private onData(chunk: string): void {
    this.buffer += chunk;
    let idx: number;
    while ((idx = this.buffer.indexOf("\n")) >= 0) {
      const line = this.buffer.slice(0, idx).trim();
      this.buffer = this.buffer.slice(idx + 1);
      if (!line) continue;
      let msg: RpcResponse;
      try {
        msg = JSON.parse(line) as RpcResponse;
      } catch {
        continue;
      }
      if (typeof msg.id === "number") {
        const p = this.pending.get(msg.id);
        if (!p) continue;
        this.pending.delete(msg.id);
        if (msg.error) p.reject(new JXError(msg.error.message));
        else p.resolve(msg.result);
      }
      // Server-initiated notifications (no id) are ignored by this client.
    }
  }

  /** Send a request and await its result. */
  request<T = unknown>(method: string, params?: unknown): Promise<T> {
    if (this.closed) return Promise.reject(new JXError("MCP server is closed"));
    const id = this.nextId++;
    const req: RpcRequest = { jsonrpc: "2.0", id, method, params };
    return new Promise<T>((resolve, reject) => {
      this.pending.set(id, { resolve: (v) => resolve(v as T), reject });
      this.child.stdin.write(JSON.stringify(req) + "\n");
    });
  }

  /** Send a notification (no id, no reply). */
  notify(method: string, params?: unknown): void {
    const req: RpcRequest = { jsonrpc: "2.0", method, params };
    this.child.stdin.write(JSON.stringify(req) + "\n");
  }

  /** Initialize the session per MCP. */
  async initialize(): Promise<void> {
    await this.request("initialize", {
      protocolVersion: PROTOCOL_VERSION,
      capabilities: {},
      clientInfo: { name: "@jx-browser/sdk", version: "0.7.0" },
    });
    this.notify("notifications/initialized");
  }

  /** List the server's tools. */
  async listTools(): Promise<{ name: string; description?: string; inputSchema: unknown }[]> {
    const result = await this.request<{ tools: { name: string; description?: string; inputSchema: unknown }[] }>("tools/list");
    return result.tools;
  }

  /** Call a tool; throws JXError on tool-level failure. */
  async callTool(name: string, args: Record<string, unknown> = {}): Promise<ContentBlock[]> {
    const result = await this.request<ToolCallResult>("tools/call", { name, arguments: args });
    return toolResult(result.content, result.isError);
  }

  /** Close stdin and wait for exit. */
  async close(): Promise<void> {
    if (this.closed) return;
    this.child.stdin.end();
    await new Promise<void>((resolve) => {
      if (this.closed) return resolve();
      this.child.once("exit", () => resolve());
      setTimeout(() => {
        if (!this.closed) this.child.kill("SIGKILL");
        resolve();
      }, 5000);
    });
  }
}

/**
 * Low-level remote MCP client: Streamable HTTP (MCP 2025-06-18)
 * against a running `jx-browser serve` (or the MCP viewer's HTTP
 * surface). The URL is the `/mcp` endpoint, e.g.
 * `http://127.0.0.1:8080/mcp`. Auth is the REST bearer token:
 * operator, or a scoped token confined exactly as over REST.
 */
export class HttpMcpClient implements McpTransport {
  private url: string;
  private token: string | undefined;
  private extraHeaders: Record<string, string>;
  private nextId = 1;
  private sessionId: string | undefined;
  private closed = false;

  constructor(url: string, options: { token?: string; headers?: Record<string, string> } = {}) {
    this.url = url;
    this.token = options.token;
    this.extraHeaders = options.headers ?? {};
  }

  private async post(payload: RpcRequest): Promise<RpcResponse | undefined> {
    if (this.closed) throw new JXError("MCP client is closed");
    const headers: Record<string, string> = {
      "Content-Type": "application/json",
      Accept: "application/json, text/event-stream",
      ...this.extraHeaders,
    };
    if (this.token) headers.Authorization = `Bearer ${this.token}`;
    if (this.sessionId) {
      headers["Mcp-Session-Id"] = this.sessionId;
      headers["MCP-Protocol-Version"] = PROTOCOL_VERSION;
    }
    const resp = await fetch(this.url, {
      method: "POST",
      headers,
      body: JSON.stringify(payload),
    });
    const issued = resp.headers.get("mcp-session-id");
    if (issued) this.sessionId = issued;
    const text = await resp.text();
    if (resp.status === 202) return undefined;
    // JSON body, or a single SSE event carrying the reply.
    let msg: RpcResponse | undefined;
    const data = text
      .split("\n")
      .filter((l) => l.startsWith("data:"))
      .map((l) => l.slice(5).trim())
      .join("\n");
    try {
      msg = JSON.parse(data || text) as RpcResponse;
    } catch {
      msg = undefined;
    }
    if (!resp.ok) {
      const detail = msg?.error?.message ?? text.slice(0, 200);
      throw new JXError(`remote MCP HTTP ${resp.status}: ${detail}`);
    }
    return msg;
  }

  /** Send a request and await its result. */
  async request<T = unknown>(method: string, params?: unknown): Promise<T> {
    const id = this.nextId++;
    const msg = await this.post({ jsonrpc: "2.0", id, method, params });
    if (!msg) throw new JXError(`no response to ${method}`);
    if (msg.error) throw new JXError(msg.error.message);
    return msg.result as T;
  }

  /** Send a notification (no id, no reply). */
  async notify(method: string, params?: unknown): Promise<void> {
    await this.post({ jsonrpc: "2.0", method, params });
  }

  /** Initialize the session per MCP. */
  async initialize(): Promise<void> {
    await this.request("initialize", {
      protocolVersion: PROTOCOL_VERSION,
      capabilities: {},
      clientInfo: { name: "@jx-browser/sdk", version: "0.7.0" },
    });
    await this.notify("notifications/initialized");
  }

  /** List the server's tools. */
  async listTools(): Promise<{ name: string; description?: string; inputSchema: unknown }[]> {
    const result = await this.request<{ tools: { name: string; description?: string; inputSchema: unknown }[] }>("tools/list");
    return result.tools;
  }

  /** Call a tool; throws JXError on tool-level failure. */
  async callTool(name: string, args: Record<string, unknown> = {}): Promise<ContentBlock[]> {
    const result = await this.request<ToolCallResult>("tools/call", { name, arguments: args });
    return toolResult(result.content, result.isError);
  }

  /** Terminate the MCP session (DELETE). Browser sessions created
   * through it belong to the principal and are closed by
   * JXBrowser.close() first. */
  async close(): Promise<void> {
    if (this.closed) return;
    this.closed = true;
    if (!this.sessionId) return;
    const headers: Record<string, string> = { ...this.extraHeaders, "Mcp-Session-Id": this.sessionId };
    if (this.token) headers.Authorization = `Bearer ${this.token}`;
    await fetch(this.url, { method: "DELETE", headers }).catch(() => undefined);
    this.sessionId = undefined;
  }
}

function parseKind(message: string): string | undefined {
  const m = /^\[([a-z_]+)\]/.exec(message);
  return m?.[1];
}

function jsonOf<T>(blocks: ContentBlock[]): T {
  const text = blocks.find((b) => b.type === "text");
  if (!text || text.type !== "text") throw new JXError("expected a text content block");
  try {
    return JSON.parse(text.text) as T;
  } catch {
    throw new JXError(`expected JSON, got: ${text.text.slice(0, 200)}`);
  }
}

function textOf(blocks: ContentBlock[]): string {
  const text = blocks.find((b) => b.type === "text");
  return text && text.type === "text" ? text.text : "";
}

function imageOf(blocks: ContentBlock[]): Screenshot {
  const img = blocks.find((b) => b.type === "image");
  if (!img || img.type !== "image") throw new JXError("expected an image content block");
  return { data: Buffer.from(img.data, "base64"), mimeType: img.mimeType };
}

/** A browser manager: owns the MCP connection and created sessions. */
export class JXBrowser {
  private client: McpTransport;
  private sessions = new Set<Session>();
  private launchArgs: Record<string, unknown>;
  private closed = false;

  private constructor(client: McpTransport, launchArgs: Record<string, unknown>) {
    this.client = client;
    this.launchArgs = launchArgs;
  }

  /**
   * Start the MCP server and open a first session.
   * `command` defaults to `jx-browser` with `mcp start`.
   */
  static async launch(options: LaunchOptions = {}): Promise<JXBrowser> {
    const client = new McpClient(options.command ?? "jx-browser", options.args ?? ["mcp", "start", ...(options.viewerAddr ? ["--viewer-addr", options.viewerAddr] : [])], options.env);
    await client.initialize();
    const browser = new JXBrowser(client, {
      ...(options.mode ? { mode: options.mode } : {}),
      ...(options.owner ? { owner: options.owner } : {}),
      ...(options.permission ? { permission: options.permission } : {}),
      ...(options.profile ? { profile: options.profile } : {}),
      ...(options.storageState !== undefined ? { storage_state: options.storageState } : {}),
      ...(options.isolation ? { isolation: options.isolation } : {}),
      ...(options.emulation ? { emulation: options.emulation } : {}),
    });
    await browser.newSession();
    return browser;
  }

  /**
   * Connect to a running server's remote MCP endpoint (Streamable
   * HTTP) and open a first session. `url` is the `/mcp` endpoint,
   * e.g. `http://127.0.0.1:8080/mcp`; `token` is the REST bearer
   * token (operator or scoped — a scoped token is confined exactly
   * as over REST, so `owner`/`permission` beyond its scope fail).
   */
  static async connect(url: string, options: ConnectOptions = {}): Promise<JXBrowser> {
    const client = new HttpMcpClient(url, { token: options.token, headers: options.headers });
    await client.initialize();
    const browser = new JXBrowser(client, {
      ...(options.mode ? { mode: options.mode } : {}),
      ...(options.owner ? { owner: options.owner } : {}),
      ...(options.permission ? { permission: options.permission } : {}),
      ...(options.profile ? { profile: options.profile } : {}),
      ...(options.storageState !== undefined ? { storage_state: options.storageState } : {}),
      ...(options.isolation ? { isolation: options.isolation } : {}),
      ...(options.emulation ? { emulation: options.emulation } : {}),
    });
    await browser.newSession();
    return browser;
  }

  /** Open a new isolated session. */
  async newSession(overrides: Partial<LaunchOptions> = {}): Promise<Session> {
    if (this.closed) throw new JXError("browser is closed");
    const args = {
      ...this.launchArgs,
      ...(overrides.mode ? { mode: overrides.mode } : {}),
      ...(overrides.owner ? { owner: overrides.owner } : {}),
      ...(overrides.permission ? { permission: overrides.permission } : {}),
      ...(overrides.profile ? { profile: overrides.profile } : {}),
      ...(overrides.storageState !== undefined ? { storage_state: overrides.storageState } : {}),
      ...(overrides.isolation ? { isolation: overrides.isolation } : {}),
      ...(overrides.emulation ? { emulation: overrides.emulation } : {}),
    };
    const result = jsonOf<{ session_id: string; mode: BrowserMode }>(
      await this.client.callTool("browser_launch", args),
    );
    const session = new Session(this, this.client, result.session_id);
    this.sessions.add(session);
    return session;
  }

  /** List all sessions known to the server. */
  async listSessions(): Promise<SessionInfo[]> {
    return jsonOf<SessionInfo[]>(await this.client.callTool("browser_get_status"));
  }

  /** Access an existing session by id (e.g. one created earlier). */
  async attach(sessionId: string): Promise<Session> {
    const list = await this.listSessions();
    if (!list.some((s) => s.id === sessionId)) throw new JXError(`no session ${sessionId}`);
    const session = new Session(this, this.client, sessionId);
    this.sessions.add(session);
    return session;
  }

  /** List this browser owner's session checkpoints (metadata only). */
  async listCheckpoints(owner?: string): Promise<CheckpointList> {
    const args = { ...(owner ?? this.launchArgs.owner ? { owner: owner ?? this.launchArgs.owner } : {}) };
    return jsonOf(await this.client.callTool("browser_list_checkpoints", args));
  }

  /**
   * Restore a checkpoint into a new session (resume after a server
   * restart). Owner defaults to the launch owner; mode/isolation
   * default to the checkpoint's. Returns the session plus the
   * restore report (warnings for parts not restored exactly).
   */
  async restoreCheckpoint(
    checkpointId: string,
    overrides: Partial<LaunchOptions> = {},
  ): Promise<{ session: Session; report: CheckpointRestoreReport }> {
    if (this.closed) throw new JXError("browser is closed");
    const args = {
      checkpoint_id: checkpointId,
      ...(overrides.owner ?? this.launchArgs.owner
        ? { owner: overrides.owner ?? this.launchArgs.owner }
        : {}),
      ...(overrides.mode ? { mode: overrides.mode } : {}),
      ...(overrides.permission ? { permission: overrides.permission } : {}),
      ...(overrides.isolation ? { isolation: overrides.isolation } : {}),
    };
    const report = jsonOf<CheckpointRestoreReport>(
      await this.client.callTool("browser_restore_checkpoint", args),
    );
    const session = new Session(this, this.client, report.session_id);
    this.sessions.add(session);
    return { session, report };
  }

  /** Delete one of the owner's session checkpoints. */
  async deleteCheckpoint(checkpointId: string, owner?: string): Promise<{ deleted: string; owner: string }> {
    const args = {
      checkpoint_id: checkpointId,
      ...(owner ?? this.launchArgs.owner ? { owner: owner ?? this.launchArgs.owner } : {}),
    };
    return jsonOf(await this.client.callTool("browser_delete_checkpoint", args));
  }

  /** List the owner's visual baselines (metadata only). */
  async listBaselines(owner?: string): Promise<BaselineList> {
    const args = { ...(owner ?? this.launchArgs.owner ? { owner: owner ?? this.launchArgs.owner } : {}) };
    return jsonOf(await this.client.callTool("browser_list_baselines", args));
  }

  /** Delete one of the owner's visual baselines. */
  async deleteBaseline(name: string, owner?: string): Promise<{ deleted: string; owner: string }> {
    const args = {
      name,
      ...(owner ?? this.launchArgs.owner ? { owner: owner ?? this.launchArgs.owner } : {}),
    };
    return jsonOf(await this.client.callTool("browser_delete_baseline", args));
  }

  /**
   * Content-free audit log (operator surface): who/what/when/
   * outcome for REST and MCP calls. `sinceSeq` pages forward.
   */
  async auditLog(limit = 100, sinceSeq = 0): Promise<AuditLogPage> {
    return jsonOf(
      await this.client.callTool("browser_get_audit_log", {
        limit,
        since_seq: sinceSeq,
      }),
    );
  }

  /**
   * Live-reload the startup config file without restarting:
   * token rotation/revocation (revoked principals' sessions
   * close), rate limits, trusted proxies, audit, quotas.
   */
  async reloadConfig(): Promise<ReloadReport> {
    return jsonOf(await this.client.callTool("browser_reload_config", {}));
  }

  /** The raw MCP client, for tools not wrapped by the SDK. */
  get mcp(): McpTransport {
    return this.client;
  }

  /** Close every session and stop the server. */
  async close(): Promise<void> {
    if (this.closed) return;
    // Close sessions in parallel: the server handles them concurrently,
    // so shutdown is one browser teardown, not N sequential ones.
    await Promise.all(
      [...this.sessions].map((session) => session.close().catch(() => undefined)),
    );
    this.closed = true;
    await this.client.close();
  }
}

/** One isolated browser session. */
export class Session {
  readonly id: string;
  private browser: JXBrowser;
  private client: McpTransport;
  private closed = false;

  /** @internal use JXBrowser.newSession */
  constructor(browser: JXBrowser, client: McpTransport, id: string) {
    this.browser = browser;
    this.client = client;
    this.id = id;
  }

  private call(name: string, args: object = {}): Promise<ContentBlock[]> {
    if (this.closed) return Promise.reject(new JXError(`session ${this.id} is closed`));
    return this.client.callTool(name, { session_id: this.id, ...args });
  }

  // ----- Navigation -----

  /** Navigate the active tab and wait for load. Returns the final url/title. */
  async goto(url: string): Promise<{ url: string; title: string }> {
    return jsonOf(await this.call("browser_navigate", { url }));
  }

  /** Alias of {@link goto}. */
  navigate(url: string): Promise<{ url: string; title: string }> {
    return this.goto(url);
  }

  async back(): Promise<{ url: string }> {
    return jsonOf(await this.call("browser_back"));
  }

  async forward(): Promise<{ url: string }> {
    return jsonOf(await this.call("browser_forward"));
  }

  async reload(): Promise<{ url: string }> {
    return jsonOf(await this.call("browser_reload"));
  }

  // ----- Tabs -----

  /** Open a new tab; returns its id. */
  async newPage(): Promise<string> {
    const r = jsonOf<{ tab_id: string }>(await this.call("browser_new_tab"));
    return r.tab_id;
  }

  async closePage(tabId: string): Promise<void> {
    await this.call("browser_close_tab", { tab_id: tabId });
  }

  async listTabs(): Promise<TabInfo[]> {
    return jsonOf(await this.call("browser_list_tabs"));
  }


  /** Make a tab the active tab. */
  async focusTab(tabId: string): Promise<{ active_tab_id: string }> {
    return jsonOf(await this.call("browser_focus_tab", { tab_id: tabId }));
  }

  /** Popup tabs the page opened; pending popups are adopted as tabs
   * (not auto-focused). SSRF-intercepted before first navigation. */
  async listPopups(): Promise<PopupsResult> {
    return jsonOf(await this.call("browser_list_popups"));
  }

  /** Wait for the next popup and adopt it. */
  async waitForPopup(options: WaitForPopupOptions = {}): Promise<PopupInfo> {
    return jsonOf(await this.call("browser_wait_for_popup", options));
  }

  async setPopupPolicy(policy: PopupPolicy): Promise<{ policy: PopupPolicy }> {
    return jsonOf(await this.call("browser_set_popup_policy", { policy }));
  }

  /** Bounded tab lifecycle event log. */
  async tabEvents(): Promise<TabEventsResult> {
    return jsonOf(await this.call("browser_tab_events"));
  }

  /** Pause and ask a human to take over (captcha/login/2FA/other).
   * The operator drives the page in the authenticated viewer and
   * marks done; then await waitForHuman(). Requires the viewer:
   * launch with viewerAddr, or use the serve process. */
  async requestHuman(reason: TakeoverReason, options: RequestHumanOptions = {}): Promise<TakeoverResult> {
    return jsonOf(await this.call("browser_request_human", { reason, ...options }));
  }

  /** Block until the human completes/cancels or the request times
   * out. timeout_ms bounds this wait only (returns awaiting state). */
  async waitForHuman(timeoutMs?: number): Promise<TakeoverResult> {
    return jsonOf(await this.call("browser_wait_for_human", timeoutMs ? { timeout_ms: timeoutMs } : {}));
  }

  /** Takeover state + audit trail (never input content). */
  async takeoverState(): Promise<TakeoverStateResult> {
    return jsonOf(await this.call("browser_get_takeover"));
  }


  /** Start a page-change watch (locator/text/url) on a tab.
   * Changes become hash events; optional webhook_url POSTs them
   * HMAC-signed to an operator-allowlisted host. NETWORK. */
  async startWatch(spec: WatchSpec): Promise<WatchResult> {
    return jsonOf(await this.call("browser_start_watch", spec));
  }

  /** Watches on this session with retained change events. */
  async listWatches(): Promise<WatchListResult> {
    return jsonOf(await this.call("browser_list_watches"));
  }

  /** Block until a watch records a change after sinceSeq, ends,
   * or timeoutMs (default 30000) expires. */
  async waitForChange(
    watchId: string,
    options: { since_seq?: number; timeout_ms?: number } = {},
  ): Promise<WaitForChangeResult> {
    return jsonOf(
      await this.call("browser_wait_for_change", { watch_id: watchId, ...options }),
    );
  }

  /** Stop a watch; its events stay readable. NETWORK. */
  async stopWatch(watchId: string): Promise<WatchResult> {
    return jsonOf(await this.call("browser_stop_watch", { watch_id: watchId }));
  }

  /** Grant/deny/prompt a browser permission (geolocation,
   * notifications, camera, microphone, clipboard-read/write, or a
   * CDP PermissionType name) for an origin (default: active page).
   * Requires ADMIN permission. */
  async setPermission(
    permission: string,
    setting: PermissionSetting,
    origin?: string,
  ): Promise<BrowserPermission> {
    return jsonOf(
      await this.call("browser_set_permission", { permission, setting, origin }),
    );
  }

  async listPermissions(): Promise<PermissionsResult> {
    return jsonOf(await this.call("browser_list_permissions"));
  }

  /** Reset all DevTools-set permissions (ADMIN). Active geolocation
   * emulation re-applies its grant. */
  async resetPermissions(): Promise<ResetPermissionsResult> {
    return jsonOf(await this.call("browser_reset_permissions"));
  }

  // ----- Interaction -----

  /** Frames of the active tab (main + iframes). Pass a frame id as
   * frame_id to click/fill/text/compactPage/interactiveElements. */
  async listFrames(): Promise<FramesResult> {
    return jsonOf(await this.call("browser_list_frames"));
  }

  /** Wait for a frame to exist and finish loading. */
  async waitForFrame(options: WaitForFrameOptions = {}): Promise<WaitResult> {
    return jsonOf(await this.call("browser_wait_for_frame", options));
  }

  async click(locator: Locator, options: { frame_id?: string } = {}): Promise<LocatorOutcome> {
    const r = jsonOf<{ clicked: ElementInfo; strategy: string }>(
      await this.call("browser_click", { locator, ...options }),
    );
    return { element: r.clicked, strategy: r.strategy };
  }

  async fill(locator: Locator, text: string, options: { frame_id?: string } = {}): Promise<LocatorOutcome> {
    const r = jsonOf<{ element: ElementInfo }>(await this.call("browser_fill", { locator, text, ...options }));
    return { element: r.element, strategy: "fill" };
  }

  async type(locator: Locator, text: string): Promise<LocatorOutcome> {
    const r = jsonOf<{ element: ElementInfo }>(await this.call("browser_type", { locator, text }));
    return { element: r.element, strategy: "type" };
  }

  async hover(locator: Locator): Promise<LocatorOutcome> {
    const r = jsonOf<{ element: ElementInfo }>(await this.call("browser_hover", { locator }));
    return { element: r.element, strategy: "hover" };
  }

  async press(key: string): Promise<void> {
    await this.call("browser_press_key", { key });
  }

  async scroll(options: { selector?: string; dx?: number; dy?: number } = {}): Promise<void> {
    await this.call("browser_scroll", options);
  }

  async doubleClick(locator: Locator): Promise<LocatorOutcome> {
    return jsonOf(await this.call("browser_double_click", { locator }));
  }

  /** Select a <select> option by value or label. */
  async selectOption(locator: Locator, value: string): Promise<LocatorOutcome> {
    return jsonOf(await this.call("browser_select_option", { locator, value }));
  }

  async check(locator: Locator): Promise<LocatorOutcome> {
    return jsonOf(await this.call("browser_check", { locator }));
  }

  async uncheck(locator: Locator): Promise<LocatorOutcome> {
    return jsonOf(await this.call("browser_uncheck", { locator }));
  }

  /** Drag source onto target; both must be visible together. */
  async dragAndDrop(source: Locator, target: Locator): Promise<DragOutcome> {
    return jsonOf(await this.call("browser_drag_and_drop", { source, target }));
  }

  /**
   * Set files on a file input (which may be hidden). Local paths,
   * max 32 regular files, 512 MiB each. Requires DOWNLOAD permission:
   * uploading exposes local files to the page.
   */
  async uploadFiles(locator: Locator, files: string[]): Promise<UploadOutcome> {
    return jsonOf(await this.call("browser_upload_files", { locator, files }));
  }

  // ----- Waits, dialogs, downloads -----

  /** Wait for a selector state; timeouts throw naming the blocker. */
  async waitForSelector(selector: string, options: WaitForSelectorOptions = {}): Promise<WaitResult> {
    return jsonOf(await this.call("browser_wait_for_selector", { selector, ...options }));
  }

  /** Wait for visible text (case-insensitive unless case_sensitive). */
  async waitForText(text: string, options: WaitForTextOptions = {}): Promise<WaitResult> {
    return jsonOf(await this.call("browser_wait_for_text", { text, ...options }));
  }

  /** Wait for the URL to match a substring, or a `*`-glob over the whole URL. */
  async waitForUrl(pattern: string, options: WaitOptions = {}): Promise<WaitResult> {
    return jsonOf(await this.call("browser_wait_for_url", { pattern, ...options }));
  }

  async waitForLoadState(state: LoadState = "load", options: WaitOptions = {}): Promise<WaitResult> {
    return jsonOf(await this.call("browser_wait_for_load_state", { state, ...options }));
  }

  /**
   * How JavaScript dialogs are answered (default dismiss, so
   * confirm() returns false). Dialogs are answered the moment they
   * open, never left to freeze the page. promptText is used only
   * when accepting a prompt and is never echoed back.
   */
  async setDialogPolicy(policy: DialogPolicy, promptText?: string): Promise<DialogPolicyResult> {
    return jsonOf(
      await this.call("browser_set_dialog_policy", {
        policy,
        ...(promptText !== undefined ? { prompt_text: promptText } : {}),
      }),
    );
  }

  /** Recent dialogs across the session's tabs, with the current policy. */
  async dialogs(): Promise<DialogsResult> {
    return jsonOf(await this.call("browser_get_dialogs"));
  }

  /**
   * Click a locator and wait for the resulting download (downloads
   * are denied by default; enabled for this call only).
   */
  async download(locator: Locator): Promise<DownloadOutcome> {
    return jsonOf(await this.call("browser_download", { locator }));
  }

  /** Downloads in the session directory: filename/bytes/state, no paths. */
  async downloads(): Promise<DownloadsResult> {
    return jsonOf(await this.call("browser_list_downloads"));
  }

  // ----- Emulation and cookies -----

  /**
   * Merge test-emulation overrides (viewport/locale/timezone/
   * geolocation/user agent) into the session; new tabs inherit them,
   * `{ clear: true }` resets. Returns the stored state. Locale,
   * timezone and user-agent overrides apply to pages loaded after
   * the change — reload to see them on the current page.
   */
  async setEmulation(emulation: EmulationOptions): Promise<EmulationState> {
    const r = jsonOf<{ emulation: EmulationState }>(
      await this.call("browser_set_emulation", { emulation }),
    );
    return r.emulation;
  }

  /** Current test-emulation state. */
  async getEmulation(): Promise<EmulationState> {
    const r = jsonOf<{ emulation: EmulationState }>(
      await this.call("browser_get_emulation"),
    );
    return r.emulation;
  }

  /** Session cookies (all, or only those for `urls`). Values are credentials. */
  async cookies(urls?: string[]): Promise<CookiesResult> {
    return jsonOf(await this.call("browser_get_cookies", urls ? { urls } : {}));
  }

  /** Set one cookie; returns its name (the value is never echoed). */
  async setCookie(cookie: CookieSpec): Promise<string> {
    const r = jsonOf<{ set: string }>(await this.call("browser_set_cookie", { cookie }));
    return r.set;
  }

  /** Delete cookies matching name (optionally url/domain/path); returns the name. */
  async deleteCookies(
    name: string,
    options: { url?: string; domain?: string; path?: string } = {},
  ): Promise<string> {
    const r = jsonOf<{ deleted: string }>(
      await this.call("browser_delete_cookies", { name, ...options }),
    );
    return r.deleted;
  }

  /** Clear cookies + web storage for the active page's origin. */
  async clearStorage(): Promise<ClearStorageResult> {
    return jsonOf(await this.call("browser_clear_storage"));
  }

  /**
   * Export Playwright storage state (cookies + per-origin
   * localStorage; never sessionStorage/IndexedDB). ADMIN session;
   * the result is a credential.
   */
  async exportStorageState(): Promise<StorageState> {
    return jsonOf(await this.call("browser_export_storage_state"));
  }

  /** Import Playwright storage state into this session; returns counts. */
  async importStorageState(state: StorageState): Promise<StorageStateImportResult> {
    return jsonOf(await this.call("browser_import_storage_state", { storage_state: state }));
  }

  // ----- Inspection -----

  /** Serialized HTML of the page or a selector. */
  async content(selector?: string): Promise<string> {
    return textOf(await this.call("browser_get_dom", selector ? { selector } : {}));
  }

  /** Visible text of the page or a selector. */
  async text(selector?: string, options: { frame_id?: string } = {}): Promise<string> {
    return textOf(
      await this.call("browser_extract_text", { ...(selector ? { selector } : {}), ...options }),
    );
  }

  /** Simplified accessibility tree. */
  async accessibilityTree(): Promise<unknown> {
    return jsonOf(await this.call("browser_get_accessibility_tree"));
  }

  /** Compact ARIA snapshot text (role/name/state), bounded nodes. */
  async ariaSnapshot(maxNodes?: number): Promise<AriaSnapshot> {
    return jsonOf(
      await this.call("browser_aria_snapshot", maxNodes ? { max_nodes: maxNodes } : {}),
    );
  }

  async interactiveElements(query: InteractiveQuery = {}): Promise<ElementInfo[]> {
    return jsonOf(await this.call("browser_get_interactive_elements", query));
  }

  async links(): Promise<{ text: string; href: string }[]> {
    return jsonOf(await this.call("browser_extract_links"));
  }

  async tables(): Promise<string[][][]> {
    return jsonOf(await this.call("browser_extract_tables"));
  }

  /**
   * Structured extraction with a declarative field schema (READ;
   * no arbitrary JS). Returns {data, errors}: field problems are
   * per-field errors with JSON paths, never a failed call.
   */
  async extract(
    fields: ExtractField[],
    options: { frame_id?: string } = {},
  ): Promise<ExtractResult> {
    return jsonOf(await this.call("browser_extract", { fields, ...options }));
  }

  /**
   * Form schema discovery (READ): fillable fields with
   * label/name/type/required/options/constraints, shadow-piercing.
   * Current values are never included.
   */
  async formSchema(options: { frame_id?: string } = {}): Promise<FormSchema> {
    return jsonOf(await this.call("browser_get_form_schema", options));
  }

  /**
   * Fill many form fields at once (INTERACT; file fields also
   * require DOWNLOAD). values maps field name/label/id to
   * string/number/bool/array. Everything is validated before
   * anything mutates; per-field errors mean nothing was filled.
   * dry_run returns the plan; submit is explicit opt-in.
   */
  async fillForm(
    values: Record<string, string | number | boolean | string[]>,
    options: FillFormOptions = {},
  ): Promise<FormFillResult> {
    return jsonOf(await this.call("browser_fill_form", { values, ...options }));
  }

  /**
   * Accessibility audit (READ): bounded subset of checks over the
   * accessibility tree + composed DOM — not a WCAG verdict.
   */
  async a11yAudit(
    options: { max_findings?: number; frame_id?: string } = {},
  ): Promise<A11yAuditResult> {
    return jsonOf(await this.call("browser_a11y_audit", options));
  }

  // ----- Visual -----

  /** Capture a screenshot as raw bytes. */
  async screenshot(options: ScreenshotOptions = {}): Promise<Screenshot> {
    return imageOf(await this.call("browser_screenshot", options));
  }

  /**
   * Capture the viewport as a named visual baseline for this
   * session's owner (INTERACT; overwrites the same name).
   */
  async captureBaseline(name: string): Promise<BaselineMeta> {
    return jsonOf(await this.call("browser_capture_baseline", { name }));
  }

  /**
   * Pixel-diff the current viewport against a named baseline.
   * Mask selectors exclude dynamic regions; max_diff_ratio sets
   * the pass bound reported as `passed`.
   */
  async visualDiff(name: string, options: VisualDiffOptions = {}): Promise<VisualDiffResult> {
    return jsonOf(await this.call("browser_visual_diff", { name, ...options }));
  }

  /** Alias for full-page capture. */
  async fullPageScreenshot(options: Omit<ScreenshotOptions, "full_page"> = {}): Promise<Screenshot> {
    return this.screenshot({ ...options, full_page: true });
  }

  /** Capture one element's bounding box by locator. */
  async elementScreenshot(
    locator: Locator,
    options: Omit<ScreenshotOptions, "locator" | "full_page"> = {},
  ): Promise<Screenshot> {
    return this.screenshot({ ...options, locator });
  }

  /** Render the page to PDF (headless modes only) as raw bytes. */
  async pdf(options: PdfOptions = {}): Promise<Pdf> {
    const r = jsonOf<{ mime_type: string; bytes: number; data: string }>(
      await this.call("browser_pdf", options),
    );
    return { data: Buffer.from(r.data, "base64"), mimeType: r.mime_type };
  }

  /**
   * Evaluate a JavaScript expression in the page (ADMIN permission:
   * arbitrary JS is full page control). Expression/result bounded.
   */
  async evaluate(expression: string): Promise<unknown> {
    const r = jsonOf<{ value: unknown }>(
      await this.call("browser_evaluate", { expression }),
    );
    return r.value;
  }

  // ----- Network -----

  async networkLogs(options: { clear?: boolean } = {}): Promise<NetworkEvent[]> {
    return jsonOf(await this.call("browser_get_network_logs", options));
  }

  /**
   * Console messages from the bounded ring (500 entries).
   * Filter by level, page with since_seq, clear after reading.
   */
  async consoleLogs(
    options: {
      level?: "log" | "info" | "warning" | "error" | "debug";
      limit?: number;
      since_seq?: number;
      clear?: boolean;
    } = {},
  ): Promise<ConsoleLogsResult> {
    return jsonOf(await this.call("browser_get_console_logs", options));
  }

  /** Write text to the page clipboard (INTERACT, max 256KiB; never logged). */
  async clipboardWrite(text: string): Promise<ClipboardWriteResult> {
    return jsonOf(await this.call("browser_clipboard_write", { text }));
  }

  /** Read the page clipboard (ADMIN: may hold copied secrets; never logged). */
  async clipboardRead(): Promise<ClipboardReadResult> {
    return jsonOf(await this.call("browser_clipboard_read"));
  }

  /**
   * Add a request routing rule (anchored URL glob, first match
   * wins). Fulfill/abort answer locally; continue is still
   * SSRF-policy-checked. Returns the stored rule (body not echoed).
   */
  async addRouteRule(rule: RouteRuleInput): Promise<RouteRule> {
    const r = jsonOf<{ rule: RouteRule }>(await this.call("browser_add_route_rule", rule));
    return r.rule;
  }

  /**
   * Import a HAR recording as exact-URL fulfill route rules (GET
   * entries only; sensitive headers dropped, bodies never echoed).
   * Unmatched requests fall back to the network unless
   * `notFound: "abort"`.
   */
  async importHar(har: unknown, options: HarImportOptions = {}): Promise<HarImportResult> {
    return jsonOf(
      await this.call("browser_import_har", {
        har,
        ...(options.urlPattern !== undefined ? { url_pattern: options.urlPattern } : {}),
        ...(options.notFound !== undefined ? { not_found: options.notFound } : {}),
      }),
    );
  }

  async listRouteRules(): Promise<RouteRule[]> {
    const r = jsonOf<{ rules: RouteRule[] }>(await this.call("browser_list_route_rules"));
    return r.rules;
  }

  /** Clear all route rules, or one by id. */
  async clearRouteRules(ruleId?: number): Promise<ClearRouteRulesResult> {
    return jsonOf(
      await this.call("browser_clear_route_rules", ruleId !== undefined ? { rule_id: ruleId } : {}),
    );
  }

  /**
   * Enable/disable opt-in response-body capture (off by default,
   * NETWORK permission). Captured bodies (text/JSON/XML only,
   * per-body cap default 64KiB / hard cap 256KiB, 4MiB total per
   * page) appear on networkLogs() events and in HAR content.text.
   * Bodies can contain secrets the page received.
   */
  async setBodyCapture(enabled: boolean, maxBodyBytes?: number): Promise<BodyCaptureState> {
    return jsonOf(
      await this.call("browser_set_body_capture", {
        enabled,
        ...(maxBodyBytes !== undefined ? { max_body_bytes: maxBodyBytes } : {}),
      }),
    );
  }

  /** Captured page errors (uncaught exceptions + Log errors, redacted). */
  async pageErrors(options: { clear?: boolean } = {}): Promise<PageErrorsResult> {
    return jsonOf(await this.call("browser_get_page_errors", options));
  }

  /**
   * Export recorded actions as a replayable step list plus generated
   * TypeScript/Python SDK code. Sensitive values are placeholders,
   * never values; supply them as replay substitutions. NETWORK
   * permission, like the trace bundle.
   */
  async exportRecording(): Promise<RecordingExport> {
    return jsonOf(await this.call("browser_export_recording"));
  }

  /**
   * Replay a recorded step list against this session. Steps are
   * validated before anything runs; evaluate steps are rejected.
   * A replay containing upload_files also requires DOWNLOAD.
   */
  async replay(steps: RecordedStep[], options: ReplayOptions = {}): Promise<ReplayReport> {
    return jsonOf(await this.call("browser_replay", { steps, ...options }));
  }

  /**
   * Timed JPEG frame bundle from the screencast (relative at_ms
   * timestamps + manifest). Not an encoded video container; frames
   * arrive on visual change, so a static page yields few.
   */
  async captureFrames(options: CaptureFramesOptions = {}): Promise<FrameBundle> {
    return jsonOf(await this.call("browser_capture_frames", options));
  }

  /** Compact page; pass `since` (a previous snapshot_id) for a diff. */
  async compactPage(options: { since?: number; max_elements?: number; format?: "json" | "markdown"; frame_id?: string } = {}): Promise<unknown> {
    const blocks = await this.call("browser_get_compact_page", options);
    return options.format === "markdown" ? textOf(blocks) : jsonOf(blocks);
  }

  /**
   * Checkpoint this session for resume after a server restart
   * (ADMIN session). Captures tabs, cookies/localStorage, emulation,
   * dialog/popup policy and route rules; typed text, permission
   * grants, body capture and fulfill bodies are never persisted.
   */
  async checkpoint(options: CheckpointOptions = {}): Promise<CheckpointMeta> {
    return jsonOf(await this.call("browser_checkpoint_session", { ...options }));
  }

  /** Save auth state under a named profile for this session's owner. */
  async saveProfile(name: string): Promise<string> {
    return textOf(await this.call("browser_save_profile", { name }));
  }

  /** Network activity as HAR 1.2 JSON (redacted). */
  async har(): Promise<unknown> {
    return jsonOf(await this.call("browser_get_har"));
  }

  /** Debugging bundle: trace, compact page, HAR, console, screenshot. */
  async trace(): Promise<unknown> {
    return jsonOf(await this.call("browser_get_trace"));
  }

  // ----- Status -----

  async status(): Promise<SessionInfo> {
    return jsonOf(await this.call("browser_get_status"));
  }

  /** Per-session usage counters and quota (counts/bytes only). */
  async usage(): Promise<SessionUsage> {
    return jsonOf(await this.call("browser_get_usage"));
  }

  /** Close this session's browser. */
  async close(): Promise<void> {
    if (this.closed) return;
    await this.call("browser_close");
    this.closed = true;
  }
}
