//! Tiny HTTP/1.1 client for Chromium's local DevTools endpoints.
//!
//! Chromium serves `/json/version` and `/json/list` on the remote debugging
//! port. This module only needs plain GET requests to a loopback address, so
//! it deliberately does not implement TLS, redirects or chunked bodies of any
//! practical size.

use jx_core::{ErrorKind, JxError, JxResult};
use serde::Deserialize;
use std::io::{Read, Write};
use std::net::{SocketAddr, TcpStream};
use std::time::Duration;

/// One target entry from `/json/list`.
#[derive(Debug, Clone, Deserialize)]
pub struct DevToolsTarget {
    #[serde(default)]
    pub id: String,
    #[serde(default)]
    pub title: String,
    #[serde(default)]
    pub url: String,
    #[serde(rename = "type", default)]
    pub target_type: String,
    #[serde(rename = "webSocketDebuggerUrl", default)]
    pub web_socket_debugger_url: Option<String>,
}

/// Result of `/json/version`.
#[derive(Debug, Clone, Deserialize)]
pub struct DevToolsVersion {
    #[serde(rename = "Browser", default)]
    pub browser: String,
    #[serde(rename = "Protocol-Version", default)]
    pub protocol_version: String,
    #[serde(rename = "User-Agent", default)]
    pub user_agent: String,
    #[serde(rename = "V8-Version", default)]
    pub v8_version: String,
    #[serde(rename = "WebKit-Version", default)]
    pub webkit_version: String,
    #[serde(rename = "webSocketDebuggerUrl", default)]
    pub web_socket_debugger_url: Option<String>,
}

fn http_get(addr: SocketAddr, path: &str, timeout: Duration) -> JxResult<String> {
    let mut stream = TcpStream::connect_timeout(&addr, timeout).map_err(|e| {
        JxError::new(
            ErrorKind::BrowserUnavailable,
            format!("connect {addr}: {e}"),
        )
    })?;
    stream.set_read_timeout(Some(timeout))?;
    stream.set_write_timeout(Some(timeout))?;
    let request =
        format!("GET {path} HTTP/1.1\r\nHost: {addr}\r\nAccept: application/json\r\nConnection: close\r\n\r\n");
    stream.write_all(request.as_bytes())?;
    // Read until the headers are complete, then until the body matches
    // Content-Length. Chromium may keep the connection open, so relying on
    // EOF would block until the read timeout.
    let mut raw = Vec::new();
    let mut chunk = [0u8; 4096];
    let mut header_end: Option<usize> = None;
    let mut content_length: Option<usize> = None;
    loop {
        if let Some(end) = header_end {
            if let Some(len) = content_length {
                if raw.len() - end >= len {
                    break;
                }
            }
        }
        let n = match stream.read(&mut chunk) {
            Ok(0) => break,
            Ok(n) => n,
            Err(e)
                if e.kind() == std::io::ErrorKind::WouldBlock
                    || e.kind() == std::io::ErrorKind::TimedOut =>
            {
                break
            }
            Err(e) => return Err(e.into()),
        };
        raw.extend_from_slice(&chunk[..n]);
        if header_end.is_none() {
            if let Some(pos) = raw.windows(4).position(|w| w == b"\r\n\r\n") {
                header_end = Some(pos + 4);
                let head = String::from_utf8_lossy(&raw[..pos]).to_ascii_lowercase();
                content_length = head.lines().find_map(|l| {
                    l.strip_prefix("content-length:")
                        .and_then(|v| v.trim().parse::<usize>().ok())
                });
            }
        }
    }
    let end = header_end
        .ok_or_else(|| JxError::protocol("malformed HTTP response from DevTools endpoint"))?;
    let headers = String::from_utf8_lossy(&raw[..end]).to_string();
    let status_ok = headers
        .lines()
        .next()
        .map(|l| l.contains(" 200 "))
        .unwrap_or(false);
    if !status_ok {
        return Err(JxError::protocol(format!(
            "DevTools endpoint returned: {}",
            headers.lines().next().unwrap_or("")
        )));
    }
    let body = String::from_utf8_lossy(&raw[end..]).to_string();
    Ok(body)
}

/// GET `/json/version`.
pub fn version(addr: SocketAddr, timeout: Duration) -> JxResult<DevToolsVersion> {
    let body = http_get(addr, "/json/version", timeout)?;
    serde_json::from_str(&body).map_err(|e| JxError::protocol(format!("json/version: {e}")))
}

/// GET `/json/list`.
pub fn list(addr: SocketAddr, timeout: Duration) -> JxResult<Vec<DevToolsTarget>> {
    let body = http_get(addr, "/json/list", timeout)?;
    serde_json::from_str(&body).map_err(|e| JxError::protocol(format!("json/list: {e}")))
}

/// Wait until the DevTools endpoint answers, polling at `interval`.
pub fn wait_ready(
    addr: SocketAddr,
    timeout: Duration,
    interval: Duration,
) -> JxResult<DevToolsVersion> {
    let start = std::time::Instant::now();
    let mut last_err = None;
    while start.elapsed() < timeout {
        match version(addr, interval.max(Duration::from_millis(500))) {
            Ok(v) => return Ok(v),
            Err(e) => last_err = Some(e),
        }
        std::thread::sleep(interval);
    }
    Err(JxError::new(
        ErrorKind::Timeout,
        format!(
            "Chromium DevTools endpoint not ready after {timeout:?}: {}",
            last_err.map(|e| e.to_string()).unwrap_or_default()
        ),
    ))
}
