//! `jx-browser benchmark`: reproducible startup/memory/latency measurements
//! against the Chromium on this host.
//!
//! What is measured (and how):
//! - startup: wall time from spawn until the DevTools endpoint answers.
//! - idle RAM: RSS of the whole browser process tree after startup + settle.
//! - navigation latency: time for `Page.navigate` + load event, median of N.
//! - screenshot time: `Page.captureScreenshot` median of N.
//! - DOM extraction time: interactive snapshot median of N.
//! - click latency and compact-snapshot time/size: median of N.
//! - density: create+navigate 1/5/10 sessions, process vs context
//!   isolation, wall time + summed RSS (shared RSS split per context).
//!
//! Outputs JSON (and prints a table). Numbers are only meaningful for this
//! host and this Chromium build; the JSON records both.

use jx_core::JxResult;
use jx_session::browser::Browser;
use jx_session::BrowserHandle;
use serde_json::json;
use std::io::{Read, Write};
use std::net::TcpListener;
use std::process::ExitCode;
use std::time::{Duration, Instant};

fn median(mut v: Vec<f64>) -> f64 {
    if v.is_empty() {
        return 0.0;
    }
    v.sort_by(|a, b| a.partial_cmp(b).unwrap());
    let mid = v.len() / 2;
    if v.len() % 2 == 0 {
        (v[mid - 1] + v[mid]) / 2.0
    } else {
        v[mid]
    }
}

fn serve(body: &'static str) -> String {
    let listener = TcpListener::bind(("127.0.0.1", 0)).expect("bind");
    let addr = listener.local_addr().expect("addr");
    std::thread::spawn(move || {
        for stream in listener.incoming() {
            let Ok(mut stream) = stream else { break };
            let mut buf = [0u8; 4096];
            let _ = stream.read(&mut buf);
            let response = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: text/html\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                body.len(),
                body
            );
            let _ = stream.write_all(response.as_bytes());
        }
    });
    format!("http://{addr}/")
}

const PAGE: &str = r#"<!doctype html><html><head><title>Bench</title></head><body>
<h1>Benchmark page</h1>
<form><input name="a" placeholder="a"><button id="counter" type="button" onclick="this.textContent=+this.textContent+1">0</button><select><option>1</option></select></form>
<div id="list"></div>
<script>
  const list = document.getElementById('list');
  for (let i = 0; i < 300; i++) {
    const d = document.createElement('div');
    d.innerHTML = '<a href="/x' + i + '">link ' + i + '</a> <button>btn ' + i + '</button>';
    list.appendChild(d);
  }
</script></body></html>"#;

fn p50_ms(samples: &[Duration]) -> f64 {
    median(samples.iter().map(|d| d.as_secs_f64() * 1000.0).collect())
}

pub fn run(args: &[String]) -> JxResult<ExitCode> {
    super::validate_flags(
        args,
        &["--json", "--rounds", "--executable"],
        &["--no-sandbox"],
    )?;
    let json_out = args
        .iter()
        .position(|a| a == "--json")
        .and_then(|i| args.get(i + 1))
        .cloned();
    let rounds: usize = args
        .iter()
        .position(|a| a == "--rounds")
        .and_then(|i| args.get(i + 1))
        .and_then(|v| v.parse().ok())
        .unwrap_or(5);

    let mut cfg = super::load_config()?;
    if args.iter().any(|a| a == "--no-sandbox") {
        cfg.no_sandbox = true;
    }
    if let Some(exe) = args
        .iter()
        .position(|a| a == "--executable")
        .and_then(|i| args.get(i + 1))
    {
        cfg.executable = Some(std::path::PathBuf::from(exe));
    }
    let binary = super::chromium_binary(&cfg)?;
    let url = serve(PAGE);
    let mut result = serde_json::Map::new();
    result.insert(
        "generated_at".into(),
        json!(std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_secs())
            .unwrap_or(0)),
    );
    result.insert(
        "platform".into(),
        json!(format!(
            "{} {}",
            jx_platform::Platform::current().as_str(),
            jx_platform::Platform::current().arch()
        )),
    );
    result.insert("chromium".into(), json!(binary.path.display().to_string()));

    // --- startup + idle RAM per runtime profile ---
    // Lightweight may run the Chromium headless shell; full always runs the
    // full browser. Both are measured identically so the comparison is fair.
    let mut mode_results = serde_json::Map::new();
    for mode in [
        jx_core::BrowserMode::Lightweight,
        jx_core::BrowserMode::Full,
    ] {
        let mut startups = Vec::new();
        let mut idle_rss = Vec::new();
        for round in 0..rounds {
            let started = Instant::now();
            let paths = jx_session::browser::paths_at(std::env::temp_dir().join(format!(
                "jx-bench-{}-{round}-{}",
                mode.as_str(),
                std::process::id()
            )));
            let handle = BrowserHandle {
                binary: binary.clone(),
                paths,
                no_sandbox: cfg.no_sandbox,
                optimization: cfg.optimization.clone(),
                policy: jx_network::NavigationPolicy::new(jx_core::NetworkPolicy {
                    block_private_addresses: false,
                    ..Default::default()
                }),
                navigation_timeout: Duration::from_secs(30),
                action_timeout: Duration::from_secs(10),
                default_mode: mode,
                headless_shell: None,
                extra_args: Vec::new(),
                transport: jx_core::CdpTransport::Tcp,
            };
            let browser = Browser::new(handle)?;
            let _session = browser.new_session("bench")?;
            startups.push(started.elapsed());
            std::thread::sleep(Duration::from_millis(500));
            let usage = browser
                .usages()
                .into_iter()
                .next()
                .unwrap_or(jx_resource::SessionUsage {
                    rss_mb: 0.0,
                    idle: Duration::ZERO,
                    suspended: false,
                });
            idle_rss.push(usage.rss_mb);
            browser.shutdown();
        }
        mode_results.insert(
            mode.as_str().to_string(),
            json!({ "startup_ms_p50": p50_ms(&startups), "idle_rss_mb_p50": median(idle_rss) }),
        );
    }
    result.insert("by_mode".into(), serde_json::Value::Object(mode_results));

    let mut startups = Vec::new();
    let mut idle_rss = Vec::new();
    for round in 0..rounds {
        let started = Instant::now();
        let paths = jx_session::browser::paths_at(
            std::env::temp_dir().join(format!("jx-bench-{round}-{}", std::process::id())),
        );
        let handle = BrowserHandle {
            binary: binary.clone(),
            paths,
            no_sandbox: cfg.no_sandbox,
            optimization: cfg.optimization.clone(),
            policy: jx_network::NavigationPolicy::new(jx_core::NetworkPolicy {
                block_private_addresses: false,
                ..Default::default()
            }),
            navigation_timeout: Duration::from_secs(30),
            action_timeout: Duration::from_secs(10),
            default_mode: jx_core::BrowserMode::Lightweight,
            headless_shell: None,
            extra_args: Vec::new(),
            transport: jx_core::CdpTransport::Tcp,
        };
        let browser = Browser::new(handle)?;
        let _session = browser.new_session("bench")?;
        startups.push(started.elapsed());
        // Let the browser settle before reading idle memory.
        std::thread::sleep(Duration::from_millis(500));
        let usage = browser
            .usages()
            .into_iter()
            .next()
            .unwrap_or(jx_resource::SessionUsage {
                rss_mb: 0.0,
                idle: Duration::ZERO,
                suspended: false,
            });
        idle_rss.push(usage.rss_mb);
        browser.shutdown();
    }
    result.insert("startup_ms_p50".into(), json!(p50_ms(&startups)));
    result.insert("idle_rss_mb_p50".into(), json!(median(idle_rss)));

    // --- navigation, screenshot, DOM ---
    let paths = jx_session::browser::paths_at(
        std::env::temp_dir().join(format!("jx-bench-main-{}", std::process::id())),
    );
    let handle = BrowserHandle {
        binary: binary.clone(),
        paths,
        no_sandbox: cfg.no_sandbox,
        optimization: cfg.optimization.clone(),
        policy: jx_network::NavigationPolicy::new(jx_core::NetworkPolicy {
            block_private_addresses: false,
            ..Default::default()
        }),
        navigation_timeout: Duration::from_secs(30),
        action_timeout: Duration::from_secs(10),
        default_mode: jx_core::BrowserMode::Lightweight,
        headless_shell: None,
        extra_args: Vec::new(),
        transport: jx_core::CdpTransport::Tcp,
    };
    let browser = Browser::new(handle)?;
    let mut nav = Vec::new();
    let mut shot = Vec::new();
    let mut dom = Vec::new();
    let mut click = Vec::new();
    let mut compact = Vec::new();
    let mut compact_bytes = 0usize;
    {
        let handle = browser.new_session("bench")?;
        let mut session = handle.lock().unwrap();
        let page = session.active()?;
        for _ in 0..rounds {
            let t = Instant::now();
            page.goto(&url)?;
            nav.push(t.elapsed());
            let t = Instant::now();
            let _ = page.screenshot(&jx_core::ScreenshotOptions::default())?;
            shot.push(t.elapsed());
            let t = Instant::now();
            let _ = page.snapshot()?;
            dom.push(t.elapsed());
            let t = Instant::now();
            let cp = page.get_compact_page(&jx_compress::CompressOptions::default())?;
            compact.push(t.elapsed());
            compact_bytes = jx_compress::to_markdown(&cp).len();
            for _ in 0..4 {
                let t = Instant::now();
                page.click(&jx_core::Locator::css("#counter"))?;
                click.push(t.elapsed());
            }
        }
    }
    result.insert("navigation_ms_p50".into(), json!(p50_ms(&nav)));
    result.insert("screenshot_ms_p50".into(), json!(p50_ms(&shot)));
    result.insert("dom_snapshot_ms_p50".into(), json!(p50_ms(&dom)));
    result.insert("compact_snapshot_ms_p50".into(), json!(p50_ms(&compact)));
    result.insert("compact_markdown_bytes".into(), json!(compact_bytes));
    result.insert("click_ms_p50".into(), json!(p50_ms(&click)));
    // --- density: 1/5/10 sessions, process vs context ---
    let mut density = serde_json::Map::new();
    for context in [false, true] {
        for n in [1usize, 5, 10] {
            let paths = jx_session::browser::paths_at(std::env::temp_dir().join(format!(
                "jx-bench-density-{}-{n}-{}",
                if context { "context" } else { "process" },
                std::process::id()
            )));
            let handle = BrowserHandle {
                binary: binary.clone(),
                paths,
                no_sandbox: cfg.no_sandbox,
                optimization: jx_core::OptimizationConfig {
                    max_concurrent_sessions: 16,
                    ..cfg.optimization.clone()
                },
                policy: jx_network::NavigationPolicy::new(jx_core::NetworkPolicy {
                    block_private_addresses: false,
                    ..Default::default()
                }),
                navigation_timeout: Duration::from_secs(30),
                action_timeout: Duration::from_secs(10),
                default_mode: jx_core::BrowserMode::Lightweight,
                headless_shell: None,
                extra_args: Vec::new(),
                transport: cfg.cdp_transport,
            };
            let b = Browser::new(handle)?;
            let started = Instant::now();
            let mut ids = Vec::new();
            for i in 0..n {
                let owner = format!("bench-{i}");
                let h = if context {
                    b.new_session_context(
                        &owner,
                        jx_core::BrowserMode::Lightweight,
                        jx_core::Permission::Interact,
                        None,
                        &[],
                        0,
                    )?
                } else {
                    b.new_session_profile(
                        &owner,
                        jx_core::BrowserMode::Lightweight,
                        jx_core::Permission::Interact,
                        None,
                    )?
                };
                let mut sess = h.lock().unwrap();
                ids.push(sess.id.clone());
                sess.active()?.goto(&url)?;
            }
            let elapsed = started.elapsed();
            let rss: f64 = b.usages().iter().map(|u| u.rss_mb).sum();
            density.insert(
                format!("{}_{n}", if context { "context" } else { "process" }),
                json!({
                    "create_navigate_ms": elapsed.as_secs_f64() * 1000.0,
                    "sum_rss_mb": rss,
                }),
            );
            for id in &ids {
                let _ = b.close_session(id, Duration::from_secs(5));
            }
            b.shutdown();
        }
    }
    result.insert("density".into(), serde_json::Value::Object(density));
    result.insert("rounds".into(), json!(rounds));
    result.insert("page_url".into(), json!(url));
    browser.shutdown();

    let value = serde_json::Value::Object(result);
    println!("{:<24} {:>12}", "metric", "p50");
    for (k, v) in value.as_object().unwrap() {
        if k.ends_with("_p50") || k.ends_with("_mb") {
            println!("{:<24} {:>12}", k, v);
        }
    }
    match json_out {
        Some(path) => {
            std::fs::write(&path, serde_json::to_string_pretty(&value)?)?;
            println!("results written to {path}");
        }
        None => println!("{}", serde_json::to_string_pretty(&value)?),
    }
    Ok(ExitCode::SUCCESS)
}
