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
pub fn serve_on(browser: Browser, listener: TcpListener, cfg: ServerConfig) -> JxResult<()> {
    let api = Arc::new(Api::new(browser, cfg.token));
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
        let Some(req) = Request::read(&mut reader)? else {
            return Ok(());
        };
        if req.is_websocket_upgrade() {
            let path = req.path.trim_end_matches('/');
            if path == "/v1/events" {
                return handle_events_socket(req, reader, writer, api);
            }
            if let Some(session_id) = screencast_session_id(path) {
                return handle_screencast_socket(req, reader, writer, api, session_id);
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
    {
        if let Err(e) = api.authorize(&req) {
            let _ = crate::http::Response::from_jx(&e).write(&mut writer, false, false);
            return Ok(());
        }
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

    let agent = req.header("x-agent").unwrap_or("api-client").to_string();
    writer
        .set_read_timeout(Some(Duration::from_millis(5)))
        .map_err(|e| jx_core::JxError::io(format!("set timeout: {e}")))?;

    // Start the stream; report a failure as a text frame and close.
    {
        if let Err(e) = api.start_screencast(&session_id, &agent, "jpeg", 60, 1280, 800) {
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
                .next_screencast_frame(&session_id, &agent, Duration::from_millis(150))
                .unwrap_or(None);
            if let Some(frame) = frame {
                let bytes = jx_session::page::base64_decode(&frame.data)?;
                ws::write_binary(&mut writer, &bytes)?;
            }
        }
    })();

    let _ = api.stop_screencast(&session_id, &agent);
    let _ = ws::write_close(&mut writer);
    result
}
fn handle_events_socket(
    req: Request,
    mut reader: BufReader<TcpStream>,
    mut writer: TcpStream,
    api: Arc<Api>,
) -> JxResult<()> {
    // Authenticate before the upgrade; report failures as normal HTTP errors.
    {
        if let Err(e) = api.authorize(&req) {
            let _ = crate::http::Response::from_jx(&e).write(&mut writer, false, false);
            return Ok(());
        }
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
