//! End-to-end test of the shipped `jx-browser` binary over MCP stdio.
//!
//! Locates the binary at `$JX_BROWSER_BIN` or `target/debug/jx-browser`,
//! speaks newline-delimited JSON-RPC to it, launches a real session against
//! the local Chromium, drives a locally served page, and closes everything.
//!
//! Skips with a clear message when the binary or Chromium is unavailable.

use serde_json::{json, Value};
use std::io::{BufRead, BufReader, Read, Write};
use std::net::TcpListener;
use std::process::{Child, ChildStdin, ChildStdout, Command, Stdio};

struct Mcp {
    child: Child,
    stdin: Option<ChildStdin>,
    stdout: BufReader<ChildStdout>,
    next_id: u64,
}

impl Mcp {
    fn start(bin: &std::path::Path, chromium: &std::path::Path, config: &std::path::Path) -> Self {
        let mut child = Command::new(bin)
            .arg("mcp")
            .arg("start")
            .env("JX_BROWSER_EXECUTABLE", chromium)
            .env("JX_BROWSER_NO_SANDBOX", "1")
            .env("JX_BROWSER_CONFIG", config)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .expect("spawn jx-browser mcp");
        let stdin = child.stdin.take().expect("stdin");
        let stdout = BufReader::new(child.stdout.take().expect("stdout"));
        Self {
            child,
            stdin: Some(stdin),
            stdout,
            next_id: 1,
        }
    }

    fn request(&mut self, method: &str, params: Value) -> Value {
        let id = self.next_id;
        self.next_id += 1;
        let msg = json!({ "jsonrpc": "2.0", "id": id, "method": method, "params": params });
        let stdin = self.stdin.as_mut().expect("stdin open");
        writeln!(stdin, "{msg}").expect("write");
        stdin.flush().expect("flush");
        loop {
            let mut line = String::new();
            self.stdout.read_line(&mut line).expect("read");
            assert!(!line.is_empty(), "server closed the connection");
            let value: Value = serde_json::from_str(&line).expect("json");
            if value.get("id").and_then(Value::as_u64) == Some(id) {
                return value;
            }
        }
    }

    fn notify(&mut self, method: &str, params: Value) {
        let msg = json!({ "jsonrpc": "2.0", "method": method, "params": params });
        let stdin = self.stdin.as_mut().expect("stdin open");
        writeln!(stdin, "{msg}").expect("write");
        stdin.flush().expect("flush");
    }

    fn call_tool(&mut self, name: &str, args: Value) -> (Vec<Value>, bool) {
        let reply = self.request("tools/call", json!({ "name": name, "arguments": args }));
        let result = &reply["result"];
        (
            result["content"].as_array().cloned().unwrap_or_default(),
            result["isError"].as_bool().unwrap_or(false),
        )
    }
}

impl Drop for Mcp {
    fn drop(&mut self) {
        // Closing stdin is the protocol's shutdown signal: the server exits its
        // loop and drops the browser manager, which shuts Chromium down. Only
        // escalate to a kill if that does not finish promptly.
        drop(self.stdin.take());
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
        while std::time::Instant::now() < deadline {
            if let Ok(Some(_)) = self.child.try_wait() {
                return;
            }
            std::thread::sleep(std::time::Duration::from_millis(50));
        }
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

fn bin_path() -> Option<std::path::PathBuf> {
    if let Some(p) = std::env::var_os("JX_BROWSER_BIN") {
        let p = std::path::PathBuf::from(p);
        return p.is_file().then_some(p);
    }
    let here = std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR"));
    for rel in [
        "../../target/debug/jx-browser",
        "../../target/release/jx-browser",
    ] {
        let p = here.join(rel);
        if p.is_file() {
            return Some(p);
        }
    }
    None
}

fn chromium_path() -> Option<std::path::PathBuf> {
    if let Some(p) = std::env::var_os("JX_BROWSER_EXECUTABLE") {
        return Some(std::path::PathBuf::from(p));
    }
    let home = std::env::var_os("HOME")?;
    let cache = std::path::PathBuf::from(home).join(".cache/ms-playwright");
    let mut dirs: Vec<(u64, std::path::PathBuf)> = std::fs::read_dir(cache)
        .ok()?
        .flatten()
        .filter_map(|e| {
            let name = e.file_name().to_string_lossy().to_string();
            let rev: u64 = name.strip_prefix("chromium-")?.parse().ok()?;
            Some((rev, e.path()))
        })
        .collect();
    dirs.sort_by_key(|d| std::cmp::Reverse(d.0));
    dirs.into_iter()
        .map(|(_, d)| d.join("chrome-linux64/chrome"))
        .find(|p| p.is_file())
}

fn serve(body: &'static str) -> String {
    let listener = TcpListener::bind(("127.0.0.1", 0)).expect("bind");
    let addr = listener.local_addr().expect("addr");
    std::thread::spawn(move || {
        for stream in listener.incoming() {
            let Ok(mut stream) = stream else { break };
            let mut buf = [0u8; 4096];
            let _ = stream.read(&mut buf);
            let resp = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: text/html\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                body.len(),
                body
            );
            let _ = stream.write_all(resp.as_bytes());
        }
    });
    format!("http://{addr}/")
}

#[test]
fn mcp_stdio_end_to_end() {
    if std::env::var("JX_SKIP_BROWSER_TESTS").is_ok_and(|v| v == "1") {
        eprintln!("SKIP: JX_SKIP_BROWSER_TESTS=1");
        return;
    }
    let Some(bin) = bin_path() else {
        if std::env::var("JX_REQUIRE_BROWSER").is_ok_and(|v| v == "1") {
            panic!("SKIP: jx-browser binary not built (cargo build -p jx-browser) (JX_REQUIRE_BROWSER=1)");
        }
        eprintln!("SKIP: jx-browser binary not built (cargo build -p jx-browser)");
        return;
    };
    let Some(chromium) = chromium_path() else {
        if std::env::var("JX_REQUIRE_BROWSER").is_ok_and(|v| v == "1") {
            panic!("SKIP: no Chromium available (JX_REQUIRE_BROWSER=1)");
        }
        eprintln!("SKIP: no Chromium available");
        return;
    };
    // No public internet or DNS: both pages are served locally. Only the
    // first is allowlisted (via the config file the MCP server now honors);
    // the second stays blocked by the default private-address policy.
    let allowed_url = serve(
        "<!doctype html><html><head><title>MCP E2E</title></head><body><h1>MCP E2E</h1><button id='b' onclick=\"document.title='Pressed'\">Press</button><a href='/more'>More</a><iframe name='kid' width='300' height='120' srcdoc='&lt;p&gt;kid-content&lt;/p&gt;&lt;input id=&quot;kn&quot;&gt;&lt;button id=&quot;kb&quot; onclick=&quot;document.getElementById(&apos;ko&apos;).innerText=&apos;kid:&apos;+document.getElementById(&apos;kn&apos;).value&quot;&gt;Kid Go&lt;/button&gt;&lt;div id=&quot;ko&quot;&gt;&lt;/div&gt;'></iframe><input id='up' type='file' style='display:none'><input id='cb' type='checkbox'><select id='sel'><option value='a'>Alpha</option><option value='b'>Beta</option></select><div id='src' draggable='true' style='width:100px;height:50px;position:absolute;left:20px;top:220px;background:#cde'>drag</div><div id='dst' style='width:140px;height:70px;position:absolute;left:300px;top:220px;background:#dec'>drop</div><script>document.getElementById('up').addEventListener('change',e=>{document.title='up:'+e.target.files[0].name});document.getElementById('b').addEventListener('dblclick',()=>{document.title='Doubled'});const d=document.getElementById('dst');d.addEventListener('dragover',e=>e.preventDefault());d.addEventListener('drop',e=>{e.preventDefault();document.title='Dropped'});</script></body></html>",
    );
    let blocked_url = serve("<!doctype html><title>Blocked</title><h1>Blocked</h1>");
    let config =
        std::env::temp_dir().join(format!("jx-browser-mcp-e2e-{}.json", std::process::id()));
    std::fs::write(
        &config,
        json!({ "network": { "allow_private_urls": [allowed_url] } }).to_string(),
    )
    .expect("write config");
    let mut mcp = Mcp::start(&bin, &chromium, &config);

    // Handshake.
    let init = mcp.request(
        "initialize",
        json!({ "protocolVersion": "2025-06-18", "capabilities": {}, "clientInfo": { "name": "it", "version": "0" } }),
    );
    assert_eq!(init["result"]["serverInfo"]["name"], "jx-browser");
    mcp.notify("notifications/initialized", json!({}));

    // Tool catalog.
    let tools = mcp.request("tools/list", json!({}));
    let names: Vec<&str> = tools["result"]["tools"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|t| t["name"].as_str())
        .collect();
    for required in [
        "browser_launch",
        "browser_navigate",
        "browser_click",
        "browser_screenshot",
        "browser_get_interactive_elements",
        "browser_double_click",
        "browser_select_option",
        "browser_check",
        "browser_uncheck",
        "browser_upload_files",
        "browser_drag_and_drop",
        "browser_list_frames",
        "browser_wait_for_frame",
    ] {
        assert!(names.contains(&required), "missing {required}");
    }

    // Launch a session with INTERACT permission.
    let (content, is_error) = mcp.call_tool(
        "browser_launch",
        json!({ "owner": "e2e", "permission": "ADMIN" }),
    );
    assert!(!is_error, "launch failed: {content:?}");
    let session_id = content[0]["text"].as_str().unwrap();
    let session_id: Value = serde_json::from_str(session_id).unwrap();
    let session_id = session_id["session_id"].as_str().unwrap().to_string();

    // A loopback page that is not allowlisted must still be denied...
    let (content, is_error) = mcp.call_tool(
        "browser_navigate",
        json!({ "session_id": session_id, "url": blocked_url }),
    );
    assert!(
        is_error,
        "non-allowlisted loopback navigation must be blocked: {content:?}"
    );
    let message = content[0]["text"].as_str().unwrap();
    assert!(message.contains("private"), "clear reason: {message}");

    // ...while the allowlisted local page works, with no internet involved.
    let (content, is_error) = mcp.call_tool(
        "browser_navigate",
        json!({ "session_id": session_id, "url": allowed_url }),
    );
    assert!(!is_error, "navigate failed: {content:?}");
    let nav: Value = serde_json::from_str(content[0]["text"].as_str().unwrap()).unwrap();
    assert!(nav["title"].as_str().unwrap().contains("MCP E2E"));

    // Inspect.
    let (content, is_error) = mcp.call_tool(
        "browser_get_interactive_elements",
        json!({ "session_id": session_id }),
    );
    assert!(!is_error);
    let elements: Value = serde_json::from_str(content[0]["text"].as_str().unwrap()).unwrap();
    assert!(
        elements.as_array().map(|a| !a.is_empty()).unwrap_or(false),
        "links found: {elements}"
    );

    // Screenshot: an image content block with base64 PNG data.
    let (content, is_error) =
        mcp.call_tool("browser_screenshot", json!({ "session_id": session_id }));
    assert!(!is_error);
    assert_eq!(content[0]["type"], "image");
    assert_eq!(content[0]["mimeType"], "image/png");
    let data = content[0]["data"].as_str().unwrap();
    assert!(data.starts_with("iVBORw0KG"), "PNG base64 prefix");

    // Form/action tools: upload (hidden input), check/uncheck, select,
    // double-click, drag-and-drop. Session is ADMIN, covering the
    // DOWNLOAD permission upload requires.
    let upload = std::env::temp_dir().join(format!("jx-mcp-upload-{}.txt", std::process::id()));
    std::fs::write(&upload, b"mcp upload").unwrap();
    let (content, is_error) = mcp.call_tool(
        "browser_upload_files",
        json!({ "session_id": session_id, "locator": { "css": "#up" },
                "files": [upload.to_string_lossy()] }),
    );
    assert!(!is_error, "upload failed: {content:?}");
    for (tool, args) in [
        ("browser_check", json!({ "locator": { "css": "#cb" } })),
        ("browser_uncheck", json!({ "locator": { "css": "#cb" } })),
        (
            "browser_select_option",
            json!({ "locator": { "css": "#sel" }, "value": "Beta" }),
        ),
        (
            "browser_double_click",
            json!({ "locator": { "css": "#b" } }),
        ),
        (
            "browser_drag_and_drop",
            json!({ "source": { "css": "#src" }, "target": { "css": "#dst" } }),
        ),
    ] {
        let mut args = args;
        args["session_id"] = json!(session_id);
        let (content, is_error) = mcp.call_tool(tool, args);
        assert!(!is_error, "{tool} failed: {content:?}");
    }
    let _ = std::fs::remove_file(&upload);

    // Frames: list, wait, fill + click inside the srcdoc iframe.
    let (content, is_error) = mcp.call_tool(
        "browser_wait_for_frame",
        json!({ "session_id": session_id, "url_pattern": "srcdoc" }),
    );
    assert!(!is_error, "wait_for_frame failed: {content:?}");
    let (content, is_error) =
        mcp.call_tool("browser_list_frames", json!({ "session_id": session_id }));
    assert!(!is_error, "list_frames failed: {content:?}");
    let listing: Value = serde_json::from_str(content[0]["text"].as_str().unwrap()).unwrap();
    let kid = listing["frames"]
        .as_array()
        .unwrap()
        .iter()
        .find(|f| f["name"] == "kid")
        .expect("kid frame listed")
        .clone();
    let kid_id = kid["id"].as_str().unwrap().to_string();
    let (content, is_error) = mcp.call_tool(
        "browser_fill",
        json!({ "session_id": session_id, "frame_id": kid_id,
                "locator": { "css": "#kn" }, "text": "mcp" }),
    );
    assert!(!is_error, "frame fill failed: {content:?}");
    let (content, is_error) = mcp.call_tool(
        "browser_click",
        json!({ "session_id": session_id, "frame_id": kid_id,
                "locator": { "css": "#kb" } }),
    );
    assert!(!is_error, "frame click failed: {content:?}");
    let (content, is_error) = mcp.call_tool(
        "browser_extract_text",
        json!({ "session_id": session_id, "frame_id": kid_id, "selector": "#ko" }),
    );
    assert!(!is_error, "frame text failed: {content:?}");
    assert_eq!(content[0]["text"], "kid:mcp");

    // Close.
    let (_, is_error) = mcp.call_tool("browser_close", json!({ "session_id": session_id }));
    assert!(!is_error);

    // A closed session is gone.
    let (content, is_error) =
        mcp.call_tool("browser_get_status", json!({ "session_id": session_id }));
    assert!(is_error, "closed session must not exist: {content:?}");

    drop(mcp);
    let _ = std::fs::remove_file(&config);
}
