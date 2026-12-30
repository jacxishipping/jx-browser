//! MCP server over stdio: newline-delimited JSON-RPC 2.0.
//!
//! The tool catalog and dispatch live in `jx-mcp`, shared with the
//! remote Streamable HTTP transport (`POST /mcp` in jx-api); this
//! module is only the stdio framing, worker pool and the optional
//! REST/viewer surface sharing the same sessions. The stdio caller
//! is the local operator (full trust boundary, like a shell).

use jx_core::JxResult;
use jx_session::browser::Browser;
use serde_json::{json, Value};
use std::io::{BufRead, Write};
use std::time::Duration;

/// streaming an unbounded line must not grow server memory without limit.
const MAX_MESSAGE_BYTES: usize = 8 * 1024 * 1024;
/// Concurrent tool-call workers. Beyond this the reader applies
/// backpressure (the client's pipe fills) instead of spawning threads.
const MAX_WORKERS: usize = 32;

enum StdinEvent {
    Line(String),
    /// Oversized or non-UTF-8 input: report a parse error, keep serving.
    BadInput(String),
    Eof,
}

/// Read stdin lines with a hard cap on a dedicated thread, so the main
/// loop can also watch the shutdown flag (SIGINT/SIGTERM) instead of
/// blocking forever in a read while Chromium children orphan.
fn spawn_stdin_reader() -> std::sync::mpsc::Receiver<StdinEvent> {
    let (tx, rx) = std::sync::mpsc::sync_channel::<StdinEvent>(64);
    std::thread::spawn(move || {
        let stdin = std::io::stdin();
        // StdinLock is already buffered (clippy::bufreader_stdin).
        let mut reader = stdin.lock();
        loop {
            let mut buf: Vec<u8> = Vec::new();
            let mut oversized = false;
            loop {
                match reader.fill_buf() {
                    Ok([]) => {
                        // EOF: deliver a trailing partial line, then stop.
                        if !buf.is_empty() && !oversized {
                            let _ = tx.send(match String::from_utf8(buf) {
                                Ok(line) => StdinEvent::Line(line),
                                Err(_) => StdinEvent::BadInput("input is not UTF-8".into()),
                            });
                        }
                        let _ = tx.send(StdinEvent::Eof);
                        return;
                    }
                    Ok(available) => {
                        let (chunk, consumed, done) =
                            match available.iter().position(|&b| b == b'\n') {
                                Some(i) => (&available[..=i], i + 1, true),
                                None => (available, available.len(), false),
                            };
                        if !oversized {
                            if buf.len() + chunk.len() > MAX_MESSAGE_BYTES {
                                oversized = true;
                                buf.clear();
                                buf.shrink_to_fit();
                            } else {
                                buf.extend_from_slice(chunk);
                            }
                        }
                        reader.consume(consumed);
                        if done {
                            break;
                        }
                    }
                    Err(e) => {
                        let _ = tx.send(StdinEvent::BadInput(format!("stdin read: {e}")));
                        let _ = tx.send(StdinEvent::Eof);
                        return;
                    }
                }
            }
            let event = if oversized {
                StdinEvent::BadInput(format!("message exceeds {MAX_MESSAGE_BYTES} bytes"))
            } else {
                match String::from_utf8(buf) {
                    Ok(line) => StdinEvent::Line(line),
                    Err(_) => StdinEvent::BadInput("input is not UTF-8".into()),
                }
            };
            if tx.send(event).is_err() {
                return;
            }
        }
    });
    rx
}

/// Counting semaphore for worker backpressure.
struct Semaphore {
    state: std::sync::Mutex<usize>,
    freed: std::sync::Condvar,
    max: usize,
}

impl Semaphore {
    fn acquire(&self) {
        let mut n = self.state.lock().unwrap_or_else(|e| e.into_inner());
        while *n >= self.max {
            n = self.freed.wait(n).unwrap_or_else(|e| e.into_inner());
        }
        *n += 1;
    }
    fn release(&self) {
        let mut n = self.state.lock().unwrap_or_else(|e| e.into_inner());
        *n = n.saturating_sub(1);
        self.freed.notify_one();
    }
}

/// Serve MCP over stdin/stdout until EOF or a shutdown signal.
///
/// Each message is handled on its own thread (bounded by
/// [`MAX_WORKERS`]): tool calls against different sessions (and session
/// launches, which spend ~100-300 ms spawning Chromium) proceed in
/// parallel instead of queueing behind one another. Calls against the
/// same session still serialize on that session's lock. Replies are
/// matched to requests by JSON-RPC id, so they may be written out of
/// order; clients must not pipeline dependent calls on one session
/// without awaiting each reply.
///
/// stdout carries protocol only; diagnostics go to stderr via the logger.
/// Opt-in REST/viewer surface inside the MCP process, sharing the
/// same sessions: without it a human has no way to reach an
/// MCP-launched session for takeover (the viewer lives in `serve`).
pub struct ViewerConfig {
    pub addr: std::net::SocketAddr,
    pub token: Option<String>,
    pub api_tokens: Vec<jx_core::ApiTokenConfig>,
    pub cdp_endpoint_enabled: bool,
    pub config: Option<jx_core::BrowserConfig>,
    pub config_path: Option<std::path::PathBuf>,
}

/// Build the default MCP browser from the effective configuration, the same
/// way `serve` does: `$JX_BROWSER_CONFIG`, then `./jx-browser.json`, then
/// defaults. The network policy in that config (including
/// `allow_private_urls`) therefore applies to MCP sessions too.
fn default_browser() -> JxResult<Browser> {
    crate::make_browser(&crate::load_config()?)
}

pub fn serve_stdio(viewer: Option<ViewerConfig>) -> JxResult<()> {
    let browser = std::sync::Arc::new(default_browser()?);
    let viewer_shutdown = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
    if let Some(viewer) = viewer {
        // Bind before serving MCP so a bad address fails fast, not
        // after the agent has launched sessions expecting a viewer.
        let listener = std::net::TcpListener::bind(viewer.addr)
            .map_err(|e| jx_core::JxError::io(format!("bind viewer {}: {e}", viewer.addr)))?;
        let shared = (*browser).clone();
        let shutdown = std::sync::Arc::clone(&viewer_shutdown);
        jx_core::log::info(
            "jx-mcp",
            &format!("viewer/REST sharing MCP sessions on http://{}", viewer.addr),
        );
        std::thread::spawn(move || {
            let cfg = jx_api::ServerConfig {
                addr: viewer.addr,
                token: viewer.token,
                shutdown: Some(shutdown),
                cdp_endpoint_enabled: viewer.cdp_endpoint_enabled,
                api_tokens: viewer.api_tokens,
                config: viewer.config,
                config_path: viewer.config_path,
            };
            if let Err(e) = jx_api::serve_on(shared, listener, cfg) {
                jx_core::log::error("jx-mcp", &format!("viewer server ended: {e}"));
            }
        });
    }
    let stdout = std::sync::Arc::new(std::sync::Mutex::new(std::io::stdout()));
    let semaphore = std::sync::Arc::new(Semaphore {
        state: std::sync::Mutex::new(0),
        freed: std::sync::Condvar::new(),
        max: MAX_WORKERS,
    });
    jx_core::log::info("jx-mcp", "serving MCP over stdio");
    let rx = spawn_stdin_reader();
    let mut workers = Vec::new();
    let write_line = |stdout: &std::sync::Mutex<std::io::Stdout>, value: &Value| {
        let mut out = stdout.lock().unwrap_or_else(|e| e.into_inner());
        let _ = writeln!(out, "{value}");
        let _ = out.flush();
    };
    'serve: loop {
        if jx_api::shutdown_requested() {
            jx_core::log::info("jx-mcp", "shutdown signal received");
            break;
        }
        let event = match rx.recv_timeout(Duration::from_millis(100)) {
            Ok(event) => event,
            Err(std::sync::mpsc::RecvTimeoutError::Timeout) => continue,
            Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => break,
        };
        let line = match event {
            StdinEvent::Eof => break 'serve,
            StdinEvent::BadInput(message) => {
                write_line(
                    &stdout,
                    &json!({ "jsonrpc": "2.0", "id": Value::Null,
                             "error": { "code": -32700, "message": message } }),
                );
                continue;
            }
            StdinEvent::Line(line) => line,
        };
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        let msg: Value = match serde_json::from_str(trimmed) {
            Ok(v) => v,
            Err(e) => {
                write_line(
                    &stdout,
                    &json!({ "jsonrpc": "2.0", "id": Value::Null,
                             "error": { "code": -32700, "message": format!("parse error: {e}") } }),
                );
                continue;
            }
        };
        semaphore.acquire();
        let browser = std::sync::Arc::clone(&browser);
        let stdout = std::sync::Arc::clone(&stdout);
        let semaphore = std::sync::Arc::clone(&semaphore);
        workers.push(std::thread::spawn(move || {
            // A panicking tool call still owes the client a reply.
            let id = msg.get("id").cloned().unwrap_or(Value::Null);
            let reply = match std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                jx_mcp::handle_message(&browser, &jx_mcp::Caller::operator(), &msg)
            })) {
                Ok(reply) => reply,
                Err(_) => {
                    jx_core::log::error("jx-mcp", "panic handling MCP message");
                    Some(json!({ "jsonrpc": "2.0", "id": id,
                                 "error": { "code": -32603, "message": "internal error" } }))
                }
            };
            if let Some(reply) = reply {
                let mut out = stdout.lock().unwrap_or_else(|e| e.into_inner());
                let _ = writeln!(out, "{reply}");
                let _ = out.flush();
            }
            semaphore.release();
        }));
        // Reap finished workers so a long-lived server does not accumulate
        // join handles.
        workers.retain(|w| !w.is_finished());
    }
    for worker in workers {
        let _ = worker.join();
    }
    viewer_shutdown.store(true, std::sync::atomic::Ordering::Relaxed);
    browser.shutdown();
    jx_core::log::info("jx-mcp", "shutdown complete");
    Ok(())
}
