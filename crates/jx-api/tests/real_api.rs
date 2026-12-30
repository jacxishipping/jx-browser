//! End-to-end tests of the REST/WebSocket API against a real Chromium.
//!
//! Binds the server on an ephemeral port, then drives it with raw HTTP over
//! loopback. Skipped with a message when no Chromium is installed.

use jx_api::{serve_on, ServerConfig};
use jx_core::{LaunchOptions, NetworkPolicy, OptimizationConfig};
use jx_network::policy::NavigationPolicy;
use jx_platform::{discover_chromium, PlatformPaths};
use jx_session::browser::{Browser, BrowserHandle};
use std::io::{Read, Write};
use std::net::{SocketAddr, TcpListener, TcpStream};
use std::time::Duration;

const TOKEN: &str = "test-token";

fn browser(name: &str) -> Option<Browser> {
    if std::env::var("JX_SKIP_BROWSER_TESTS").is_ok_and(|v| v == "1") {
        eprintln!("SKIP: JX_SKIP_BROWSER_TESTS=1");
        return None;
    }
    let path = match discover_chromium(None) {
        Ok(b) => b.path,
        Err(_) => {
            if std::env::var("JX_REQUIRE_BROWSER").is_ok_and(|v| v == "1") {
                panic!("SKIP: no Chromium on this host (JX_REQUIRE_BROWSER=1)");
            }
            eprintln!("SKIP: no Chromium on this host");
            return None;
        }
    };
    let binary = discover_chromium(Some(&path)).ok()?;
    let paths = PlatformPaths::new(
        std::env::temp_dir().join(format!("jx-api-{name}-{}", std::process::id())),
    );
    let _ = std::fs::remove_dir_all(&paths.data);
    let handle = BrowserHandle {
        binary,
        paths,
        no_sandbox: true,
        optimization: OptimizationConfig {
            max_concurrent_sessions: 2,
            ..Default::default()
        },
        policy: NavigationPolicy::new(NetworkPolicy {
            block_private_addresses: false,
            ..Default::default()
        }),
        navigation_timeout: Duration::from_secs(20),
        action_timeout: Duration::from_secs(10),
        default_mode: jx_core::BrowserMode::Lightweight,
        headless_shell: None,
        extra_args: Vec::new(),
        transport: jx_core::CdpTransport::Tcp,
    };
    let _ = LaunchOptions::default();
    Some(Browser::new(handle).expect("browser"))
}

/// Owns a running server; on drop it stops the accept loop and waits for the
/// port to close so the browser process is reaped before the test ends.
struct ServerHandle {
    addr: SocketAddr,
    shutdown: std::sync::Arc<std::sync::atomic::AtomicBool>,
}

impl Drop for ServerHandle {
    fn drop(&mut self) {
        use std::sync::atomic::Ordering;
        self.shutdown.store(true, Ordering::Relaxed);
        // Wake the accept loop with one throwaway connection.
        let _ = TcpStream::connect(self.addr);
        // Wait (bounded) until the listener is gone.
        for _ in 0..100 {
            if TcpStream::connect(self.addr).is_err() {
                break;
            }
            std::thread::sleep(Duration::from_millis(20));
        }
    }
}

/// Bind on port 0 and start the server on a background thread.
fn start_server(b: Browser, token: Option<&str>) -> ServerHandle {
    start_server_cdp(b, token, false)
}

fn start_server_tokens(
    b: Browser,
    token: Option<&str>,
    api_tokens: Vec<jx_core::ApiTokenConfig>,
) -> ServerHandle {
    let listener = TcpListener::bind(("127.0.0.1", 0)).expect("bind");
    let addr = listener.local_addr().expect("addr");
    let shutdown = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
    let cfg = ServerConfig {
        addr,
        token: token.map(str::to_string),
        shutdown: Some(shutdown.clone()),
        cdp_endpoint_enabled: false,
        api_tokens,
        config: None,
        config_path: None,
    };
    std::thread::spawn(move || {
        let _ = serve_on(b, listener, cfg);
    });
    std::thread::sleep(Duration::from_millis(50));
    ServerHandle { addr, shutdown }
}

fn start_server_cdp(b: Browser, token: Option<&str>, cdp: bool) -> ServerHandle {
    let listener = TcpListener::bind(("127.0.0.1", 0)).expect("bind");
    let addr = listener.local_addr().expect("addr");
    let shutdown = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
    let cfg = ServerConfig {
        addr,
        token: token.map(str::to_string),
        shutdown: Some(shutdown.clone()),
        cdp_endpoint_enabled: cdp,
        api_tokens: Vec::new(),
        config: None,
        config_path: None,
    };
    std::thread::spawn(move || {
        let _ = serve_on(b, listener, cfg);
    });
    // Give the accept loop a moment.
    std::thread::sleep(Duration::from_millis(50));
    ServerHandle { addr, shutdown }
}

/// One HTTP exchange; returns (status, body).
fn request(
    addr: SocketAddr,
    method: &str,
    path: &str,
    token: Option<&str>,
    body: Option<&str>,
) -> (u16, String) {
    let mut stream = TcpStream::connect(addr).expect("connect");
    // Generous: these tests launch real browsers in parallel, and a busy CI
    // runner can take a while to answer the first session request.
    stream
        .set_read_timeout(Some(Duration::from_secs(120)))
        .unwrap();
    let body = body.unwrap_or("");
    let auth = token
        .map(|t| format!("Authorization: Bearer {t}\r\n"))
        .unwrap_or_default();
    let req = format!(
        "{method} {path} HTTP/1.1\r\nHost: localhost\r\n{auth}\
         Content-Type: application/json\r\nContent-Length: {}\r\n\
         Connection: close\r\n\r\n{body}",
        body.len()
    );
    stream.write_all(req.as_bytes()).unwrap();
    let mut raw = Vec::new();
    stream.read_to_end(&mut raw).unwrap();
    let text = String::from_utf8_lossy(&raw).to_string();
    let status = text
        .split_whitespace()
        .nth(1)
        .and_then(|s| s.parse().ok())
        .unwrap_or(0);
    let body = text.split_once("\r\n\r\n").map(|(_, b)| b).unwrap_or("");
    (status, body.to_string())
}

#[test]
#[cfg_attr(
    target_os = "windows",
    ignore = "session info CDP round trip hangs on Windows; see docs/troubleshooting/README.md"
)]
fn rest_api_end_to_end() {
    let Some(b) = browser("rest") else { return };
    let server = start_server(b, Some(TOKEN));
    let addr = server.addr;

    // The viewer is served without auth and is HTML.
    let (status, body) = request(addr, "GET", "/", None, None);
    assert_eq!(status, 200);
    assert!(body.contains("Live Viewer"), "viewer page: {body}");

    // Health is open.
    let (status, body) = request(addr, "GET", "/health", None, None);
    assert_eq!(status, 200);
    assert!(body.contains("\"ok\""), "{body}");

    // /v1 requires the token.
    let (status, _) = request(addr, "GET", "/v1/status", None, None);
    assert_eq!(status, 403, "missing token is rejected");
    let (status, _) = request(addr, "GET", "/v1/status", Some("wrong"), None);
    assert_eq!(status, 403, "wrong token is rejected");

    let (status, body) = request(addr, "GET", "/v1/status", Some(TOKEN), None);
    assert_eq!(status, 200);
    assert!(body.contains("\"version\""), "{body}");

    // Create a session.
    let (status, body) = request(addr, "POST", "/v1/sessions", Some(TOKEN), Some("{}"));
    assert_eq!(status, 201, "{body}");
    let session_id = body
        .split("\"id\":\"")
        .nth(1)
        .and_then(|s| s.split('"').next())
        .expect("session id")
        .to_string();

    // Navigate to a data: URL and read it back.
    let url = "data:text/html,<title>API Test</title><h1>Hello</h1><button>Go</button><a href='https://example.com'>Link</a>";
    let payload = serde_json::json!({ "url": url }).to_string();
    let (status, body) = request(
        addr,
        "POST",
        &format!("/v1/sessions/{session_id}/navigate"),
        Some(TOKEN),
        Some(&payload),
    );
    assert_eq!(status, 200, "{body}");

    let (status, body) = request(
        addr,
        "GET",
        &format!("/v1/sessions/{session_id}/title"),
        Some(TOKEN),
        None,
    );
    assert_eq!(status, 200);
    assert!(body.contains("API Test"), "{body}");

    // Compact page includes the actionable elements.
    let (status, body) = request(
        addr,
        "GET",
        &format!("/v1/sessions/{session_id}/compact?format=markdown"),
        Some(TOKEN),
        None,
    );
    assert_eq!(status, 200, "{body}");
    assert!(body.contains("\"format\":\"markdown\""), "{body}");
    assert!(body.contains("Go"), "button label present: {body}");

    // DOM dump reports its size.
    let (status, body) = request(
        addr,
        "GET",
        &format!("/v1/sessions/{session_id}/dom"),
        Some(TOKEN),
        None,
    );
    assert_eq!(status, 200);
    assert!(body.contains("\"bytes\""), "{body}");

    // Click by text locator.
    let click = serde_json::json!({ "locator": { "text": "Go" } }).to_string();
    let (status, body) = request(
        addr,
        "POST",
        &format!("/v1/sessions/{session_id}/click"),
        Some(TOKEN),
        Some(&click),
    );
    assert_eq!(status, 200, "{body}");
    assert!(body.contains("\"strategy\""), "{body}");

    // Unknown session is a 404.
    let (status, _) = request(
        addr,
        "GET",
        "/v1/sessions/ses_0000000000000000/title",
        Some(TOKEN),
        None,
    );
    assert_eq!(status, 404);

    // Unknown route is a 404.
    let (status, _) = request(addr, "GET", "/v1/nope", Some(TOKEN), None);
    assert_eq!(status, 404);

    // Close the session.
    let (status, body) = request(
        addr,
        "DELETE",
        &format!("/v1/sessions/{session_id}"),
        Some(TOKEN),
        None,
    );
    assert_eq!(status, 200, "{body}");
}

#[test]
fn websocket_event_stream_handshake_and_hello() {
    let Some(b) = browser("ws") else { return };
    let server = start_server(b, Some(TOKEN));
    let addr = server.addr;

    let mut stream = TcpStream::connect(addr).expect("connect");
    stream
        .set_read_timeout(Some(Duration::from_secs(10)))
        .unwrap();
    let handshake = format!(
        "GET /v1/events HTTP/1.1\r\nHost: localhost\r\nAuthorization: Bearer {TOKEN}\r\n\
         Upgrade: websocket\r\nConnection: Upgrade\r\n\
         Sec-WebSocket-Key: dGhlIHNhbXBsZSBub25jZQ==\r\nSec-WebSocket-Version: 13\r\n\r\n"
    );
    stream.write_all(handshake.as_bytes()).unwrap();

    // Read the 101 response headers.
    let mut head = Vec::new();
    let mut byte = [0u8; 1];
    while !head.ends_with(b"\r\n\r\n") {
        stream.read_exact(&mut byte).unwrap();
        head.push(byte[0]);
    }
    let head = String::from_utf8_lossy(&head).to_string();
    assert!(head.starts_with("HTTP/1.1 101"), "{head}");
    assert!(
        head.contains("Sec-WebSocket-Accept: s3pPLMBiTxaQ9kYGzzhZRbK+xOo="),
        "RFC 6455 accept value: {head}"
    );

    // The server sends an unmasked text frame: {"event":"hello",...}
    let mut frame_head = [0u8; 2];
    stream.read_exact(&mut frame_head).unwrap();
    assert_eq!(frame_head[0], 0x81, "text frame, FIN");
    let len = (frame_head[1] & 0x7F) as usize;
    assert!(frame_head[1] & 0x80 == 0, "server frames are unmasked");
    let mut payload = vec![0u8; len];
    stream.read_exact(&mut payload).unwrap();
    let text = String::from_utf8(payload).unwrap();
    assert!(text.contains("\"hello\""), "{text}");

    // A masked close frame from the client ends the stream cleanly.
    let close = [0x88u8, 0x80, 1, 2, 3, 4]; // close, masked, empty payload
    stream.write_all(&close).unwrap();
}

#[test]
#[cfg_attr(
    target_os = "windows",
    ignore = "session info CDP round trip hangs on Windows; see docs/troubleshooting/README.md"
)]
fn screencast_streams_jpeg_frames() {
    let Some(b) = browser("cast") else { return };
    let server = start_server(b, Some(TOKEN));
    let addr = server.addr;

    // A session with a visible, changing page.
    let (status, body) = request(addr, "POST", "/v1/sessions", Some(TOKEN), Some("{}"));
    assert_eq!(status, 201, "{body}");
    let session_id = body
        .split("\"id\":\"")
        .nth(1)
        .and_then(|s| s.split('"').next())
        .expect("session id")
        .to_string();
    let url = "data:text/html,<body style='background:%23fff'><h1 style='font-size:80px'>Screencast</h1><p>live frames</p></body>";
    let payload = serde_json::json!({ "url": url }).to_string();
    let (status, body) = request(
        addr,
        "POST",
        &format!("/v1/sessions/{session_id}/navigate"),
        Some(TOKEN),
        Some(&payload),
    );
    assert_eq!(status, 200, "{body}");

    // Connect the screencast socket.
    let mut stream = TcpStream::connect(addr).expect("connect");
    stream
        .set_read_timeout(Some(Duration::from_secs(20)))
        .unwrap();
    let handshake = format!(
        "GET /v1/sessions/{session_id}/screencast HTTP/1.1\r\nHost: localhost\r\n\
         Authorization: Bearer {TOKEN}\r\nUpgrade: websocket\r\nConnection: Upgrade\r\n\
         Sec-WebSocket-Key: dGhlIHNhbXBsZSBub25jZQ==\r\nSec-WebSocket-Version: 13\r\n\r\n"
    );
    stream.write_all(handshake.as_bytes()).unwrap();

    let mut head = Vec::new();
    let mut byte = [0u8; 1];
    while !head.ends_with(b"\r\n\r\n") {
        stream.read_exact(&mut byte).unwrap();
        head.push(byte[0]);
    }
    let head = String::from_utf8_lossy(&head).to_string();
    assert!(head.starts_with("HTTP/1.1 101"), "{head}");

    // Collect frames: expect the start notice, then at least one JPEG image.
    let mut saw_start = false;
    let mut jpeg = None;
    for _ in 0..20 {
        let (opcode, payload) = read_server_frame(&mut stream);
        match opcode {
            0x1 => {
                let text = String::from_utf8_lossy(&payload).to_string();
                if text.contains("screencast.started") {
                    saw_start = true;
                } else if text.contains("\"error\"") {
                    panic!("server error: {text}");
                }
            }
            0x2 => {
                assert!(
                    payload.starts_with(&[0xFF, 0xD8]),
                    "JPEG magic bytes, got {:02X?}",
                    &payload[..payload.len().min(4)]
                );
                jpeg = Some(payload);
                break;
            }
            0x8 => break,
            _ => {}
        }
    }
    assert!(saw_start, "start notice received");
    let jpeg = jpeg.expect("at least one JPEG frame");
    assert!(jpeg.len() > 100, "frame has content: {} bytes", jpeg.len());
    eprintln!("SCREENCAST first frame: {} bytes", jpeg.len());

    // Leave with a masked close frame.
    stream.write_all(&[0x88, 0x80, 1, 2, 3, 4]).unwrap();
}

/// Read one unmasked server frame: (opcode, payload).
fn read_server_frame(stream: &mut TcpStream) -> (u8, Vec<u8>) {
    let mut head = [0u8; 2];
    stream.read_exact(&mut head).unwrap();
    let opcode = head[0] & 0x0F;
    assert_eq!(head[1] & 0x80, 0, "server frames are unmasked");
    let mut len = (head[1] & 0x7F) as usize;
    if len == 126 {
        let mut b = [0u8; 2];
        stream.read_exact(&mut b).unwrap();
        len = u16::from_be_bytes(b) as usize;
    } else if len == 127 {
        let mut b = [0u8; 8];
        stream.read_exact(&mut b).unwrap();
        len = u64::from_be_bytes(b) as usize;
    }
    let mut payload = vec![0u8; len];
    stream.read_exact(&mut payload).unwrap();
    (opcode, payload)
}

#[test]
fn websocket_accepts_query_token() {
    // Browsers cannot set an Authorization header on a WebSocket handshake,
    // so the token may come from the query string.
    let Some(b) = browser("ws-query") else { return };
    let server = start_server(b, Some(TOKEN));
    let addr = server.addr;

    let mut stream = TcpStream::connect(addr).expect("connect");
    stream
        .set_read_timeout(Some(Duration::from_secs(10)))
        .unwrap();
    let handshake = format!(
        "GET /v1/events?token={TOKEN} HTTP/1.1\r\nHost: localhost\r\n\
         Upgrade: websocket\r\nConnection: Upgrade\r\n\
         Sec-WebSocket-Key: dGhlIHNhbXBsZSBub25jZQ==\r\nSec-WebSocket-Version: 13\r\n\r\n"
    );
    stream.write_all(handshake.as_bytes()).unwrap();

    let mut head = Vec::new();
    let mut byte = [0u8; 1];
    while !head.ends_with(b"\r\n\r\n") {
        stream.read_exact(&mut byte).unwrap();
        head.push(byte[0]);
    }
    assert!(
        String::from_utf8_lossy(&head).starts_with("HTTP/1.1 101"),
        "query token accepted"
    );

    // The hello frame arrives.
    let (opcode, payload) = read_server_frame(&mut stream);
    assert_eq!(opcode, 0x1);
    assert!(String::from_utf8_lossy(&payload).contains("hello"));
    stream.write_all(&[0x88, 0x80, 1, 2, 3, 4]).unwrap();
}

#[test]
fn websocket_requires_token() {
    let Some(b) = browser("ws-auth") else { return };
    let server = start_server(b, Some(TOKEN));
    let addr = server.addr;
    let mut stream = TcpStream::connect(addr).expect("connect");
    stream
        .set_read_timeout(Some(Duration::from_secs(10)))
        .unwrap();
    let handshake = "GET /v1/events HTTP/1.1\r\nHost: localhost\r\n\
         Upgrade: websocket\r\nConnection: Upgrade\r\n\
         Sec-WebSocket-Key: dGhlIHNhbXBsZSBub25jZQ==\r\nSec-WebSocket-Version: 13\r\n\r\n";
    stream.write_all(handshake.as_bytes()).unwrap();
    let mut raw = Vec::new();
    stream.read_to_end(&mut raw).unwrap();
    let text = String::from_utf8_lossy(&raw).to_string();
    assert!(text.starts_with("HTTP/1.1 403"), "{text}");
}

/// One CDP call over the proxy; skips events until the reply id matches.
fn cdp_call(
    ws: &mut jx_cdp::ws::WebSocket,
    id: u64,
    method: &str,
    params: serde_json::Value,
    session_id: Option<&str>,
) -> serde_json::Value {
    let mut msg = serde_json::json!({ "id": id, "method": method, "params": params });
    if let Some(sid) = session_id {
        msg["sessionId"] = serde_json::json!(sid);
    }
    ws.send_text(&msg.to_string()).expect("cdp send");
    loop {
        let text = ws
            .read_text()
            .expect("cdp read")
            .expect("cdp connection stays open");
        let v: serde_json::Value = serde_json::from_str(&text).expect("cdp json");
        if v.get("id").and_then(|i| i.as_u64()) == Some(id) {
            return v;
        }
    }
}

fn session_count(addr: SocketAddr) -> usize {
    let (status, body) = request(addr, "GET", "/v1/sessions", Some(TOKEN), None);
    assert_eq!(status, 200, "{body}");
    serde_json::from_str::<serde_json::Value>(&body)
        .unwrap()
        .as_array()
        .unwrap()
        .len()
}

fn wait_sessions(addr: SocketAddr, want: usize) {
    for _ in 0..50 {
        if session_count(addr) == want {
            return;
        }
        std::thread::sleep(Duration::from_millis(100));
    }
    panic!("sessions did not reach {want}");
}

#[test]
fn cdp_endpoint_disabled_by_default() {
    let Some(b) = browser("cdp-off") else { return };
    let server = start_server(b, Some(TOKEN));
    let (status, body) = request(
        server.addr,
        "GET",
        &format!("/json/version?token={TOKEN}"),
        None,
        None,
    );
    assert_eq!(status, 403, "{body}");
    assert!(body.contains("cdp_endpoint_enabled"), "{body}");
}

#[test]
fn cdp_proxy_browserless_flow() {
    let Some(b) = browser("cdp-flow") else { return };
    let server = start_server_cdp(b, Some(TOKEN), true);
    let addr = server.addr;

    // Puppeteer-style: connect straight to /cdp, a session launches.
    let mut ws = jx_cdp::ws::WebSocket::connect(
        addr,
        &format!("/cdp?token={TOKEN}"),
        Duration::from_secs(10),
    )
    .expect("cdp connect");
    ws.set_read_timeout(Some(Duration::from_secs(15))).unwrap();

    let version = cdp_call(
        &mut ws,
        1,
        "Browser.getVersion",
        serde_json::json!({}),
        None,
    );
    assert!(
        version["result"]["product"]
            .as_str()
            .is_some_and(|p| p.contains("Chrome") || p.contains("Chromium")),
        "{version}"
    );
    let targets = cdp_call(&mut ws, 2, "Target.getTargets", serde_json::json!({}), None);
    let target_id = targets["result"]["targetInfos"]
        .as_array()
        .unwrap()
        .iter()
        .find(|t| t["type"] == "page")
        .expect("page target")["targetId"]
        .as_str()
        .unwrap()
        .to_string();
    let attach = cdp_call(
        &mut ws,
        3,
        "Target.attachToTarget",
        serde_json::json!({ "targetId": target_id, "flatten": true }),
        None,
    );
    let sid = attach["result"]["sessionId"].as_str().unwrap().to_string();
    cdp_call(&mut ws, 4, "Page.enable", serde_json::json!({}), Some(&sid));
    let nav = cdp_call(
        &mut ws,
        5,
        "Page.navigate",
        serde_json::json!({ "url": "data:text/html,<title>cdp-ok</title><h1>hi</h1>" }),
        Some(&sid),
    );
    assert!(nav["result"]["frameId"].is_string(), "{nav}");
    // Poll until the data page commits.
    let mut title = String::new();
    for i in 0..50 {
        let eval = cdp_call(
            &mut ws,
            100 + i,
            "Runtime.evaluate",
            serde_json::json!({ "expression": "document.title", "returnByValue": true }),
            Some(&sid),
        );
        title = eval["result"]["result"]["value"]
            .as_str()
            .unwrap_or("")
            .to_string();
        if title == "cdp-ok" {
            break;
        }
        std::thread::sleep(Duration::from_millis(100));
    }
    assert_eq!(title, "cdp-ok");
    assert_eq!(session_count(addr), 1);

    // Disconnect closes the ephemeral session (Browserless semantics).
    ws.close();
    wait_sessions(addr, 0);
}

#[test]
fn cdp_json_version_and_managed_attach() {
    let Some(b) = browser("cdp-json") else { return };
    let server = start_server_cdp(b, Some(TOKEN), true);
    let addr = server.addr;

    // Playwright connectOverCDP discovery.
    let (status, body) = request(
        addr,
        "GET",
        &format!("/json/version?token={TOKEN}"),
        None,
        None,
    );
    assert_eq!(status, 200, "{body}");
    let v: serde_json::Value = serde_json::from_str(&body).unwrap();
    let ws_url = v["webSocketDebuggerUrl"].as_str().unwrap().to_string();
    assert!(
        ws_url.contains("/v1/sessions/") && ws_url.contains("/cdp?token="),
        "{ws_url}"
    );
    assert!(v["Browser"].as_str().is_some_and(|b| !b.is_empty()));
    let path = ws_url
        .strip_prefix("ws://")
        .and_then(|rest| rest.find('/').map(|i| &rest[i..]))
        .unwrap()
        .to_string();
    let mut ws =
        jx_cdp::ws::WebSocket::connect(addr, &path, Duration::from_secs(10)).expect("connect");
    ws.set_read_timeout(Some(Duration::from_secs(15))).unwrap();
    let version = cdp_call(
        &mut ws,
        1,
        "Browser.getVersion",
        serde_json::json!({}),
        None,
    );
    assert!(version["result"]["product"].is_string(), "{version}");
    ws.close();
    wait_sessions(addr, 0);

    // Managed session: attach, Browser.close is refused, session lives.
    let (status, body) = request(
        addr,
        "POST",
        "/v1/sessions",
        Some(TOKEN),
        Some(r#"{"owner":"api-client","permission":"ADMIN"}"#),
    );
    assert_eq!(status, 201, "{body}");
    let id = serde_json::from_str::<serde_json::Value>(&body).unwrap()["id"]
        .as_str()
        .unwrap()
        .to_string();
    let mut ws = jx_cdp::ws::WebSocket::connect(
        addr,
        &format!("/v1/sessions/{id}/cdp?token={TOKEN}"),
        Duration::from_secs(10),
    )
    .expect("attach");
    ws.set_read_timeout(Some(Duration::from_secs(15))).unwrap();
    let reply = cdp_call(&mut ws, 1, "Browser.close", serde_json::json!({}), None);
    assert!(
        reply["error"]["message"]
            .as_str()
            .is_some_and(|m| m.contains("managed session")),
        "{reply}"
    );
    ws.close();
    std::thread::sleep(Duration::from_millis(200));
    assert_eq!(session_count(addr), 1, "managed session survives detach");
    let (status, _) = request(
        addr,
        "DELETE",
        &format!("/v1/sessions/{id}"),
        Some(TOKEN),
        None,
    );
    assert_eq!(status, 200);
}

#[test]
#[cfg_attr(
    target_os = "windows",
    ignore = "session info CDP round trip hangs on Windows"
)]
fn scoped_token_is_confined() {
    let Some(b) = browser("scoped") else { return };
    let scoped = jx_core::ApiTokenConfig {
        name: "agent-a".into(),
        token_sha256: jx_api::auth::sha256_hex(b"scoped-secret"),
        permission: "READ".into(),
        max_sessions: Some(1),
        allowed_domains: vec!["example.com".into()],
        session_ttl_seconds: Some(600),
        max_actions_per_session: None,
        max_snapshot_bytes_per_session: None,
        rate_limit_per_minute: None,
        rate_limit_burst: None,
    };
    let server = start_server_tokens(b, Some(TOKEN), vec![scoped]);
    let addr = server.addr;

    // Scoped token authenticates; wrong token does not.
    let (status, _) = request(addr, "GET", "/v1/status", Some("scoped-secret"), None);
    assert_eq!(status, 200);
    let (status, _) = request(addr, "GET", "/v1/status", Some("nope"), None);
    assert_eq!(status, 403);

    // Ceiling: READ token cannot create an INTERACT session.
    let (status, body) = request(
        addr,
        "POST",
        "/v1/sessions",
        Some("scoped-secret"),
        Some(r#"{"permission":"INTERACT"}"#),
    );
    assert_eq!(status, 403, "{body}");

    // Cannot create sessions for another owner.
    let (status, _) = request(
        addr,
        "POST",
        "/v1/sessions",
        Some("scoped-secret"),
        Some(r#"{"owner":"agent-b","permission":"READ"}"#),
    );
    assert_eq!(status, 403);

    // Within scope: READ session for itself.
    let (status, body) = request(
        addr,
        "POST",
        "/v1/sessions",
        Some("scoped-secret"),
        Some(r#"{"permission":"READ"}"#),
    );
    assert_eq!(status, 201, "{body}");
    assert!(body.contains("\"owner\":\"agent-a\""), "{body}");
    let session_id = body
        .split("\"id\":\"")
        .nth(1)
        .and_then(|s| s.split('"').next())
        .expect("session id")
        .to_string();

    // Quota: max_sessions=1.
    let (status, _) = request(
        addr,
        "POST",
        "/v1/sessions",
        Some("scoped-secret"),
        Some(r#"{"permission":"READ"}"#),
    );
    assert_eq!(status, 429);

    // Domain scope: navigation outside the allowlist is blocked.
    let payload = serde_json::json!({ "url": "https://other.example/" }).to_string();
    let (status, _) = request(
        addr,
        "POST",
        &format!("/v1/sessions/{session_id}/navigate"),
        Some("scoped-secret"),
        Some(&payload),
    );
    assert!(
        status == 403 || status == 400,
        "blocked nav status {status}"
    );

    // Operator token remains unrestricted.
    let (status, _) = request(addr, "POST", "/v1/sessions", Some(TOKEN), Some("{}"));
    assert_eq!(status, 201);
}

#[test]
fn rest_form_action_routes() {
    let Some(b) = browser("rest-actions") else {
        return;
    };
    let server = start_server(b, Some(TOKEN));
    let addr = server.addr;

    let create = |permission: &str| -> String {
        let body = serde_json::json!({ "permission": permission }).to_string();
        let (status, body) = request(addr, "POST", "/v1/sessions", Some(TOKEN), Some(&body));
        assert_eq!(status, 201, "{body}");
        body.split("\"id\":\"")
            .nth(1)
            .and_then(|s| s.split('"').next())
            .expect("session id")
            .to_string()
    };
    let post = |sid: &str, route: &str, payload: serde_json::Value| -> (u16, String) {
        request(
            addr,
            "POST",
            &format!("/v1/sessions/{sid}/{route}"),
            Some(TOKEN),
            Some(&payload.to_string()),
        )
    };

    let page = "data:text/html,<title>Actions</title><input id='up' type='file' style='display:none'><input id='cb' type='checkbox'><button id='b'>Go</button><div id='src' draggable='true' style='width:100px;height:50px;position:absolute;left:20px;top:220px;background:%23cde'>drag</div><div id='dst' style='width:140px;height:70px;position:absolute;left:300px;top:220px;background:%23dec'>drop</div>";
    let upload = std::env::temp_dir().join(format!("jx-rest-upload-{}.txt", std::process::id()));
    std::fs::write(&upload, b"rest upload").unwrap();
    let upload_payload = serde_json::json!({
        "locator": { "css": "#up" },
        "files": [upload.to_string_lossy()],
    });

    // INTERACT session: upload is denied (needs DOWNLOAD).
    let sid = create("INTERACT");
    let (status, _) = post(&sid, "navigate", serde_json::json!({ "url": page }));
    assert_eq!(status, 200);
    let (status, body) = post(&sid, "upload", upload_payload.clone());
    assert_eq!(status, 403, "upload needs DOWNLOAD: {body}");
    let (status, _) = request(
        addr,
        "DELETE",
        &format!("/v1/sessions/{sid}"),
        Some(TOKEN),
        None,
    );
    assert_eq!(status, 200);

    // DOWNLOAD session: every new route works.
    let sid = create("DOWNLOAD");
    let (status, _) = post(&sid, "navigate", serde_json::json!({ "url": page }));
    assert_eq!(status, 200);
    for (route, payload) in [
        ("upload", upload_payload),
        ("check", serde_json::json!({ "locator": { "css": "#cb" } })),
        (
            "uncheck",
            serde_json::json!({ "locator": { "css": "#cb" } }),
        ),
        (
            "double-click",
            serde_json::json!({ "locator": { "css": "#b" } }),
        ),
        (
            "drag",
            serde_json::json!({ "source": { "css": "#src" }, "target": { "css": "#dst" } }),
        ),
    ] {
        let (status, body) = post(&sid, route, payload);
        assert_eq!(status, 200, "{route}: {body}");
    }
    let _ = std::fs::remove_file(&upload);
    let (status, _) = request(
        addr,
        "DELETE",
        &format!("/v1/sessions/{sid}"),
        Some(TOKEN),
        None,
    );
    assert_eq!(status, 200);
}

#[test]
#[cfg_attr(
    target_os = "windows",
    ignore = "session info CDP round trip hangs on Windows"
)]
fn usage_accounting_quotas_and_owner_metrics() {
    let Some(b) = browser("usage") else { return };

    // Local fixture: page that POSTs synchronously so network
    // counters (requests, bytes in/out) are deterministic.
    let fixture = TcpListener::bind(("127.0.0.1", 0)).expect("fixture bind");
    let fixture_addr = fixture.local_addr().expect("fixture addr");
    std::thread::spawn(move || {
        for stream in fixture.incoming() {
            let Ok(mut stream) = stream else { break };
            let mut buf = [0u8; 8192];
            let n = stream.read(&mut buf).unwrap_or(0);
            let req = String::from_utf8_lossy(&buf[..n]).to_string();
            let body = if req.starts_with("POST") {
                "ok".to_string()
            } else {
                "<title>Usage</title><h1>Usage fixture</h1><button>Go</button>\
                 <script>var x=new XMLHttpRequest();x.open('POST','/submit',false);\
                 x.send('hello-usage');document.title='done';</script>"
                    .to_string()
            };
            let resp = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: text/html\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                body.len()
            );
            let _ = stream.write_all(resp.as_bytes());
        }
    });
    let url = format!("http://{fixture_addr}/");

    let token_a = jx_core::ApiTokenConfig {
        name: "agent-a".into(),
        token_sha256: jx_api::auth::sha256_hex(b"usage-a"),
        permission: "INTERACT".into(),
        max_sessions: Some(1),
        allowed_domains: vec![],
        session_ttl_seconds: None,
        max_actions_per_session: Some(10),
        max_snapshot_bytes_per_session: Some(10),
        rate_limit_per_minute: None,
        rate_limit_burst: None,
    };
    let token_b = jx_core::ApiTokenConfig {
        name: "agent-b".into(),
        token_sha256: jx_api::auth::sha256_hex(b"usage-b"),
        permission: "INTERACT".into(),
        max_sessions: Some(1),
        allowed_domains: vec![],
        session_ttl_seconds: None,
        max_actions_per_session: Some(3),
        max_snapshot_bytes_per_session: None,
        rate_limit_per_minute: None,
        rate_limit_burst: None,
    };
    let server = start_server_tokens(b, Some(TOKEN), vec![token_a, token_b]);
    let addr = server.addr;

    let create = |secret: &str| -> String {
        let (status, body) = request(
            addr,
            "POST",
            "/v1/sessions",
            Some(secret),
            Some(r#"{"permission":"INTERACT"}"#),
        );
        assert_eq!(status, 201, "{body}");
        assert!(body.contains("\"usage\""), "{body}");
        body.split("\"id\":\"")
            .nth(1)
            .and_then(|s| s.split('"').next())
            .expect("session id")
            .to_string()
    };
    let nav = |secret: &str, id: &str| {
        request(
            addr,
            "POST",
            &format!("/v1/sessions/{id}/navigate"),
            Some(secret),
            Some(&serde_json::json!({ "url": url }).to_string()),
        )
    };
    let usage = |secret: &str, id: &str| -> serde_json::Value {
        let (status, body) = request(
            addr,
            "GET",
            &format!("/v1/sessions/{id}/usage"),
            Some(secret),
            None,
        );
        assert_eq!(status, 200, "{body}");
        serde_json::from_str(&body).expect("usage json")
    };

    // Agent A: snapshot-byte quota (10) — first compact crosses it,
    // the next snapshot read is refused; usage stays readable.
    let a = create("usage-a");
    let (status, body) = nav("usage-a", &a);
    assert_eq!(status, 200, "{body}");
    let (status, body) = request(
        addr,
        "GET",
        &format!("/v1/sessions/{a}/compact"),
        Some("usage-a"),
        None,
    );
    assert_eq!(status, 200, "{body}");
    let (status, body) = request(
        addr,
        "GET",
        &format!("/v1/sessions/{a}/compact"),
        Some("usage-a"),
        None,
    );
    assert_eq!(status, 429, "{body}");
    assert!(body.contains("snapshot-byte quota"), "{body}");
    let ua = usage("usage-a", &a);
    assert_eq!(ua["actions_total"], 2, "{ua}");
    assert_eq!(ua["actions_by_type"]["navigate"], 1, "{ua}");
    assert_eq!(ua["actions_by_type"]["get_compact_page"], 1, "{ua}");
    assert!(ua["compact_bytes"].as_u64().unwrap() > 10, "{ua}");
    assert_eq!(ua["errors_total"], 1, "{ua}");
    assert!(ua["network_requests"].as_u64().unwrap() >= 2, "{ua}");
    assert!(ua["network_bytes_in"].as_u64().unwrap() > 0, "{ua}");
    assert!(ua["network_bytes_out"].as_u64().unwrap() >= 11, "{ua}");
    assert_eq!(ua["quota"]["max_snapshot_bytes"], 10, "{ua}");
    assert_eq!(ua["tabs_current"], 1, "{ua}");
    assert!(ua["tabs_peak"].as_u64().unwrap() >= 1, "{ua}");

    // Agent B: action quota (3) — navigate+compact+screenshot, then
    // the fourth countable action is refused.
    let b_id = create("usage-b");
    assert_eq!(nav("usage-b", &b_id).0, 200);
    let (status, _) = request(
        addr,
        "GET",
        &format!("/v1/sessions/{b_id}/compact"),
        Some("usage-b"),
        None,
    );
    assert_eq!(status, 200);
    let (status, body) = request(
        addr,
        "POST",
        &format!("/v1/sessions/{b_id}/screenshot"),
        Some("usage-b"),
        Some("{}"),
    );
    assert_eq!(status, 200, "{body}");
    let (status, body) = nav("usage-b", &b_id);
    assert_eq!(status, 429, "{body}");
    assert!(body.contains("action quota"), "{body}");
    let ub = usage("usage-b", &b_id);
    assert_eq!(ub["actions_total"], 3, "{ub}");
    assert!(ub["screenshot_bytes"].as_u64().unwrap() > 0, "{ub}");
    assert_eq!(ub["errors_total"], 1, "{ub}");

    // Owner aggregates in /metrics are isolated per owner.
    let (status, body) = request(addr, "GET", "/metrics", Some(TOKEN), None);
    assert_eq!(status, 200, "{body}");
    assert!(
        body.contains("jx_owner_sessions{owner=\"agent-a\"} 1"),
        "{body}"
    );
    assert!(
        body.contains("jx_owner_sessions{owner=\"agent-b\"} 1"),
        "{body}"
    );
    assert!(
        body.contains("jx_owner_actions{owner=\"agent-a\"} 2"),
        "{body}"
    );
    assert!(
        body.contains("jx_owner_actions{owner=\"agent-b\"} 3"),
        "{body}"
    );
    assert!(
        body.contains("jx_owner_network_bytes_in{owner=\"agent-a\"}"),
        "{body}"
    );
    assert!(body.contains("# TYPE jx_owner_actions gauge"), "{body}");
}

#[test]
#[cfg_attr(
    target_os = "windows",
    ignore = "session info CDP round trip hangs on Windows; see docs/troubleshooting/README.md"
)]
fn human_takeover_flow() {
    let Some(b) = browser("takeover") else { return };
    // Scoped INTERACT agent token: can request a human, must not be
    // able to drive input or complete its own request.
    let scoped = jx_core::ApiTokenConfig {
        name: "agent-a".into(),
        token_sha256: jx_api::auth::sha256_hex(b"agent-secret"),
        permission: "INTERACT".into(),
        max_sessions: Some(2),
        allowed_domains: vec![],
        session_ttl_seconds: Some(600),
        max_actions_per_session: None,
        max_snapshot_bytes_per_session: None,
        rate_limit_per_minute: None,
        rate_limit_burst: None,
    };
    let server = start_server_tokens(b, Some(TOKEN), vec![scoped]);
    let addr = server.addr;
    let agent = Some("agent-secret");
    let operator = Some(TOKEN);

    let (status, body) = request(
        addr,
        "POST",
        "/v1/sessions",
        agent,
        Some(r#"{"permission":"INTERACT"}"#),
    );
    assert_eq!(status, 201, "{body}");
    let sid = body
        .split("\"id\":\"")
        .nth(1)
        .and_then(|s| s.split('"').next())
        .expect("session id")
        .to_string();
    let page = "data:text/html,<title>Login</title><button id='b' style='position:absolute;left:10px;top:10px;width:200px;height:80px' onclick=\"document.title='clicked'\">Verify</button>";
    let payload = serde_json::json!({ "url": page }).to_string();
    let (status, body) = request(
        addr,
        "POST",
        &format!("/v1/sessions/{sid}/navigate"),
        agent,
        Some(&payload),
    );
    assert_eq!(status, 200, "{body}");

    // Input before any request: rejected even for the operator.
    let click = serde_json::json!({"event":{"type":"mousePressed","x":50,"y":40,"button":"left","clickCount":1}}).to_string();
    let (status, _) = request(
        addr,
        "POST",
        &format!("/v1/sessions/{sid}/takeover/input"),
        operator,
        Some(&click),
    );
    assert_eq!(status, 403, "no active takeover, no input");

    // Agent requests a human.
    let (status, body) = request(
        addr,
        "POST",
        &format!("/v1/sessions/{sid}/takeover"),
        agent,
        Some(r#"{"reason":"captcha","message":"please solve","timeout_ms":60000}"#),
    );
    assert_eq!(status, 201, "{body}");
    assert!(body.contains("\"awaiting_human\""), "{body}");
    // Second concurrent request conflicts.
    let (status, _) = request(
        addr,
        "POST",
        &format!("/v1/sessions/{sid}/takeover"),
        agent,
        Some(r#"{"reason":"login"}"#),
    );
    assert_eq!(status, 409);
    // Session info shows the state.
    let (status, body) = request(addr, "GET", &format!("/v1/sessions/{sid}"), agent, None);
    assert_eq!(status, 200);
    assert!(body.contains("\"awaiting_human\""), "{body}");

    // The agent cannot self-approve or drive input; no token neither.
    for (token, what) in [(agent, "agent complete"), (None, "anon complete")] {
        let (status, _) = request(
            addr,
            "POST",
            &format!("/v1/sessions/{sid}/takeover/complete"),
            token,
            Some(r#"{"outcome":"done"}"#),
        );
        assert_eq!(status, 403, "{what}");
    }
    let (status, _) = request(
        addr,
        "POST",
        &format!("/v1/sessions/{sid}/takeover/input"),
        agent,
        Some(&click),
    );
    assert_eq!(status, 403, "agent input");

    // Agent waits in a thread; operator clicks the button and completes.
    let waiter = {
        let sid = sid.clone();
        std::thread::spawn(move || {
            request(
                addr,
                "POST",
                &format!("/v1/sessions/{sid}/takeover/wait"),
                agent,
                Some(r#"{"timeout_ms":30000}"#),
            )
        })
    };
    std::thread::sleep(Duration::from_millis(200));
    for event in [
        serde_json::json!({"event":{"type":"mousePressed","x":50,"y":40,"button":"left","clickCount":1}}),
        serde_json::json!({"event":{"type":"mouseReleased","x":50,"y":40,"button":"left","clickCount":1}}),
    ] {
        let (status, body) = request(
            addr,
            "POST",
            &format!("/v1/sessions/{sid}/takeover/input"),
            operator,
            Some(&event.to_string()),
        );
        assert_eq!(status, 200, "operator input: {body}");
    }
    // The click reached the page.
    let (status, body) = request(
        addr,
        "GET",
        &format!("/v1/sessions/{sid}/title"),
        agent,
        None,
    );
    assert_eq!(status, 200);
    assert!(body.contains("clicked"), "human click landed: {body}");

    let (status, body) = request(
        addr,
        "POST",
        &format!("/v1/sessions/{sid}/takeover/complete"),
        operator,
        Some(r#"{"outcome":"done","seq":1}"#),
    );
    assert_eq!(status, 200, "{body}");
    assert!(body.contains("\"completed_by\":\"operator\""), "{body}");
    let (status, body) = waiter.join().expect("waiter");
    assert_eq!(status, 200);
    assert!(body.contains("\"done\""), "wait resumed: {body}");

    // Audit + tab events carry who/reason, no input content.
    let (status, body) = request(
        addr,
        "GET",
        &format!("/v1/sessions/{sid}/takeover"),
        operator,
        None,
    );
    assert_eq!(status, 200);
    assert!(
        body.contains("\"audit\"") && body.contains("\"captcha\""),
        "{body}"
    );
    assert!(body.contains("\"input_events\":2"), "{body}");
    let (status, body) = request(
        addr,
        "GET",
        &format!("/v1/sessions/{sid}/tab-events"),
        agent,
        None,
    );
    assert_eq!(status, 200);
    assert!(body.contains("takeover_requested"), "{body}");
    assert!(body.contains("takeover_completed"), "{body}");

    // Timeout path: short request, wait returns timeout state.
    let (status, _) = request(
        addr,
        "POST",
        &format!("/v1/sessions/{sid}/takeover"),
        agent,
        Some(r#"{"reason":"2fa","timeout_ms":300}"#),
    );
    assert_eq!(status, 201);
    let (status, body) = request(
        addr,
        "POST",
        &format!("/v1/sessions/{sid}/takeover/wait"),
        agent,
        Some("{}"),
    );
    assert_eq!(status, 200);
    assert!(body.contains("\"timeout\""), "{body}");
    // Completing a timed-out request conflicts.
    let (status, _) = request(
        addr,
        "POST",
        &format!("/v1/sessions/{sid}/takeover/complete"),
        operator,
        Some(r#"{"outcome":"done"}"#),
    );
    assert_eq!(status, 409);

    let (status, _) = request(
        addr,
        "DELETE",
        &format!("/v1/sessions/{sid}"),
        operator,
        None,
    );
    assert_eq!(status, 200);
}

/// Start a server with a full config + config file (hardening state
/// installed from it, reload reads the file).
fn start_server_config(
    b: Browser,
    token: Option<&str>,
    config: jx_core::BrowserConfig,
    config_path: std::path::PathBuf,
) -> ServerHandle {
    let listener = TcpListener::bind(("127.0.0.1", 0)).expect("bind");
    let addr = listener.local_addr().expect("addr");
    let shutdown = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
    let cfg = ServerConfig {
        addr,
        token: token.map(str::to_string),
        shutdown: Some(shutdown.clone()),
        cdp_endpoint_enabled: false,
        api_tokens: Vec::new(),
        config: Some(config),
        config_path: Some(config_path),
    };
    std::thread::spawn(move || {
        let _ = serve_on(b, listener, cfg);
    });
    std::thread::sleep(Duration::from_millis(50));
    ServerHandle { addr, shutdown }
}

/// One HTTP exchange with extra headers; returns (status, raw response).
fn request_headers(
    addr: SocketAddr,
    method: &str,
    path: &str,
    token: Option<&str>,
    extra_headers: &str,
    body: Option<&str>,
) -> (u16, String) {
    let mut stream = TcpStream::connect(addr).expect("connect");
    stream
        .set_read_timeout(Some(Duration::from_secs(120)))
        .unwrap();
    let body = body.unwrap_or("");
    let auth = token
        .map(|t| format!("Authorization: Bearer {t}\r\n"))
        .unwrap_or_default();
    let req = format!(
        "{method} {path} HTTP/1.1\r\nHost: localhost\r\n{auth}{extra_headers}\
         Content-Type: application/json\r\nContent-Length: {}\r\n\
         Connection: close\r\n\r\n{body}",
        body.len()
    );
    stream.write_all(req.as_bytes()).unwrap();
    let mut raw = Vec::new();
    stream.read_to_end(&mut raw).unwrap();
    let text = String::from_utf8_lossy(&raw).to_string();
    let status = text
        .split_whitespace()
        .nth(1)
        .and_then(|s| s.parse().ok())
        .unwrap_or(0);
    (status, text)
}

#[test]
#[cfg_attr(
    target_os = "windows",
    ignore = "session info CDP round trip hangs on Windows"
)]
fn hardening_rate_limit_audit_and_live_revocation() {
    let Some(b) = browser("hardening") else {
        return;
    };
    let dir = std::env::temp_dir().join(format!("jx-hardening-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let config_path = dir.join("jx-browser.json");

    let token = |name: &str, secret: &str, burst: Option<u64>| jx_core::ApiTokenConfig {
        name: name.into(),
        token_sha256: jx_api::auth::sha256_hex(secret.as_bytes()),
        permission: "READ".into(),
        max_sessions: Some(2),
        allowed_domains: vec![],
        session_ttl_seconds: None,
        max_actions_per_session: None,
        max_snapshot_bytes_per_session: None,
        rate_limit_per_minute: burst.map(|_| 20),
        rate_limit_burst: burst,
    };
    let mut cfg = jx_core::BrowserConfig {
        api_tokens: vec![
            token("agent-a", "a-secret-v1", Some(2)),
            token("agent-b", "b-secret", None),
        ],
        trusted_proxies: vec!["127.0.0.1".into()],
        ..Default::default()
    };
    // 20/min: refill (3s) must not outrun the burst sequence on slow runners.
    cfg.rate_limit.auth_failures_per_minute = 20;
    cfg.rate_limit.auth_failure_burst = 2;
    std::fs::write(&config_path, serde_json::to_string(&cfg).unwrap()).unwrap();
    let server = start_server_config(b, Some(TOKEN), cfg.clone(), config_path.clone());
    let addr = server.addr;

    // Per-principal bucket: burst 2, then explicit 429 + Retry-After.
    for _ in 0..2 {
        let (status, _) = request(addr, "GET", "/v1/status", Some("a-secret-v1"), None);
        assert_eq!(status, 200);
    }
    let (status, raw) = request_headers(addr, "GET", "/v1/status", Some("a-secret-v1"), "", None);
    assert_eq!(status, 429, "{raw}");
    assert!(raw.contains("Retry-After:"), "{raw}");
    assert!(raw.contains("retry_after_ms"), "{raw}");
    // Operator has its own bucket and is unaffected.
    let (status, _) = request(addr, "GET", "/v1/status", Some(TOKEN), None);
    assert_eq!(status, 200);
    // Recovery: 20/min refills one token per 3s (margin for slow runners:
    // the burst sequence above must finish well inside one refill).
    std::thread::sleep(Duration::from_millis(3200));
    let (status, _) = request(addr, "GET", "/v1/status", Some("a-secret-v1"), None);
    assert_eq!(status, 200, "bucket refilled");

    // Failed-auth brake: burst 2 failures answer 403, then 429.
    for _ in 0..2 {
        let (status, _) = request(addr, "GET", "/v1/status", Some("wrong-secret"), None);
        assert_eq!(status, 403);
    }
    let (status, raw) = request_headers(addr, "GET", "/v1/status", Some("wrong-secret"), "", None);
    assert_eq!(status, 429, "{raw}");

    // Audit: operator reads it; entries name principals/outcomes and
    // carry no secrets, digests, or raw query strings.
    let (status, body) = request(addr, "GET", "/v1/admin/audit?limit=100", Some(TOKEN), None);
    assert_eq!(status, 200, "{body}");
    assert!(body.contains("\"principal\":\"agent-a\""), "{body}");
    assert!(body.contains("\"principal\":\"anonymous\""), "{body}");
    assert!(body.contains("\"outcome\":\"rate_limited\""), "{body}");
    assert!(body.contains("\"route\":\"/v1/status\""), "{body}");
    for secret in ["a-secret-v1", "b-secret", "wrong-secret", TOKEN] {
        assert!(!body.contains(secret), "audit leaked {secret}");
    }
    assert!(
        !body.contains(&jx_api::auth::sha256_hex(b"a-secret-v1")),
        "audit leaked a digest"
    );
    // Scoped non-ADMIN token cannot read the audit log or reload.
    let (status, _) = request(addr, "GET", "/v1/admin/audit", Some("b-secret"), None);
    assert_eq!(status, 403);
    let (status, _) = request(
        addr,
        "POST",
        "/v1/admin/reload-config",
        Some("b-secret"),
        Some("{}"),
    );
    assert_eq!(status, 403);

    // Metrics expose the hardening counters.
    let (status, body) = request(addr, "GET", "/metrics", Some(TOKEN), None);
    assert_eq!(status, 200);
    assert!(
        body.contains("jx_rate_limited_total{scope=\"principal\"}"),
        "{body}"
    );
    assert!(
        body.contains("jx_rate_limited_total{scope=\"auth\"}"),
        "{body}"
    );
    assert!(body.contains("jx_audit_entries"), "{body}");

    // agent-b opens a session; then the config file revokes agent-b
    // and rotates agent-a's credential.
    let (status, body) = request(
        addr,
        "POST",
        "/v1/sessions",
        Some("b-secret"),
        Some(r#"{"permission":"READ"}"#),
    );
    assert_eq!(status, 201, "{body}");
    let b_session = body
        .split("\"id\":\"")
        .nth(1)
        .and_then(|s| s.split('"').next())
        .expect("session id")
        .to_string();

    cfg.api_tokens = vec![token("agent-a", "a-secret-v2", Some(2))];
    std::fs::write(&config_path, serde_json::to_string(&cfg).unwrap()).unwrap();
    let (status, body) = request(
        addr,
        "POST",
        "/v1/admin/reload-config",
        Some(TOKEN),
        Some("{}"),
    );
    assert_eq!(status, 200, "{body}");
    assert!(body.contains("\"revoked\":[\"agent-b\"]"), "{body}");
    assert!(body.contains("\"rotated\":[\"agent-a\"]"), "{body}");
    assert!(body.contains("\"sessions_closed\":1"), "{body}");

    // Revocation/rotation are live: old credentials die, new works,
    // revoked principal's session is gone.
    // Auth-failure bucket refills 1/3s; wait so these read as 403,
    // not the brake's 429.
    std::thread::sleep(Duration::from_millis(3200));
    let (status, _) = request(addr, "GET", "/v1/status", Some("b-secret"), None);
    assert_eq!(status, 403, "revoked token rejected");
    std::thread::sleep(Duration::from_millis(3200));
    let (status, _) = request(addr, "GET", "/v1/status", Some("a-secret-v1"), None);
    assert_eq!(status, 403, "rotated-out token rejected");
    let (status, body) = request(addr, "GET", "/v1/sessions", Some(TOKEN), None);
    assert_eq!(status, 200);
    assert!(!body.contains(&b_session), "revoked session closed: {body}");
    std::thread::sleep(Duration::from_millis(3200));
    let (status, _) = request(addr, "GET", "/v1/status", Some("a-secret-v2"), None);
    assert_eq!(status, 200, "rotated-in token works");

    // Broken edit: reload conflicts and the live config is kept.
    std::fs::write(&config_path, "{not json").unwrap();
    let (status, body) = request(
        addr,
        "POST",
        "/v1/admin/reload-config",
        Some(TOKEN),
        Some("{}"),
    );
    assert_eq!(status, 409, "{body}");
    std::thread::sleep(Duration::from_millis(3200));
    let (status, _) = request(addr, "GET", "/v1/status", Some("a-secret-v2"), None);
    assert_eq!(status, 200, "previous configuration kept after bad reload");

    // Trusted-proxy HTTPS guard, enabled by reload: a trusted peer
    // reporting plain http is refused; https passes; no header
    // (direct local call) passes.
    cfg.require_forwarded_https = true;
    std::fs::write(&config_path, serde_json::to_string(&cfg).unwrap()).unwrap();
    let (status, _) = request(
        addr,
        "POST",
        "/v1/admin/reload-config",
        Some(TOKEN),
        Some("{}"),
    );
    assert_eq!(status, 200);
    let (status, _) = request_headers(
        addr,
        "GET",
        "/v1/status",
        Some(TOKEN),
        "X-Forwarded-Proto: http\r\nX-Forwarded-For: 203.0.113.7\r\n",
        None,
    );
    assert_eq!(status, 403, "forwarded http refused");
    let (status, _) = request_headers(
        addr,
        "GET",
        "/v1/status",
        Some(TOKEN),
        "X-Forwarded-Proto: https\r\nX-Forwarded-For: 203.0.113.7\r\n",
        None,
    );
    assert_eq!(status, 200, "forwarded https passes");
    let (status, _) = request(addr, "GET", "/v1/status", Some(TOKEN), None);
    assert_eq!(status, 200, "direct local call unaffected");

    let _ = std::fs::remove_dir_all(&dir);
}

/// Remote MCP (Streamable HTTP) against real Chromium: lifecycle,
/// session ids, scoped confinement identical to REST, origin/auth
/// rejection, SSE answer shape, rate limiting, disabled flag.
#[test]
#[cfg_attr(
    target_os = "windows",
    ignore = "session info CDP round trip hangs on Windows"
)]
fn remote_mcp_streamable_http() {
    let Some(b) = browser("remote-mcp") else {
        return;
    };
    let scoped = jx_core::ApiTokenConfig {
        name: "agent-a".into(),
        token_sha256: jx_api::auth::sha256_hex(b"scoped-secret"),
        permission: "READ".into(),
        max_sessions: Some(1),
        allowed_domains: vec![],
        session_ttl_seconds: Some(600),
        max_actions_per_session: None,
        max_snapshot_bytes_per_session: None,
        rate_limit_per_minute: None,
        rate_limit_burst: None,
    };
    let server = start_server_tokens(b, Some(TOKEN), vec![scoped]);
    let addr = server.addr;

    // One MCP POST; returns (status, raw response).
    let mcp = |token: Option<&str>, session: Option<&str>, extra: &str, body: &str| {
        let mut headers = String::from("Accept: application/json, text/event-stream\r\n");
        if let Some(s) = session {
            headers.push_str(&format!("Mcp-Session-Id: {s}\r\n"));
            headers.push_str("MCP-Protocol-Version: 2025-06-18\r\n");
        }
        headers.push_str(extra);
        request_headers(addr, "POST", "/mcp", token, &headers, Some(body))
    };
    let body_of = |raw: &str| {
        raw.split_once("\r\n\r\n")
            .map(|(_, b)| b.to_string())
            .unwrap_or_default()
    };
    let session_of = |raw: &str| {
        raw.lines()
            .find(|l| l.to_ascii_lowercase().starts_with("mcp-session-id:"))
            .and_then(|l| l.split_once(':'))
            .map(|(_, v)| v.trim().to_string())
            .expect("Mcp-Session-Id header")
    };
    let init = r#"{"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":"2025-06-18","capabilities":{},"clientInfo":{"name":"test","version":"0"}}}"#;
    let initialized = r#"{"jsonrpc":"2.0","method":"notifications/initialized"}"#;

    // Unauthenticated: 401 + bearer challenge (not REST's 403).
    let (status, raw) = mcp(None, None, "", init);
    assert_eq!(status, 401, "{raw}");
    assert!(
        raw.to_ascii_lowercase()
            .contains("www-authenticate: bearer"),
        "{raw}"
    );
    let (status, _) = mcp(Some("wrong"), None, "", init);
    assert_eq!(status, 401);

    // DNS-rebinding protection: a foreign Origin is refused.
    let (status, raw) = mcp(Some(TOKEN), None, "Origin: https://evil.example\r\n", init);
    assert_eq!(status, 403, "{raw}");

    // Operator initialize issues a session id.
    let (status, raw) = mcp(Some(TOKEN), None, "", init);
    assert_eq!(status, 200, "{raw}");
    assert!(
        body_of(&raw).contains("\"protocolVersion\":\"2025-06-18\""),
        "{raw}"
    );
    let op_session = session_of(&raw);

    // Requests before notifications/initialized are refused; ping is not.
    let (status, _) = mcp(
        Some(TOKEN),
        Some(&op_session),
        "",
        r#"{"jsonrpc":"2.0","id":2,"method":"tools/list"}"#,
    );
    assert_eq!(status, 400);
    let (status, raw) = mcp(
        Some(TOKEN),
        Some(&op_session),
        "",
        r#"{"jsonrpc":"2.0","id":2,"method":"ping"}"#,
    );
    assert_eq!(status, 200, "{raw}");

    let (status, _) = mcp(Some(TOKEN), Some(&op_session), "", initialized);
    assert_eq!(status, 202);

    // tools/list: the full catalog.
    let (status, raw) = mcp(
        Some(TOKEN),
        Some(&op_session),
        "",
        r#"{"jsonrpc":"2.0","id":3,"method":"tools/list"}"#,
    );
    assert_eq!(status, 200, "{raw}");
    let listed: serde_json::Value = serde_json::from_str(&body_of(&raw)).unwrap();
    assert_eq!(listed["result"]["tools"].as_array().unwrap().len(), 97);

    // Batching was removed in 2025-06-18.
    let (status, raw) = mcp(Some(TOKEN), Some(&op_session), "", "[]");
    assert_eq!(status, 400, "{raw}");
    assert!(body_of(&raw).contains("batching"), "{raw}");

    // Unsupported protocol-version header.
    let (status, _) = request_headers(
        addr,
        "POST",
        "/mcp",
        Some(TOKEN),
        &format!("Mcp-Session-Id: {op_session}\r\nMCP-Protocol-Version: 1999-01-01\r\n"),
        Some(r#"{"jsonrpc":"2.0","id":4,"method":"ping"}"#),
    );
    assert_eq!(status, 400);

    // No standalone SSE stream is offered.
    let (status, _) = request_headers(
        addr,
        "GET",
        "/mcp",
        Some(TOKEN),
        "Accept: text/event-stream\r\n",
        None,
    );
    assert_eq!(status, 405);

    // SSE-only Accept gets a single-event stream answer.
    let (status, raw) = request_headers(
        addr,
        "POST",
        "/mcp",
        Some(TOKEN),
        &format!(
            "Accept: text/event-stream\r\nMcp-Session-Id: {op_session}\r\nMCP-Protocol-Version: 2025-06-18\r\n"
        ),
        Some(r#"{"jsonrpc":"2.0","id":5,"method":"ping"}"#),
    );
    assert_eq!(status, 200, "{raw}");
    assert!(raw.contains("text/event-stream"), "{raw}");
    assert!(body_of(&raw).starts_with("event: message\ndata: "), "{raw}");

    // Full tool flow: launch, navigate, snapshot, close.
    let call = |token: &str, session: &str, id: u64, name: &str, args: serde_json::Value| {
        let body = serde_json::json!({
            "jsonrpc": "2.0", "id": id, "method": "tools/call",
            "params": { "name": name, "arguments": args },
        })
        .to_string();
        let (status, raw) = mcp(Some(token), Some(session), "", &body);
        assert_eq!(status, 200, "{name}: {raw}");
        serde_json::from_str::<serde_json::Value>(&body_of(&raw)).unwrap()
    };
    let text_of = |v: &serde_json::Value| {
        v["result"]["content"][0]["text"]
            .as_str()
            .unwrap_or_default()
            .to_string()
    };
    let launched = call(
        TOKEN,
        &op_session,
        6,
        "browser_launch",
        serde_json::json!({ "permission": "ADMIN" }),
    );
    let sid: serde_json::Value = serde_json::from_str(&text_of(&launched)).unwrap();
    let sid = sid["session_id"].as_str().unwrap().to_string();
    let nav = call(
        TOKEN,
        &op_session,
        7,
        "browser_navigate",
        serde_json::json!({ "session_id": sid, "url": "data:text/html,<title>Remote</title><h1>Hello remote</h1><button>Go</button>" }),
    );
    assert!(text_of(&nav).contains("Remote"), "{nav}");
    let snap = call(
        TOKEN,
        &op_session,
        8,
        "browser_get_compact_page",
        serde_json::json!({ "session_id": sid }),
    );
    assert!(text_of(&snap).contains("Go"), "{snap}");
    let closed = call(
        TOKEN,
        &op_session,
        9,
        "browser_close",
        serde_json::json!({ "session_id": sid }),
    );
    assert_eq!(closed["result"]["isError"], false, "{closed}");

    // DELETE terminates; reuse answers 404 (re-initialize).
    let (status, _) = request_headers(
        addr,
        "DELETE",
        "/mcp",
        Some(TOKEN),
        &format!("Mcp-Session-Id: {op_session}\r\n"),
        None,
    );
    assert_eq!(status, 204);
    let (status, _) = mcp(
        Some(TOKEN),
        Some(&op_session),
        "",
        r#"{"jsonrpc":"2.0","id":10,"method":"ping"}"#,
    );
    assert_eq!(status, 404);

    // Scoped token: same confinement as REST.
    let (status, raw) = mcp(Some("scoped-secret"), None, "", init);
    assert_eq!(status, 200, "{raw}");
    let scoped_session = session_of(&raw);
    let (status, _) = mcp(
        Some("scoped-secret"),
        Some(&scoped_session),
        "",
        initialized,
    );
    assert_eq!(status, 202);
    // Ceiling: READ token cannot launch ADMIN.
    let denied = call(
        "scoped-secret",
        &scoped_session,
        11,
        "browser_launch",
        serde_json::json!({ "permission": "ADMIN" }),
    );
    assert_eq!(denied["result"]["isError"], true, "{denied}");
    assert!(text_of(&denied).contains("ceiling"), "{denied}");
    // Owner forcing: cannot launch for another owner.
    let denied = call(
        "scoped-secret",
        &scoped_session,
        12,
        "browser_launch",
        serde_json::json!({ "owner": "agent-b", "permission": "READ" }),
    );
    assert_eq!(denied["result"]["isError"], true, "{denied}");
    // Admin tools are gated like REST /v1/admin/*.
    let denied = call(
        "scoped-secret",
        &scoped_session,
        13,
        "browser_get_audit_log",
        serde_json::json!({}),
    );
    assert_eq!(denied["result"]["isError"], true, "{denied}");
    // Within scope: READ session, owned by the token name.
    let launched = call(
        "scoped-secret",
        &scoped_session,
        14,
        "browser_launch",
        serde_json::json!({ "permission": "READ" }),
    );
    assert_eq!(launched["result"]["isError"], false, "{launched}");
    let scoped_sid: serde_json::Value = serde_json::from_str(&text_of(&launched)).unwrap();
    let scoped_sid = scoped_sid["session_id"].as_str().unwrap().to_string();
    // Session quota: max_sessions=1.
    let denied = call(
        "scoped-secret",
        &scoped_session,
        15,
        "browser_launch",
        serde_json::json!({ "permission": "READ" }),
    );
    assert_eq!(denied["result"]["isError"], true, "{denied}");
    assert!(text_of(&denied).contains("quota"), "{denied}");
    // Status lists only its own sessions.
    let status_all = call(
        "scoped-secret",
        &scoped_session,
        16,
        "browser_get_status",
        serde_json::json!({}),
    );
    let listed: serde_json::Value = serde_json::from_str(&text_of(&status_all)).unwrap();
    let owners: Vec<&str> = listed
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|s| s["owner"].as_str())
        .collect();
    assert_eq!(owners, vec!["agent-a"], "{listed}");
    // Another principal cannot ride this MCP session id.
    let (status, _) = mcp(
        Some(TOKEN),
        Some(&scoped_session),
        "",
        r#"{"jsonrpc":"2.0","id":17,"method":"ping"}"#,
    );
    assert_eq!(status, 404);
    // Close needs ManageSession (ADMIN); a READ session cannot close
    // itself — the operator closes it, as over REST.
    let (status, _) = request(
        addr,
        "DELETE",
        &format!("/v1/sessions/{scoped_sid}"),
        Some(TOKEN),
        None,
    );
    assert_eq!(status, 200);

    // Audit covers the remote surface, content-free.
    let (status, body) = request(addr, "GET", "/v1/admin/audit?limit=200", Some(TOKEN), None);
    assert_eq!(status, 200);
    assert!(body.contains("mcp-http"), "{body}");
    assert!(body.contains("browser_launch"), "{body}");
    assert!(!body.contains("scoped-secret"), "no credential in audit");
    drop(server);

    // Rate limiting: a scoped token with burst 2 is refused on the
    // third MCP request, exactly like REST.
    let Some(b) = browser("remote-mcp-rate") else {
        return;
    };
    let limited = jx_core::ApiTokenConfig {
        name: "agent-limited".into(),
        token_sha256: jx_api::auth::sha256_hex(b"limited-secret"),
        permission: "READ".into(),
        max_sessions: None,
        allowed_domains: vec![],
        session_ttl_seconds: None,
        max_actions_per_session: None,
        max_snapshot_bytes_per_session: None,
        rate_limit_per_minute: Some(60),
        rate_limit_burst: Some(2),
    };
    let server = start_server_tokens(b, Some(TOKEN), vec![limited]);
    let addr = server.addr;
    let (status, raw) = request_headers(
        addr,
        "POST",
        "/mcp",
        Some("limited-secret"),
        "Accept: application/json, text/event-stream\r\n",
        Some(init),
    );
    assert_eq!(status, 200, "{raw}");
    let limited_session = session_of(&raw);
    let (status, _) = request_headers(
        addr,
        "POST",
        "/mcp",
        Some("limited-secret"),
        &format!("Mcp-Session-Id: {limited_session}\r\n"),
        Some(initialized),
    );
    assert_eq!(status, 202);
    let (status, raw) = request_headers(
        addr,
        "POST",
        "/mcp",
        Some("limited-secret"),
        &format!("Mcp-Session-Id: {limited_session}\r\n"),
        Some(r#"{"jsonrpc":"2.0","id":2,"method":"ping"}"#),
    );
    assert_eq!(status, 429, "{raw}");
    assert!(raw.to_ascii_lowercase().contains("retry-after"), "{raw}");
    drop(server);

    // Disabled in config: the endpoint is gone (404 after auth).
    let Some(b) = browser("remote-mcp-off") else {
        return;
    };
    let cfg = jx_core::BrowserConfig {
        mcp_http_enabled: false,
        ..Default::default()
    };
    let server = start_server_config(
        b,
        Some(TOKEN),
        cfg,
        std::env::temp_dir().join("jx-remote-mcp-off.json"),
    );
    let (status, raw) = request_headers(
        server.addr,
        "POST",
        "/mcp",
        Some(TOKEN),
        "Accept: application/json, text/event-stream\r\n",
        Some(init),
    );
    assert_eq!(status, 404, "{raw}");
    assert!(body_of(&raw).contains("mcp_http_enabled"), "{raw}");
}
