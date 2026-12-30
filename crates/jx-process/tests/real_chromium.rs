//! A real end-to-end test against the Chromium installed on this host.
//!
//! Spawns Chromium headless, connects over CDP, navigates to a local test
//! page served from a temporary directory, and verifies the title.

use jx_cdp::CdpConnection;
use jx_core::JxResult;
use jx_platform::discover_chromium;
use jx_process::{BrowserProcess, BrowserProcessOptions};
use std::io::{Read, Write};
use std::net::TcpListener;
use std::time::Duration;

/// Serve `body` as HTML on a loopback port; returns the URL.
///
/// Every connection is answered on its own thread: Chromium opens speculative
/// connections that send nothing, and a single-accept server would answer one
/// of those instead of the real page request (the page then shows an error
/// page whose title is the host).
fn serve_html(body: &'static str) -> String {
    let listener = TcpListener::bind(("127.0.0.1", 0)).expect("bind");
    let addr = listener.local_addr().expect("addr");
    std::thread::spawn(move || {
        for stream in listener.incoming().flatten() {
            std::thread::spawn(move || {
                let mut stream = stream;
                let mut buf = [0u8; 4096];
                let _ = stream.read(&mut buf);
                let response = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: text/html\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                    body.len(),
                    body
                );
                let _ = stream.write_all(response.as_bytes());
            });
        }
    });
    format!("http://{addr}/")
}

fn chromium_path() -> Option<std::path::PathBuf> {
    if std::env::var("JX_SKIP_BROWSER_TESTS").is_ok_and(|v| v == "1") {
        eprintln!("SKIP: JX_SKIP_BROWSER_TESTS=1");
        return None;
    }
    discover_chromium(None).ok().map(|c| c.path)
}

fn tmp_profile(name: &str) -> std::path::PathBuf {
    let dir = std::env::temp_dir().join(format!("jx-it-{name}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    dir
}

#[test]
fn spawn_navigate_and_read_title() -> JxResult<()> {
    let Some(binary) = chromium_path() else {
        if std::env::var("JX_REQUIRE_BROWSER").is_ok_and(|v| v == "1") {
            panic!("SKIP: no Chromium available (JX_REQUIRE_BROWSER=1)");
        }
        eprintln!("SKIP: no Chromium available");
        return Ok(());
    };
    let url = serve_html(
        "<html><head><title>JX Test Page</title></head><body><h1>Hello</h1></body></html>",
    );
    let profile = tmp_profile("title");
    let mut opts = BrowserProcessOptions::new(binary, &profile);
    opts.no_sandbox = true;
    opts.headless = true;
    let mut browser = BrowserProcess::spawn(&opts)?;
    assert!(browser.browser_version().contains("Chrome"));

    let targets = jx_cdp::http::list(browser.addr().expect("tcp addr"), Duration::from_secs(5))?;
    let page = targets
        .iter()
        .find(|t| t.target_type == "page")
        .ok_or_else(|| jx_core::JxError::not_found("no page target"))?;
    let target = jx_cdp::CdpTarget {
        id: page.id.clone(),
        target_type: page.target_type.clone(),
        url: page.url.clone(),
        title: page.title.clone(),
        web_socket_debugger_url: page.web_socket_debugger_url.clone(),
    };
    let mut conn = CdpConnection::connect_to_target(
        &target,
        browser.addr().expect("tcp addr"),
        Duration::from_secs(5),
    )?;
    conn.call("Page.enable", serde_json::json!({}))?;
    conn.call("Page.navigate", serde_json::json!({ "url": url }))?;
    conn.wait_event(&["Page.loadEventFired"], Duration::from_secs(15))?;
    let result = conn.call(
        "Runtime.evaluate",
        serde_json::json!({ "expression": "document.title", "returnByValue": true }),
    )?;
    assert_eq!(result["result"]["value"], "JX Test Page");

    // Resource accounting reads /proc and is Linux-only; other platforms
    // report it as unavailable rather than as zero usage.
    if cfg!(target_os = "linux") {
        let metrics = browser.metrics().expect("metrics on linux");
        assert!(metrics.rss_mb() > 10.0, "browser uses memory: {metrics:?}");
        assert!(metrics.processes >= 1);
    }

    conn.close();
    browser.shutdown(Duration::from_secs(5))?;
    let _ = std::fs::remove_dir_all(&profile);
    Ok(())
}

#[test]
fn shutdown_releases_the_process_group() -> JxResult<()> {
    let Some(binary) = chromium_path() else {
        if std::env::var("JX_REQUIRE_BROWSER").is_ok_and(|v| v == "1") {
            panic!("SKIP: no Chromium available (JX_REQUIRE_BROWSER=1)");
        }
        eprintln!("SKIP: no Chromium available");
        return Ok(());
    };
    let profile = tmp_profile("shutdown");
    let mut opts = BrowserProcessOptions::new(binary, &profile);
    opts.no_sandbox = true;
    let mut browser = BrowserProcess::spawn(&opts)?;
    let pid = browser.pid();
    assert!(browser.is_alive());
    browser.shutdown(Duration::from_secs(5))?;
    assert!(!browser.is_alive());
    // The whole group must be gone; shutdown already waits for this.
    assert!(
        !jx_platform::process_control::group_alive(pid),
        "browser process group still alive"
    );
    let _ = std::fs::remove_dir_all(&profile);
    Ok(())
}

#[test]
#[cfg(unix)]
fn pipe_transport_has_no_devtools_listener() -> JxResult<()> {
    let Some(binary) = chromium_path() else {
        if std::env::var("JX_REQUIRE_BROWSER").is_ok_and(|v| v == "1") {
            panic!("SKIP: no Chromium available (JX_REQUIRE_BROWSER=1)");
        }
        eprintln!("SKIP: no Chromium available");
        return Ok(());
    };
    let url =
        serve_html("<html><head><title>Pipe Page</title></head><body><h1>Pipe</h1></body></html>");
    let profile = tmp_profile("pipe");
    let mut opts = BrowserProcessOptions::new(binary, &profile);
    opts.no_sandbox = true;
    opts.headless = true;
    opts.transport = jx_core::CdpTransport::Pipe;
    let mut browser = BrowserProcess::spawn(&opts)?;
    assert!(browser.browser_version().contains("Chrome"));
    // The point of the transport: no DevTools TCP listener at all.
    assert_eq!(browser.addr(), None);
    assert_eq!(browser.transport(), jx_core::CdpTransport::Pipe);
    assert!(
        !profile.join("DevToolsActivePort").exists(),
        "pipe mode must not write DevToolsActivePort"
    );
    // Drive a page over the pipe: getTargets + flat attach.
    let hub = browser.pipe_hub().expect("pipe hub");
    let mut browser_conn = CdpConnection::from_pipe(hub.endpoint()?);
    let targets = browser_conn.call("Target.getTargets", serde_json::json!({}))?;
    let target_id = targets["targetInfos"]
        .as_array()
        .and_then(|infos| {
            infos
                .iter()
                .find(|t| t["type"] == "page")
                .and_then(|t| t["targetId"].as_str())
                .map(str::to_string)
        })
        .expect("page target");
    let mut page = CdpConnection::from_pipe(hub.endpoint()?);
    page.attach_flat(&target_id)?;
    page.call("Page.enable", serde_json::json!({}))?;
    page.call("Page.navigate", serde_json::json!({ "url": url }))?;
    page.wait_event(&["Page.loadEventFired"], Duration::from_secs(15))?;
    let result = page.call(
        "Runtime.evaluate",
        serde_json::json!({ "expression": "document.title", "returnByValue": true }),
    )?;
    assert_eq!(result["result"]["value"], "Pipe Page");
    browser.shutdown(Duration::from_secs(5))?;
    let _ = std::fs::remove_dir_all(&profile);
    Ok(())
}
