//! The TCP server: HTTP/1.1 requests plus a WebSocket event stream.
//!
//! One thread per connection over one shared [`Api`]; the browser manager's
//! per-session locks provide the concurrency, so requests against different
//! sessions run in parallel. This keeps the dependency graph empty of async
//! runtimes, matching the rest of the engine.

use crate::http::Request;
use crate::router::Api;
use crate::ws;
use jx_core::{ErrorKind, JxResult};
use jx_session::browser::Browser;
use serde_json::json;
use std::io::BufReader;
use std::net::{SocketAddr, TcpListener, TcpStream};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::Duration;

/// Process-wide shutdown flag, set from a signal handler.
static SHUTDOWN: AtomicBool = AtomicBool::new(false);

/// Ask any running server (and the CLI's launch loop) to stop.
///
/// Safe to call from a signal handler: it only stores an atomic.
pub fn request_shutdown() {
    SHUTDOWN.store(true, Ordering::Relaxed);
}

/// Whether a shutdown has been requested.
pub fn shutdown_requested() -> bool {
    SHUTDOWN.load(Ordering::Relaxed)
}

/// Where to listen and how to authenticate.
#[derive(Debug, Clone)]
pub struct ServerConfig {
    pub addr: SocketAddr,
    /// Required bearer token; `None` disables auth (loopback development).
    pub token: Option<String>,
    /// When set and flipped to `true`, the accept loop stops after the next
    /// connection. Lets embedders and tests shut the service down cleanly so
    /// the browser process is reaped.
    pub shutdown: Option<Arc<AtomicBool>>,
    /// Expose the Browserless-compatible raw CDP endpoints. Off unless
    /// the operator opted in via config (raw CDP = full session
    /// control, SSRF interception disabled while attached).
    pub cdp_endpoint_enabled: bool,
    /// Scoped per-agent tokens from config (multi-tenancy). Applied
    /// to the browser's live auth state at startup when the caller
    /// has not already installed one via `Browser::set_live_auth`
    /// (the MCP viewer shares the Browser, so it installs first).
    pub api_tokens: Vec<jx_core::ApiTokenConfig>,
    /// Full startup config for hardening state (rate limits, audit,
    /// trusted proxies). `None` = defaults + `api_tokens` above.
    pub config: Option<jx_core::BrowserConfig>,
    /// Config file reload reads from (`JX_BROWSER_CONFIG` path).
    pub config_path: Option<std::path::PathBuf>,
}

/// Serve forever on the configured address.
pub fn serve(browser: Browser, cfg: ServerConfig) -> JxResult<()> {
    let listener = TcpListener::bind(cfg.addr)
        .map_err(|e| jx_core::JxError::io(format!("bind {}: {e}", cfg.addr)))?;
    let local = listener
        .local_addr()
        .map_err(|e| jx_core::JxError::io(format!("local_addr: {e}")))?;
    eprintln!(
        "jx-api listening on http://{local} (auth: {})",
        if cfg.token.is_some() {
            "bearer token"
        } else {
            "none"
        }
    );
    serve_on(browser, listener, cfg)
}

/// Hard cap on simultaneous connections (one thread each). Beyond it,
/// new connections get an immediate 503 instead of unbounded threads.
const MAX_CONNECTIONS: usize = 128;
/// How long shutdown waits for in-flight HTTP requests to finish.
const DRAIN_TIMEOUT: Duration = Duration::from_secs(10);

/// Serve on an already-bound listener. Split out so tests can use port 0.
pub fn serve_on(mut browser: Browser, listener: TcpListener, cfg: ServerConfig) -> JxResult<()> {
    // Install hardening state unless the caller already did (MCP
    // viewer: the same Browser is shared with the MCP tools, whose
    // reload/audit tools must see the same live state).
    if !browser.live_auth().is_installed() {
        let mut full = cfg.config.clone().unwrap_or_default();
        if full.api_tokens.is_empty() {
            full.api_tokens = cfg.api_tokens.clone();
        }
        browser.set_live_auth(&full, cfg.config_path.clone());
    }
    let api = Arc::new(Api::new(browser, cfg.token, cfg.cdp_endpoint_enabled));
    let active = Arc::new(AtomicUsize::new(0));
    // Non-blocking accept so a shutdown request (signal or flag) is noticed
    // promptly instead of waiting for the next connection.
    listener
        .set_nonblocking(true)
        .map_err(|e| jx_core::JxError::io(format!("set nonblocking: {e}")))?;
    loop {
        if shutdown_requested()
            || cfg
                .shutdown
                .as_ref()
                .is_some_and(|s| s.load(Ordering::Relaxed))
        {
            break;
        }
        match listener.accept() {
            Ok((stream, _)) => {
                // Accepted sockets inherit non-blocking on some platforms.
                let _ = stream.set_nonblocking(false);
                if active.load(Ordering::Relaxed) >= MAX_CONNECTIONS {
                    let mut stream = stream;
                    let _ = crate::http::Response::error(
                        503,
                        "resource_exhausted",
                        "too many connections",
                    )
                    .write(&mut stream, false, false);
                    continue;
                }
                active.fetch_add(1, Ordering::Relaxed);
                let api = Arc::clone(&api);
                let active = Arc::clone(&active);
                std::thread::spawn(move || {
                    // Decrement even on panic: the drain wait depends on it.
                    struct Guard(Arc<AtomicUsize>);
                    impl Drop for Guard {
                        fn drop(&mut self) {
                            self.0.fetch_sub(1, Ordering::Relaxed);
                        }
                    }
                    let _guard = Guard(active);
                    if let Err(e) = handle_conn(stream, api) {
                        jx_core::log::debug("jx-api", &format!("connection closed: {e}"));
                    }
                });
            }
            Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                std::thread::sleep(Duration::from_millis(25));
            }
            Err(e) => {
                jx_core::log::warn("jx-api", &format!("accept error: {e}"));
                std::thread::sleep(Duration::from_millis(25));
            }
        }
    }
    // Graceful drain: stop accepting (done), give in-flight requests a
    // bounded window to finish, then reap the browser explicitly —
    // lingering keep-alive threads may still hold a reference, so relying
    // on Drop would leak Chromium at process exit.
    let drain_deadline = std::time::Instant::now() + DRAIN_TIMEOUT;
    while active.load(Ordering::Relaxed) > 0 && std::time::Instant::now() < drain_deadline {
        std::thread::sleep(Duration::from_millis(25));
    }
    if active.load(Ordering::Relaxed) > 0 {
        jx_core::log::warn(
            "jx-api",
            &format!(
                "shutdown drain timed out with {} connection(s) still open",
                active.load(Ordering::Relaxed)
            ),
        );
    }
    api.shutdown();
    jx_core::log::info("jx-api", "shutdown complete");
    Ok(())
}

fn handle_conn(stream: TcpStream, api: Arc<Api>) -> JxResult<()> {
    stream
        .set_read_timeout(Some(Duration::from_secs(30)))
        .map_err(|e| jx_core::JxError::io(format!("set timeout: {e}")))?;
    // A client that never reads must not pin the thread + response buffer.
    stream
        .set_write_timeout(Some(Duration::from_secs(30)))
        .map_err(|e| jx_core::JxError::io(format!("set timeout: {e}")))?;
    let mut reader = BufReader::new(
        stream
            .try_clone()
            .map_err(|e| jx_core::JxError::io(format!("clone stream: {e}")))?,
    );
    let mut writer = stream;

    loop {
        let Some(mut req) = Request::read(&mut reader)? else {
            return Ok(());
        };
        req.remote = writer.peer_addr().ok();
        if req.is_websocket_upgrade() {
            let path = req.path.trim_end_matches('/');
            if path == "/v1/events" {
                return handle_events_socket(req, reader, writer, api);
            }
            if let Some(session_id) = screencast_session_id(path) {
                return handle_screencast_socket(req, reader, writer, api, session_id);
            }
            if path == "/cdp" {
                return handle_cdp_socket(req, reader, writer, api, None);
            }
            if let Some(session_id) = cdp_session_id(path) {
                return handle_cdp_socket(req, reader, writer, api, Some(session_id));
            }
        }
        let keep_alive = req.keep_alive();
        let head_only = req.method == "HEAD";
        // Static assets are served without the browser lock.
        if let Some(resp) = crate::router::static_response(&req) {
            resp.write(&mut writer, keep_alive, head_only)
                .map_err(|e| jx_core::JxError::io(format!("write response: {e}")))?;
            if !keep_alive {
                return Ok(());
            }
            continue;
        }
        let resp = api.handle(&req);
        resp.write(&mut writer, keep_alive, head_only)
            .map_err(|e| jx_core::JxError::io(format!("write response: {e}")))?;
        if !keep_alive {
            return Ok(());
        }
    }
}

/// Extract the session id from `/v1/sessions/{id}/screencast`.
fn screencast_session_id(path: &str) -> Option<String> {
    let rest = path.strip_prefix("/v1/sessions/")?;
    let (id, tail) = rest.split_once('/')?;
    if tail == "screencast" && !id.is_empty() {
        Some(id.to_string())
    } else {
        None
    }
}

/// Upgrade, then stream JPEG frames from the page until the client leaves.
///
/// Each binary frame is one image. A JSON text frame marks the start.
fn handle_screencast_socket(
    req: Request,
    mut reader: BufReader<TcpStream>,
    mut writer: TcpStream,
    api: Arc<Api>,
    session_id: String,
) -> JxResult<()> {
    let mut gate = api.gate_ws(&req, "screencast");
    if let Some(resp) = gate.early.take() {
        api.audit_ws(&req, &gate, resp.status);
        let _ = resp.write(&mut writer, false, false);
        return Ok(());
    }
    let human = gate
        .principal_obj
        .as_ref()
        .is_some_and(crate::router::Api::principal_is_human);
    api.audit_ws(&req, &gate, 101);
    let resp = match ws::upgrade_response(&req) {
        Ok(resp) => resp,
        Err(e) => {
            let _ = crate::http::Response::from_jx(&e).write(&mut writer, false, false);
            return Ok(());
        }
    };
    ws::write_upgrade(&mut writer, &resp)
        .map_err(|e| jx_core::JxError::io(format!("write upgrade: {e}")))?;

    let agent = req.header("x-agent").unwrap_or("api-client").to_string();
    writer
        .set_read_timeout(Some(Duration::from_millis(5)))
        .map_err(|e| jx_core::JxError::io(format!("set timeout: {e}")))?;

    // Start the stream; report a failure as a text frame and close.
    {
        if let Err(e) = api.start_screencast(&session_id, &agent, human, "jpeg", 60, 1280, 800) {
            let _ = ws::write_text(
                &mut writer,
                &json!({ "event": "error", "message": e.to_string() }).to_string(),
            );
            let _ = ws::write_close(&mut writer);
            return Ok(());
        }
    }
    ws::write_text(
        &mut writer,
        &json!({ "event": "screencast.started", "format": "jpeg", "session_id": session_id })
            .to_string(),
    )?;

    let mut frame_buf: Vec<u8> = Vec::new();
    let result = (|| -> JxResult<()> {
        loop {
            // Stop promptly when the client sends a close frame.
            match ws::read_client_frame(&mut reader, &mut frame_buf) {
                Ok(Some(frame)) if frame.opcode == 0x8 => return Ok(()),
                Ok(Some(_)) => {}
                Ok(None) => return Ok(()),
                Err(e) if e.kind == ErrorKind::Timeout => {}
                Err(_) => return Ok(()),
            }

            let frame = api
                .next_screencast_frame(&session_id, &agent, human, Duration::from_millis(150))
                .unwrap_or(None);
            if let Some(frame) = frame {
                let bytes = jx_session::page::base64_decode(&frame.data)?;
                ws::write_binary(&mut writer, &bytes)?;
            }
        }
    })();

    let _ = api.stop_screencast(&session_id, &agent, human);
    let _ = ws::write_close(&mut writer);
    result
}
fn handle_events_socket(
    req: Request,
    mut reader: BufReader<TcpStream>,
    mut writer: TcpStream,
    api: Arc<Api>,
) -> JxResult<()> {
    // Gate (auth + rate limits) before the upgrade; report failures
    // as normal HTTP errors.
    {
        let mut gate = api.gate_ws(&req, "events");
        if let Some(resp) = gate.early.take() {
            api.audit_ws(&req, &gate, resp.status);
            let _ = resp.write(&mut writer, false, false);
            return Ok(());
        }
        api.audit_ws(&req, &gate, 101);
    }
    let resp = match ws::upgrade_response(&req) {
        Ok(resp) => resp,
        Err(e) => {
            let _ = crate::http::Response::from_jx(&e).write(&mut writer, false, false);
            return Ok(());
        }
    };
    ws::write_upgrade(&mut writer, &resp)
        .map_err(|e| jx_core::JxError::io(format!("write upgrade: {e}")))?;

    let rx = api.events().subscribe();
    writer
        .set_read_timeout(Some(Duration::from_millis(250)))
        .map_err(|e| jx_core::JxError::io(format!("set timeout: {e}")))?;

    ws::write_text(
        &mut writer,
        &json!({"event": "hello", "api": crate::router::API_VERSION}).to_string(),
    )?;

    let mut frame_buf: Vec<u8> = Vec::new();
    loop {
        // Flush any queued events.
        while let Ok(event) = rx.try_recv() {
            ws::write_text(&mut writer, &event.to_string())?;
        }
        // Handle inbound control frames (read timeout drives the loop).
        match ws::read_client_frame(&mut reader, &mut frame_buf) {
            Ok(Some(frame)) => match frame.opcode {
                0x8 => {
                    let _ = ws::write_close(&mut writer);
                    return Ok(());
                }
                0x9 => {
                    // Ping: answer with a pong frame.
                    let pong = ws::encode_server_frame(0xA, &frame.payload);
                    use std::io::Write;
                    let _ = writer.write_all(&pong).and_then(|_| writer.flush());
                }
                _ => {}
            },
            Ok(None) => return Ok(()),
            Err(e) if e.kind == ErrorKind::Timeout => continue,
            Err(e) => return Err(e),
        }
    }
}

/// Extract the session id from `/v1/sessions/{id}/cdp`.
fn cdp_session_id(path: &str) -> Option<String> {
    let rest = path.strip_prefix("/v1/sessions/")?;
    let (id, tail) = rest.split_once('/')?;
    if tail == "cdp" && !id.is_empty() {
        Some(id.to_string())
    } else {
        None
    }
}

/// Largest CDP message proxied in either direction. Screenshots and
/// large DOM/evaluate results run to megabytes; 64 MiB matches the
/// frame cap on the Chromium side.
const MAX_CDP_MESSAGE: usize = 64 * 1024 * 1024;

/// Browserless-compatible raw CDP proxy.
///
/// `GET /cdp` (WebSocket) launches a fresh session and closes it on
/// disconnect; `GET /v1/sessions/{id}/cdp` attaches to a managed
/// session. Messages are proxied verbatim to Chromium's browser-level
/// DevTools endpoint, so Puppeteer `connect({ browserWSEndpoint })`
/// and Playwright `connectOverCDP` work unchanged.
///
/// Raw CDP is full control of the session and Fetch SSRF interception
/// is disabled while attached (see `Page::set_fetch_interception`), so
/// the endpoint exists only when the operator enabled it in config,
/// and always behind the API credential.
fn handle_cdp_socket(
    req: Request,
    mut reader: BufReader<TcpStream>,
    mut writer: TcpStream,
    api: Arc<Api>,
    session_id: Option<String>,
) -> JxResult<()> {
    {
        let mut gate = api.gate_ws(&req, "cdp");
        if let Some(resp) = gate.early.take() {
            api.audit_ws(&req, &gate, resp.status);
            let _ = resp.write(&mut writer, false, false);
            return Ok(());
        }
        api.audit_ws(&req, &gate, 101);
    }
    let agent = req.header("x-agent").unwrap_or("cdp-client").to_string();
    let attach = match &session_id {
        None => api.cdp_new(&agent),
        Some(id) => api.cdp_attach(id, req.header("x-agent")),
    };
    let attach = match attach {
        Ok(a) => a,
        Err(e) => {
            let _ = crate::http::Response::from_jx(&e).write(&mut writer, false, false);
            return Ok(());
        }
    };
    let resp = match ws::upgrade_response(&req) {
        Ok(resp) => resp,
        Err(e) => {
            api.cdp_detach(&attach);
            let _ = crate::http::Response::from_jx(&e).write(&mut writer, false, false);
            return Ok(());
        }
    };
    if let Err(e) = ws::write_upgrade(&mut writer, &resp) {
        api.cdp_detach(&attach);
        return Err(jx_core::JxError::io(format!("write upgrade: {e}")));
    }
    jx_core::log::info(
        "jx-api",
        &format!(
            "CDP client attached to session {} ({})",
            attach.session_id,
            if attach.close_on_disconnect {
                "ephemeral"
            } else {
                "managed"
            }
        ),
    );

    let result = proxy_cdp(&mut reader, writer, &api, &attach);
    api.cdp_detach(&attach);
    jx_core::log::info(
        "jx-api",
        &format!("CDP client detached from session {}", attach.session_id),
    );
    result
}

fn proxy_cdp(
    reader: &mut BufReader<TcpStream>,
    writer: TcpStream,
    api: &Arc<Api>,
    attach: &crate::router::CdpAttach,
) -> JxResult<()> {
    use std::io::Write as _;
    use std::sync::mpsc;

    let mut upstream =
        jx_cdp::ws::WebSocket::connect(attach.addr, &attach.path, Duration::from_secs(5))?;
    upstream.set_read_timeout(Some(Duration::from_millis(5)))?;

    // One upstream thread owns the Chromium socket (reads and writes),
    // so frames can never interleave; the client loop feeds it through
    // a channel. Client-bound writes share a mutex with the pongs and
    // synthetic errors the client loop writes itself.
    let client_writer = Arc::new(std::sync::Mutex::new(writer));
    let (to_upstream, from_client) = mpsc::channel::<String>();
    let upstream_writer = Arc::clone(&client_writer);
    let upstream_thread = std::thread::spawn(move || {
        loop {
            match from_client.try_recv() {
                Ok(msg) => {
                    if upstream.send_text(&msg).is_err() {
                        break;
                    }
                    continue;
                }
                Err(mpsc::TryRecvError::Disconnected) => break,
                Err(mpsc::TryRecvError::Empty) => {}
            }
            match upstream.read_text() {
                Ok(Some(msg)) => {
                    let mut w = upstream_writer.lock().unwrap_or_else(|e| e.into_inner());
                    if ws::write_text(&mut *w, &msg).is_err() {
                        break;
                    }
                }
                Ok(None) => break,
                Err(e) if e.kind == ErrorKind::Timeout => {}
                Err(_) => break,
            }
        }
        upstream.close();
        // Wake the client loop: Chromium is gone or the client left.
        if let Ok(w) = upstream_writer.lock() {
            let _ = w.shutdown(std::net::Shutdown::Both);
        }
    });

    // Poll with a timeout so a quiet-but-connected client still counts
    // as activity (no idle suspension mid-connection) and server
    // shutdown is noticed.
    reader
        .get_ref()
        .set_read_timeout(Some(Duration::from_secs(5)))
        .map_err(|e| jx_core::JxError::io(format!("set timeout: {e}")))?;

    let mut frame_buf: Vec<u8> = Vec::new();
    let mut fragment: Vec<u8> = Vec::new();
    let result = (|| -> JxResult<()> {
        loop {
            let frame = match ws::read_client_frame_capped(reader, &mut frame_buf, MAX_CDP_MESSAGE)
            {
                Ok(Some(frame)) => frame,
                Ok(None) => return Ok(()),
                Err(e) if e.kind == ErrorKind::Timeout => {
                    if shutdown_requested() {
                        return Ok(());
                    }
                    api.cdp_touch(&attach.session_id);
                    continue;
                }
                Err(_) => return Ok(()),
            };
            match frame.opcode {
                0x8 => return Ok(()), // close
                0x9 => {
                    // Ping -> pong with the same payload.
                    let pong = ws::encode_server_frame(0xA, &frame.payload);
                    let mut w = client_writer.lock().unwrap_or_else(|e| e.into_inner());
                    let _ = w.write_all(&pong).and_then(|_| w.flush());
                }
                0xA => {} // pong
                0x0..=0x2 => {
                    fragment.extend_from_slice(&frame.payload);
                    if fragment.len() > MAX_CDP_MESSAGE {
                        return Ok(());
                    }
                    if !frame.fin {
                        continue;
                    }
                    let message = String::from_utf8_lossy(&fragment).into_owned();
                    fragment.clear();
                    // On a managed session, Browser.close would kill a
                    // browser other callers may still be using; the
                    // session lifecycle belongs to the REST API there.
                    // Ephemeral sessions may close their browser, as
                    // Browserless clients expect.
                    if !attach.close_on_disconnect {
                        if let Ok(v) = serde_json::from_str::<serde_json::Value>(&message) {
                            if v.get("method").and_then(|m| m.as_str()) == Some("Browser.close") {
                                let reply = json!({
                                    "id": v.get("id").cloned().unwrap_or(json!(0)),
                                    "error": {
                                        "code": -32000,
                                        "message": "Browser.close is disabled on a managed session; DELETE /v1/sessions/{id} instead"
                                    }
                                });
                                let mut w = client_writer.lock().unwrap_or_else(|e| e.into_inner());
                                let _ = ws::write_text(&mut *w, &reply.to_string());
                                continue;
                            }
                        }
                    }
                    if to_upstream.send(message).is_err() {
                        return Ok(());
                    }
                }
                _ => return Ok(()),
            }
        }
    })();

    drop(to_upstream);
    if let Ok(w) = client_writer.lock() {
        let _ = ws::write_close(&mut &*w);
        let _ = w.shutdown(std::net::Shutdown::Both);
    }
    let _ = upstream_thread.join();
    result
}
