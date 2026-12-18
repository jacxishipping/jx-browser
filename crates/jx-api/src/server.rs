//! The TCP server: HTTP/1.1 requests plus a WebSocket event stream.
//!
//! One thread per connection, one shared [`Api`] behind a mutex. This keeps the
//! dependency graph empty of async runtimes, matching the rest of the engine,
//! and is more than enough for a local agent-facing service.

use crate::http::Request;
use crate::router::Api;
use crate::ws;
use jx_core::{ErrorKind, JxResult};
use jx_session::browser::Browser;
use serde_json::json;
use std::io::BufReader;
use std::net::{SocketAddr, TcpListener, TcpStream};
use std::sync::{Arc, Mutex};
use std::time::Duration;

/// Where to listen and how to authenticate.
#[derive(Debug, Clone)]
pub struct ServerConfig {
    pub addr: SocketAddr,
    /// Required bearer token; `None` disables auth (loopback development).
    pub token: Option<String>,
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

/// Serve on an already-bound listener. Split out so tests can use port 0.
pub fn serve_on(browser: Browser, listener: TcpListener, cfg: ServerConfig) -> JxResult<()> {
    let api = Arc::new(Mutex::new(Api::new(browser, cfg.token)));
    for stream in listener.incoming() {
        match stream {
            Ok(stream) => {
                let api = Arc::clone(&api);
                std::thread::spawn(move || {
                    if let Err(e) = handle_conn(stream, api) {
                        eprintln!("jx-api: connection closed: {e}");
                    }
                });
            }
            Err(e) => eprintln!("jx-api: accept error: {e}"),
        }
    }
    Ok(())
}

fn handle_conn(stream: TcpStream, api: Arc<Mutex<Api>>) -> JxResult<()> {
    stream
        .set_read_timeout(Some(Duration::from_secs(120)))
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
        if req.is_websocket_upgrade() && req.path.trim_end_matches('/') == "/v1/events" {
            return handle_events_socket(req, reader, writer, api);
        }
        let keep_alive = req.keep_alive();
        let head_only = req.method == "HEAD";
        let resp = {
            let mut api = api.lock().unwrap_or_else(|p| p.into_inner());
            api.handle(&req)
        };
        resp.write(&mut writer, keep_alive, head_only)
            .map_err(|e| jx_core::JxError::io(format!("write response: {e}")))?;
        if !keep_alive {
            return Ok(());
        }
    }
}

/// Upgrade to WebSocket and stream events until the peer disconnects.
fn handle_events_socket(
    req: Request,
    mut reader: BufReader<TcpStream>,
    mut writer: TcpStream,
    api: Arc<Mutex<Api>>,
) -> JxResult<()> {
    // Authenticate before the upgrade; report failures as normal HTTP errors.
    {
        let api = api.lock().unwrap_or_else(|p| p.into_inner());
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

    let rx = {
        let api = api.lock().unwrap_or_else(|p| p.into_inner());
        api.events().subscribe()
    };
    writer
        .set_read_timeout(Some(Duration::from_millis(250)))
        .map_err(|e| jx_core::JxError::io(format!("set timeout: {e}")))?;

    ws::write_text(
        &mut writer,
        &json!({"event": "hello", "api": crate::router::API_VERSION}).to_string(),
    )?;

    loop {
        // Flush any queued events.
        while let Ok(event) = rx.try_recv() {
            ws::write_text(&mut writer, &event.to_string())?;
        }
        // Handle inbound control frames (read timeout drives the loop).
        match ws::read_client_frame(&mut reader) {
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
