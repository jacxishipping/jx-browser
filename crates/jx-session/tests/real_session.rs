//! End-to-end tests of the session API against a real Chromium.
//!
//! Each test serves a small local site (static page, dynamic form, SPA-like
//! page) on loopback and drives it through the public API. Tests are skipped
//! with a clear message when no Chromium is installed.

use jx_core::{
    InteractiveQuery, LaunchOptions, Locator, NetworkPolicy, OptimizationConfig, Permission,
    ScreenshotOptions,
};
use jx_network::policy::NavigationPolicy;
use jx_permission::guard::Operation;
use jx_platform::{discover_chromium, PlatformPaths};
use jx_session::browser::{Browser, BrowserHandle};
use std::io::{Read, Write};
use std::net::TcpListener;
use std::time::Duration;

/// Serve a fixed set of paths from a tiny HTTP server; returns base URL.
fn serve(routes: &'static [(&'static str, &'static str)]) -> String {
    let listener = TcpListener::bind(("127.0.0.1", 0)).expect("bind");
    let addr = listener.local_addr().expect("addr");
    std::thread::spawn(move || {
        for stream in listener.incoming() {
            let Ok(mut stream) = stream else { break };
            // Serve each connection on its own thread: Chromium opens
            // speculative connections that send nothing, which would
            // otherwise stall every later request.
            std::thread::spawn(move || {
                let mut buf = [0u8; 8192];
                let n = stream.read(&mut buf).unwrap_or(0);
                let req = String::from_utf8_lossy(&buf[..n]).to_string();
                let path = req
                    .lines()
                    .next()
                    .and_then(|l| l.split_whitespace().nth(1))
                    .unwrap_or("/")
                    .to_string();
                let path = path.split('?').next().unwrap_or("/");
                if path == "/slow-api" {
                    std::thread::sleep(Duration::from_millis(900));
                }
                let body = routes
                    .iter()
                    .find(|(p, _)| *p == path)
                    .map(|(_, b)| *b)
                    .unwrap_or("<!doctype html><title>404</title><h1>not found</h1>");
                let disposition = if path == "/file" {
                    "Content-Disposition: attachment; filename=\"report.html\"\r\n"
                } else {
                    ""
                };
                let content_type = if path.ends_with(".js") {
                    "application/javascript"
                } else if path.ends_with(".json") {
                    "application/json"
                } else if path.ends_with(".png") {
                    "image/png"
                } else {
                    "text/html; charset=utf-8"
                };
                let response = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: {content_type}\r\n{disposition}Content-Length: {}\r\nConnection: close\r\n\r\n{}",
                body.len(),
                body
            );
                let _ = stream.write_all(response.as_bytes());
            });
        }
    });
    format!("http://{addr}")
}

static ROUTES: &[(&str, &str)] = &[
    (
        "/form",
        r#"<!doctype html><html><head><title>Form Page</title></head><body>
        <h1>Sign in</h1>
        <form id="f">
          <label for="email">Email</label>
          <input id="email" name="email" type="email" placeholder="you@example.com">
          <label for="pw">Password</label>
          <input id="pw" name="pw" type="password">
          <input id="agree" type="checkbox">
          <select id="plan" name="plan"><option value="free">Free</option><option value="pro">Pro</option></select>
          <button id="submit" type="button" onclick="document.getElementById('out').innerText = 'submitted:' + document.getElementById('email').value + ':' + document.getElementById('plan').value">Sign in</button>
        </form>
        <div id="out"></div>
        <a href="/other">Other page</a>
        </body></html>"#,
    ),
    (
        "/other",
        r#"<!doctype html><html><head><title>Other Page</title></head><body><h2>other</h2><a href="/form">back</a></body></html>"#,
    ),
    (
        "/rich",
        r#"<!doctype html><html lang="en"><head><meta charset="utf-8"><title>Dashboard - Acme Console</title>
        <style>.card{padding:12px}.muted{color:#888}nav a{margin-right:8px}</style>
        <script>window.__STATE__ = {"user":"ada","features":["a","b","c"]};</script>
        </head><body>
        <header><nav>
          <a href="/">Home</a> <a href="/projects">Projects</a> <a href="/billing">Billing</a>
          <a href="/team">Team</a> <a href="/settings">Settings</a> <a href="/help">Help</a>
        </nav></header>
        <main>
          <h1>Projects overview</h1>
          <p class="muted">Welcome back, Ada. Here is what happened while you were away.</p>
          <section class="card"><h2>Active deployments</h2>
            <p>Three services are healthy and one needs attention.</p>
            <ul><li>api-gateway - healthy</li><li>worker-queue - healthy</li>
            <li>search-index - healthy</li><li>billing-cron - degraded</li></ul>
            <button id="redeploy" type="button">Redeploy</button>
            <button id="logs" type="button">View logs</button>
          </section>
          <section class="card"><h2>New project</h2>
            <form id="np">
              <label for="name">Project name</label>
              <input id="name" name="name" placeholder="my-project">
              <label for="region">Region</label>
              <select id="region" name="region"><option>us-east-1</option><option>eu-west-1</option></select>
              <label for="notify">Notify team</label><input id="notify" type="checkbox">
              <button type="submit">Create project</button>
            </form>
          </section>
          <section class="card"><h2>Recent activity</h2>
            <table><thead><tr><th>When</th><th>Who</th><th>What</th></tr></thead><tbody>
              <tr><td>2m ago</td><td>ada</td><td>deployed api-gateway</td></tr>
              <tr><td>1h ago</td><td>bob</td><td>rotated a secret</td></tr>
              <tr><td>3h ago</td><td>ada</td><td>invited carol</td></tr>
            </tbody></table>
          </section>
          <div class="hidden" style="display:none"><p>debug panel</p><button>Hidden action</button></div>
        </main>
        <footer><p class="muted">Acme Console v4.2.1</p>
          <a href="/terms">Terms</a> <a href="/privacy">Privacy</a> <a href="/status">Status</a>
        </footer>
        <script>document.getElementById('logs').onclick = () => console.log('logs');</script>
        </body></html>"#,
    ),
    (
        "/dynamic",
        r#"<!doctype html><html><head><title>Dynamic</title></head><body>
        <div id="root"></div>
        <script>
          setTimeout(() => {
            const b = document.createElement('button');
            b.id = 'late'; b.textContent = 'Loaded late';
            b.onclick = () => { document.title = 'Clicked'; };
            document.getElementById('root').appendChild(b);
          }, 300);
        </script></body></html>"#,
    ),
    (
        "/actions",
        r#"<!doctype html><html><head><title>Actions</title><style>
        #src{width:120px;height:60px;background:#cde;position:absolute;left:20px;top:220px}
        #dst{width:160px;height:80px;background:#dec;position:absolute;left:300px;top:220px}
        </style></head><body>
        <input id="up" type="file" multiple style="display:none">
        <input id="up1" type="file">
        <div id="files"></div>
        <button id="dbl" type="button">Double</button><div id="dblout">0</div>
        <input id="cb" type="checkbox">
        <select id="sel"><option value="a">Alpha</option><option value="b">Beta</option></select>
        <div id="src" draggable="true">drag me</div>
        <div id="dst">drop here</div><div id="dropout"></div>
        <script>
          const show = id => e => { document.getElementById('files').innerText =
            id + ':' + Array.from(e.target.files).map(f => f.name + '=' + f.size).join(','); };
          document.getElementById('up').addEventListener('change', show('up'));
          document.getElementById('up1').addEventListener('change', show('up1'));
          let n = 0;
          document.getElementById('dbl').addEventListener('dblclick', () => {
            document.getElementById('dblout').innerText = String(++n);
          });
          const dst = document.getElementById('dst');
          dst.addEventListener('dragover', e => e.preventDefault());
          dst.addEventListener('drop', e => { e.preventDefault();
            document.getElementById('dropout').innerText = 'dropped'; });
          dst.addEventListener('mouseup', () => {
            if (!document.getElementById('dropout').innerText)
              document.getElementById('dropout').innerText = 'mouseup';
          });
        </script></body></html>"#,
    ),
];

fn ensure_chromium() -> Option<std::path::PathBuf> {
    if std::env::var("JX_SKIP_BROWSER_TESTS").is_ok_and(|v| v == "1") {
        eprintln!("SKIP: JX_SKIP_BROWSER_TESTS=1");
        return None;
    }
    match discover_chromium(None) {
        Ok(b) => Some(b.path),
        Err(_) => {
            if std::env::var("JX_REQUIRE_BROWSER").is_ok_and(|v| v == "1") {
                panic!("SKIP: no Chromium on this host (JX_REQUIRE_BROWSER=1)");
            }
            eprintln!("SKIP: no Chromium on this host");
            None
        }
    }
}

fn browser(name: &str) -> Option<Browser> {
    browser_with_warm(name, 0)
}

fn browser_with_warm(name: &str, warm_pool_size: usize) -> Option<Browser> {
    let path = ensure_chromium()?;
    let binary = discover_chromium(Some(&path)).ok()?;
    let paths = PlatformPaths::new(
        std::env::temp_dir().join(format!("jx-sess-{name}-{}", std::process::id())),
    );
    let _ = std::fs::remove_dir_all(&paths.data);
    let policy = NavigationPolicy::new(NetworkPolicy {
        block_private_addresses: false,
        ..Default::default()
    });
    let handle = BrowserHandle {
        binary,
        paths,
        no_sandbox: true,
        optimization: OptimizationConfig {
            max_concurrent_sessions: 4,
            warm_pool_size,
            ..Default::default()
        },
        policy,
        navigation_timeout: Duration::from_secs(20),
        action_timeout: Duration::from_secs(10),
        default_mode: jx_core::BrowserMode::Lightweight,
        headless_shell: None,
        extra_args: Vec::new(),
        transport: jx_core::CdpTransport::Tcp,
    };
    Some(Browser::new(handle).expect("browser"))
}

#[test]
fn navigate_inspect_and_interact() {
    let Some(b) = browser("interact") else {
        return;
    };
    let base = serve(ROUTES);
    {
        let handle = b.new_session("agent-a").expect("session");
        let mut s = handle.lock().unwrap();
        let page = s.active().expect("page");
        page.goto(&format!("{base}/form")).expect("goto");
        assert_eq!(page.title().unwrap(), "Form Page");

        // Interactive snapshot
        let elements = page
            .get_interactive_elements(&InteractiveQuery::default())
            .unwrap();
        assert!(
            elements
                .iter()
                .any(|e| e.element_type == jx_core::ElementType::Button),
            "button listed: {elements:?}"
        );
        let email_el = elements
            .iter()
            .find(|e| e.tag == "input" && e.input_type.as_deref() == Some("email"))
            .expect("email input");
        assert!(email_el.accessible_name.is_some());

        // Fill by label, by placeholder and by CSS
        page.fill(
            &Locator {
                label: Some("Email".into()),
                ..Default::default()
            },
            "user@example.com",
        )
        .unwrap();
        page.fill(
            &Locator {
                placeholder: Some("you@example.com".into()),
                ..Default::default()
            },
            "user@example.com",
        )
        .unwrap();
        page.fill(&Locator::css("#pw"), "hunter2").unwrap();
        page.select_option(&Locator::css("#plan"), "Pro").unwrap();
        page.check(&Locator::css("#agree")).unwrap();

        // Click the button by role + accessible name
        page.click(&Locator {
            role: Some("button".into()),
            text: Some("Sign in".into()),
            ..Default::default()
        })
        .unwrap();
        page.wait_for_function("document.getElementById('out').innerText.length > 0")
            .unwrap();
        let out = page
            .evaluate("document.getElementById('out').innerText")
            .unwrap();
        assert_eq!(out.as_str(), Some("submitted:user@example.com:pro"));

        // Navigate away and back
        page.click(&Locator::text("Other page")).unwrap();
        page.wait_for_url("/other").unwrap();
        assert_eq!(page.title().unwrap(), "Other Page");
    }
    b.shutdown();
}

#[test]
fn dynamic_content_and_network_log() {
    let Some(b) = browser("dynamic") else {
        return;
    };
    let base = serve(ROUTES);
    {
        let handle = b.new_session("agent-b").expect("session");
        let mut s = handle.lock().unwrap();
        let page = s.active().expect("page");
        page.goto(&format!("{base}/dynamic")).unwrap();
        // Element appears after 300ms: locator retries via wait_for_function.
        page.wait_for_function("!!document.getElementById('late')")
            .unwrap();
        let clicked = page
            .click(&Locator {
                text: Some("Loaded late".into()),
                ..Default::default()
            })
            .unwrap();
        eprintln!("clicked: {clicked:?}");
        let state = page.evaluate("JSON.stringify({title: document.title, b: document.getElementById('late') ? document.getElementById('late').outerHTML : null})").unwrap();
        eprintln!("state: {state}");
        page.wait_for_function("document.title === 'Clicked'")
            .unwrap();

        let events = page.network_events();
        assert!(
            events
                .iter()
                .any(|e| e.event == "request" && e.url.contains("/dynamic")),
            "network log has the navigation: {events:?}"
        );
        assert!(events.iter().all(|e| !e
            .headers
            .values()
            .any(|v| v.contains("Cookie") && v != "[REDACTED]")));
    }
    b.shutdown();
}

#[test]
fn screenshots_png_and_full_page() {
    let Some(b) = browser("shot") else { return };
    let base = serve(ROUTES);
    {
        let handle = b.new_session("agent-c").expect("session");
        let mut s = handle.lock().unwrap();
        let page = s.active().expect("page");
        page.goto(&format!("{base}/form")).unwrap();
        let (png, mime) = page.screenshot(&ScreenshotOptions::default()).unwrap();
        assert_eq!(mime, "image/png");
        assert!(png.starts_with(b"\x89PNG\r\n\x1a\n"), "PNG magic");
        assert!(png.len() > 1000);
        let (full, _) = page
            .screenshot(&ScreenshotOptions {
                full_page: true,
                ..Default::default()
            })
            .unwrap();
        assert!(full.starts_with(b"\x89PNG"));
        let (jpeg, mime) = page
            .screenshot(&ScreenshotOptions {
                format: jx_core::ScreenshotFormat::Jpeg,
                ..Default::default()
            })
            .unwrap();
        assert_eq!(mime, "image/jpeg");
        assert!(jpeg.starts_with(&[0xFF, 0xD8]), "JPEG magic");
        let (elem, _) = page
            .screenshot(&ScreenshotOptions {
                element: Some("#submit".into()),
                ..Default::default()
            })
            .unwrap();
        assert!(elem.starts_with(b"\x89PNG"));
        // Save one for manual inspection.
        let out = std::env::temp_dir().join("jx-screenshot-form.png");
        std::fs::write(&out, &png).unwrap();
        eprintln!("screenshot written to {}", out.display());
    }
    b.shutdown();
}

#[test]
fn sessions_are_isolated_and_permissions_enforced() {
    let Some(b) = browser("isolation") else {
        return;
    };
    let base = serve(ROUTES);
    let (id_a, id_b) = {
        let handle = b.new_session("agent-a").unwrap();
        let mut s = handle.lock().unwrap();
        let id_a = s.id.clone();
        s.active().unwrap().goto(&format!("{base}/form")).unwrap();
        // Set a cookie and a localStorage value in A.
        s.active()
            .unwrap()
            .evaluate("document.cookie = 'who=a'; localStorage.setItem('who', 'a'); 1")
            .unwrap();
        drop(s);
        let handle = b.new_session("agent-b").unwrap();
        let mut s = handle.lock().unwrap();
        let id_b = s.id.clone();
        s.active().unwrap().goto(&format!("{base}/form")).unwrap();
        (id_a, id_b)
    };
    // B must not see A's cookie or storage.
    let handle = b.get(&id_b, "agent-b", Operation::GetDom).unwrap();
    let mut guard = handle.lock().unwrap();
    let b_page = guard.active().unwrap();
    let cookie = b_page.evaluate("document.cookie").unwrap();
    let storage = b_page.evaluate("localStorage.getItem('who')").unwrap();
    assert_ne!(cookie.as_str(), Some("who=a"), "cookie isolated");
    assert_ne!(storage.as_str(), Some("a"), "localStorage isolated");
    drop(guard);

    // agent-b cannot touch agent-a's session without a grant.
    let err = b.get(&id_a, "agent-b", Operation::GetDom).unwrap_err();
    assert_eq!(err.kind, jx_core::ErrorKind::PermissionDenied);

    // agent-a can.
    assert!(b.get(&id_a, "agent-a", Operation::GetDom).is_ok());

    // A read-only agent cannot click.
    {
        let handle = b.get(&id_a, "agent-a", Operation::GetDom).unwrap();
        let mut s = handle.lock().unwrap();
        s.grant = jx_permission::AgentGrant::new("agent-a", Permission::Read);
    }
    let err = b.get(&id_a, "agent-a", Operation::Click).unwrap_err();
    assert_eq!(err.kind, jx_core::ErrorKind::PermissionDenied);
    b.shutdown();
}

#[test]
fn concurrency_cap_and_optimizer() {
    let Some(b) = browser("cap") else { return };
    let base = serve(ROUTES);
    for _ in 0..4 {
        b.new_session("agent-a").unwrap();
    }
    let err = b.new_session("agent-a").unwrap_err();
    assert_eq!(err.kind, jx_core::ErrorKind::ResourceExhausted);

    // Idle sessions (idle timeout default 300s) are not touched yet.
    let acted = b.optimize();
    assert!(
        acted.is_empty(),
        "nothing to optimize while active: {acted:?}"
    );

    // Make one idle beyond the timeout by moving its clock back.
    let acted;
    {
        let id = b.session_ids().into_iter().next().unwrap();
        {
            let handle = b.handle_of(&id).unwrap();
            handle.lock().unwrap().last_activity =
                std::time::Instant::now() - Duration::from_secs(400);
        }
        acted = b.optimize();
    }
    assert!(
        acted
            .iter()
            .any(|(_, r)| *r == jx_resource::Recommendation::Suspend),
        "idle session suspended: {acted:?}"
    );

    // Suspension is transparent: authorized access resumes the session
    // automatically, and it is immediately usable.
    let id = acted[0].0.clone();
    {
        let handle = b.handle_of(&id).unwrap();
        assert!(handle.lock().unwrap().suspended);
    }
    let handle = b.get(&id, "agent-a", Operation::Navigate).unwrap();
    let mut s = handle.lock().unwrap();
    assert!(!s.suspended, "get() resumes a suspended session");
    s.active().unwrap().goto(&format!("{base}/other")).unwrap();
    drop(s);
    b.shutdown();
}

#[test]
fn policy_blocks_private_navigation_by_default() {
    let Some(mut b) = browser("policy") else {
        return;
    };
    // Use strict default policy for this browser.
    b.handle.policy = NavigationPolicy::new(NetworkPolicy::default());
    let base = serve(ROUTES);
    let handle = b.new_session("agent-a").unwrap();
    let mut s = handle.lock().unwrap();
    let err = s
        .active()
        .unwrap()
        .goto(&format!("{base}/form"))
        .unwrap_err();
    assert_eq!(
        err.kind,
        jx_core::ErrorKind::PermissionDenied,
        "loopback blocked by default: {err}"
    );
    drop(s);
    b.shutdown();
}

#[test]
fn multi_tab_management() {
    let Some(b) = browser("tabs") else { return };
    let base = serve(ROUTES);
    let exe = b.handle.binary.path.clone();
    let policy = b.handle.policy.clone();
    let handle = b.new_session("agent-a").unwrap();
    let mut s = handle.lock().unwrap();
    let first = s.pages[0].id.to_string();
    s.active().unwrap().goto(&format!("{base}/form")).unwrap();
    let mut opts = jx_session::session::SessionOptions::new(
        "agent-a",
        exe,
        std::env::temp_dir().join("jx-tabs-unused"),
    );
    opts.policy = policy;
    s.new_page(&opts).unwrap();
    assert_eq!(s.pages.len(), 2);
    s.active().unwrap().goto(&format!("{base}/other")).unwrap();
    let titles: Vec<String> = s.pages.iter_mut().map(|p| p.title().unwrap()).collect();
    assert!(titles.contains(&"Form Page".to_string()));
    assert!(titles.contains(&"Other Page".to_string()));
    s.focus_page(&first).unwrap();
    assert_eq!(s.active().unwrap().title().unwrap(), "Form Page");
    s.close_page(&first).unwrap();
    assert_eq!(s.pages.len(), 1);
    let last = s.pages[0].id.to_string();
    assert!(s.close_page(&last).is_err(), "cannot close last tab");
    drop(s);
    b.shutdown();
}

/// Benchmark: how much smaller is the compact agent representation than a
/// full DOM dump of the same page?
#[test]
fn compact_page_is_much_smaller_than_dom_dump() {
    let Some(b) = browser("compress") else {
        return;
    };
    let base = serve(ROUTES);
    let (dom_len, json_len, md_len, elements, omitted) = {
        let handle = b.new_session("agent-c").expect("session");
        let mut s = handle.lock().unwrap();
        let page = s.active().expect("page");
        page.goto(&format!("{base}/rich")).expect("goto");
        let dom = page.get_dom(None).unwrap();
        let compact = page
            .get_compact_page(&jx_compress::CompressOptions::default())
            .unwrap();
        let json = jx_compress::to_json(&compact);
        let md = jx_compress::to_markdown(&compact);
        (
            dom.len(),
            json.len(),
            md.len(),
            compact.elements.len(),
            compact.omitted,
        )
    };
    b.shutdown();
    let json_ratio = 100.0 * json_len as f64 / dom_len as f64;
    let md_ratio = 100.0 * md_len as f64 / dom_len as f64;
    eprintln!(
        "BENCHMARK dom_html={dom_len}B compact_json={json_len}B compact_md={md_len}B \
         elements={elements} omitted={omitted} json_ratio={json_ratio:.1}% md_ratio={md_ratio:.1}%"
    );
    assert!(dom_len > 0, "dom dump is non-empty");
    assert!(elements > 0, "compact page has actionable elements");
    // Every form is smaller than the DOM dump; the markdown form (the most
    // agent-efficient one) is under half. Pages with more markup noise compress
    // far further because non-actionable content is dropped entirely.
    assert!(
        json_len < dom_len,
        "compact json smaller than DOM: {json_len} vs {dom_len}"
    );
    assert!(
        md_len * 2 < dom_len,
        "compact markdown under half the DOM size: {md_len} vs {dom_len}"
    );
}

#[test]
fn launch_options_default_is_lightweight() {
    let opts = LaunchOptions::default();
    assert_eq!(opts.mode, jx_core::BrowserMode::Lightweight);
    assert!(opts.mode.headless());
}

#[test]
fn warm_pool_checkout_and_refill() {
    let Some(b) = browser_with_warm("warm", 2) else {
        return;
    };
    let base = serve(ROUTES);
    // Pool fills in the background after manager creation.
    let deadline = std::time::Instant::now() + Duration::from_secs(30);
    while b.warm_count() < 2 {
        assert!(
            std::time::Instant::now() < deadline,
            "warm pool did not fill"
        );
        std::thread::sleep(Duration::from_millis(100));
    }
    // Checkout is a real, isolated session owned by the caller.
    let handle = b.new_session("agent-warm").expect("warm checkout");
    {
        let mut s = handle.lock().unwrap();
        assert_eq!(s.owner, "agent-warm");
        s.active()
            .unwrap()
            .goto(&format!("{base}/other"))
            .expect("goto on warm session");
        assert_eq!(s.active().unwrap().title().unwrap(), "Other Page");
    }
    assert_eq!(b.session_count(), 1);
    // The pool refills behind the checkout.
    let deadline = std::time::Instant::now() + Duration::from_secs(30);
    while b.warm_count() < 2 {
        assert!(
            std::time::Instant::now() < deadline,
            "warm pool did not refill"
        );
        std::thread::sleep(Duration::from_millis(100));
    }
    b.shutdown();
    assert_eq!(b.session_count(), 0);
    assert_eq!(b.warm_count(), 0);
}

#[test]
fn parallel_session_creation_and_navigation() {
    let Some(b) = browser("parallel") else {
        return;
    };
    let base = serve(ROUTES);
    let b = std::sync::Arc::new(b);
    // Four agents create and drive sessions at the same time; none of them
    // queue behind another session's Chromium spawn or navigation.
    let joins: Vec<_> = (0..4)
        .map(|i| {
            let b = std::sync::Arc::clone(&b);
            let base = base.clone();
            std::thread::spawn(move || {
                let handle = b
                    .new_session(&format!("agent-{i}"))
                    .expect("parallel session");
                let mut s = handle.lock().unwrap();
                s.active()
                    .unwrap()
                    .goto(&format!("{base}/other"))
                    .expect("parallel goto");
                assert_eq!(s.active().unwrap().title().unwrap(), "Other Page");
            })
        })
        .collect();
    for join in joins {
        join.join().expect("worker thread");
    }
    assert_eq!(b.session_count(), 4);
    b.shutdown();
}

fn browser_custom(
    name: &str,
    policy: NavigationPolicy,
    optimization: OptimizationConfig,
) -> Option<Browser> {
    browser_custom_transport(name, policy, optimization, jx_core::CdpTransport::Tcp)
}

fn browser_custom_transport(
    name: &str,
    policy: NavigationPolicy,
    optimization: OptimizationConfig,
    transport: jx_core::CdpTransport,
) -> Option<Browser> {
    let path = ensure_chromium()?;
    let binary = discover_chromium(Some(&path)).ok()?;
    let paths = PlatformPaths::new(
        std::env::temp_dir().join(format!("jx-sess-{name}-{}", std::process::id())),
    );
    let _ = std::fs::remove_dir_all(&paths.data);
    let handle = BrowserHandle {
        binary,
        paths,
        no_sandbox: true,
        optimization,
        policy,
        navigation_timeout: Duration::from_secs(20),
        action_timeout: Duration::from_secs(10),
        default_mode: jx_core::BrowserMode::Lightweight,
        headless_shell: None,
        extra_args: Vec::new(),
        transport,
    };
    Some(Browser::new(handle).expect("browser"))
}

#[test]
fn page_initiated_requests_to_private_addresses_are_blocked() {
    // Only the test origin is allowlisted for private access; the page's
    // own fetch/img to other loopback/metadata addresses must be stopped
    // by Fetch-domain interception, not just the initial goto check.
    let base = serve(&[(
        "/ssrf",
        r#"<!doctype html><title>ssrf</title><body>
        <img src="http://169.254.169.254/latest/meta-data/">
        <script>
          fetch('http://127.0.0.1:9/secret')
            .then(() => { document.title = 'reached-private'; })
            .catch(() => { document.title = 'blocked'; });
        </script></body>"#,
    )]);
    let policy = NavigationPolicy::new(NetworkPolicy {
        allow_private_urls: vec![base.clone()],
        ..Default::default()
    });
    let Some(b) = browser_custom(
        "ssrf",
        policy,
        OptimizationConfig {
            max_concurrent_sessions: 2,
            ..Default::default()
        },
    ) else {
        return;
    };
    let handle = b.new_session("agent-a").unwrap();
    let mut s = handle.lock().unwrap();
    let page = s.active().unwrap();
    page.goto(&format!("{base}/ssrf")).unwrap();
    let deadline = std::time::Instant::now() + Duration::from_secs(10);
    loop {
        let title = page.title().unwrap_or_default();
        if title == "blocked" {
            break;
        }
        assert_ne!(title, "reached-private", "page reached a private address");
        assert!(
            std::time::Instant::now() < deadline,
            "fetch to private address was neither blocked nor completed (title={title})"
        );
        std::thread::sleep(Duration::from_millis(100));
    }
    drop(s);
    b.shutdown();
}

#[test]
fn reaper_evicts_dead_sessions_and_enforces_ttl() {
    let policy = NavigationPolicy::new(NetworkPolicy {
        block_private_addresses: false,
        ..Default::default()
    });
    let Some(b) = browser_custom(
        "reaper",
        policy,
        OptimizationConfig {
            max_concurrent_sessions: 4,
            session_ttl_seconds: 1,
            ..Default::default()
        },
    ) else {
        return;
    };
    // Dead session: kill Chromium out from under the manager.
    let handle = b.new_session("agent-a").unwrap();
    let pid = handle.lock().unwrap().process.pid();
    jx_platform::process_control::kill_tree(pid, true).unwrap();
    std::thread::sleep(Duration::from_millis(300));
    let acted = b.reap_once();
    assert_eq!(b.session_count(), 0, "dead session evicted: {acted:?}");
    drop(handle);

    // TTL: a live but expired session is closed by the reaper.
    let handle = b.new_session("agent-a").unwrap();
    assert_eq!(b.session_count(), 1);
    std::thread::sleep(Duration::from_millis(1200));
    b.reap_once();
    assert_eq!(b.session_count(), 0, "TTL-expired session evicted");
    drop(handle);
    b.shutdown();
}

#[test]
fn image_loading_disabled_reaches_chromium() {
    let base = serve(&[(
        "/img",
        r#"<!doctype html><title>img</title><body>
        <img id="i" src="data:image/png;base64,iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAQAAAC1HAwCAAAAC0lEQVR42mP8Xw8AAwMCAO+ip1sAAAAASUVORK5CYII=">
        </body>"#,
    )]);
    let policy = NavigationPolicy::new(NetworkPolicy {
        block_private_addresses: false,
        ..Default::default()
    });
    let Some(b) = browser_custom(
        "noimg",
        policy,
        OptimizationConfig {
            max_concurrent_sessions: 2,
            image_loading: "disabled".into(),
            ..Default::default()
        },
    ) else {
        return;
    };
    let handle = b.new_session("agent-a").unwrap();
    let mut s = handle.lock().unwrap();
    let page = s.active().unwrap();
    page.goto(&format!("{base}/img")).unwrap();
    std::thread::sleep(Duration::from_millis(300));
    let width = page
        .evaluate("document.getElementById('i').naturalWidth")
        .unwrap();
    assert_eq!(
        width.as_i64(),
        Some(0),
        "image must not load when image_loading is disabled"
    );
    drop(s);
    b.shutdown();
}

#[test]
fn auto_wait_stable_refs_and_snapshot_diff() {
    let Some(b) = browser("autowait") else {
        return;
    };
    let base = serve(&[(
        "/late",
        r#"<!doctype html><title>Late</title><body>
        <button id="early" type="button">Early</button>
        <button id="slow" type="button" disabled>Slow</button>
        <div id="out"></div>
        <script>
          setTimeout(() => { document.getElementById('slow').disabled = false; }, 600);
          setTimeout(() => {
            const btn = document.createElement('button');
            btn.id = 'late'; btn.textContent = 'Late arrival';
            btn.onclick = () => document.getElementById('out').innerText = 'clicked-late';
            document.body.appendChild(btn);
          }, 800);
        </script></body>"#,
    )]);
    {
        let handle = b.new_session("agent-a").expect("session");
        let mut s = handle.lock().unwrap();
        let page = s.active().expect("page");
        page.goto(&format!("{base}/late")).expect("goto");

        let first = page
            .get_compact_page(&jx_compress::CompressOptions::default())
            .unwrap();
        let early_ref = first
            .elements
            .iter()
            .find(|e| e.label == "Early")
            .expect("early button")
            .r#ref
            .clone();

        // Auto-wait: element does not exist yet, then appears; click must
        // wait for it instead of failing immediately.
        page.click(&Locator::css("#late")).expect("auto-wait click");
        page.wait_for_function("document.getElementById('out').innerText === 'clicked-late'")
            .unwrap();

        // Stable refs: Early keeps its ref; the late button is an addition.
        let diff = page
            .get_compact_diff(&jx_compress::CompressOptions::default(), first.snapshot_id)
            .unwrap();
        assert!(
            diff.added.iter().any(|e| e.label == "Late arrival"),
            "late button in added: {diff:?}"
        );
        assert!(
            !diff.removed.contains(&early_ref),
            "early ref {early_ref} must survive: {diff:?}"
        );
        // A stale since id is an explicit error, not a wrong diff.
        assert!(page
            .get_compact_diff(&jx_compress::CompressOptions::default(), first.snapshot_id)
            .is_err());
    }
    b.shutdown();
}

#[test]
fn auth_profile_roundtrip() {
    let Some(b) = browser("profile") else {
        return;
    };
    let base = serve(&[(
        "/app",
        r#"<!doctype html><title>App</title><body><div id="out"></div>
        <script>
          document.getElementById('out').innerText =
            (document.cookie.includes('session=abc123') ? 'cookie ' : '') +
            (localStorage.getItem('token') === 'xyz' ? 'storage' : '');
        </script></body>"#,
    )]);
    let session_id;
    {
        let handle = b
            .new_session_profile(
                "agent-a",
                jx_core::BrowserMode::Lightweight,
                Permission::Interact,
                Some("acme"),
            )
            .expect("session");
        let mut s = handle.lock().unwrap();
        session_id = s.id.clone();
        let page = s.active().expect("page");
        page.goto(&format!("{base}/app")).expect("goto");
        page.evaluate(
            "document.cookie = 'session=abc123; path=/'; localStorage.setItem('token', 'xyz'); 'ok'",
        )
        .unwrap();
    }
    b.save_auth_profile(&session_id, "agent-a", "acme")
        .expect("save profile");
    // Another owner cannot save over or read this profile namespace.
    assert!(b.save_auth_profile(&session_id, "agent-b", "acme").is_err());
    assert_eq!(b.list_auth_profiles("agent-a"), ["acme"]);
    b.close_session(&session_id, Duration::from_secs(5))
        .unwrap();

    // Fresh session with the profile: cookie + localStorage restored.
    {
        let handle = b
            .new_session_profile(
                "agent-a",
                jx_core::BrowserMode::Lightweight,
                Permission::Interact,
                Some("acme"),
            )
            .expect("session2");
        let mut s = handle.lock().unwrap();
        let page = s.active().expect("page");
        page.goto(&format!("{base}/app")).expect("goto2");
        let out = page
            .evaluate("document.getElementById('out').innerText")
            .unwrap();
        assert_eq!(out.as_str(), Some("cookie storage"));
    }
    b.shutdown();
}

#[test]
fn playwright_storage_state_and_har_import_roundtrip() {
    let Some(b) = browser("compat") else {
        return;
    };
    let base = serve(&[
        (
            "/app",
            r#"<!doctype html><title>App</title><body><div id="out"></div>
            <script>
              document.getElementById('out').innerText =
                (document.cookie.includes('session=abc123') ? 'cookie ' : '') +
                (localStorage.getItem('token') === 'xyz' ? 'storage ' : '') +
                (sessionStorage.getItem('ephemeral') ? 'session' : 'nosession');
            </script></body>"#,
        ),
        ("/api/items", "{\"real\":true}"),
    ]);
    let origin = base.clone();
    let domain = "127.0.0.1";

    // Export from a live session: Playwright shape exactly, cookie +
    // localStorage present, sessionStorage never included.
    let exported = {
        let handle = b
            .new_session_with(
                "agent-a",
                jx_core::BrowserMode::Lightweight,
                Permission::Admin,
            )
            .expect("session");
        let mut s = handle.lock().unwrap();
        let page = s.active().expect("page");
        page.goto(&format!("{base}/app")).expect("goto");
        page.evaluate(
            "document.cookie = 'session=abc123; path=/'; \
             localStorage.setItem('token', 'xyz'); \
             sessionStorage.setItem('ephemeral', 'gone'); 'ok'",
        )
        .unwrap();
        let exported = s.export_storage_state().expect("export");
        let sid = s.id.clone();
        drop(s);
        // Export is ADMIN: a NETWORK session is refused by the gate.
        assert!(b.get(&sid, "agent-a", Operation::ManageSession).is_ok());
        exported
    };
    let mut top_keys: Vec<&str> = exported
        .as_object()
        .unwrap()
        .keys()
        .map(String::as_str)
        .collect();
    top_keys.sort();
    assert_eq!(top_keys, ["cookies", "origins"]);
    let cookie = exported["cookies"]
        .as_array()
        .unwrap()
        .iter()
        .find(|c| c["name"] == "session")
        .expect("session cookie exported")
        .clone();
    let mut cookie_keys: Vec<&str> = cookie
        .as_object()
        .unwrap()
        .keys()
        .map(String::as_str)
        .collect();
    cookie_keys.sort();
    assert_eq!(
        cookie_keys,
        ["domain", "expires", "httpOnly", "name", "path", "sameSite", "secure", "value"]
    );
    assert_eq!(cookie["value"], "abc123");
    assert_eq!(cookie["domain"], domain);
    assert_eq!(cookie["expires"], -1.0);
    assert_eq!(exported["origins"][0]["origin"], origin);
    assert_eq!(
        exported["origins"][0]["localStorage"],
        serde_json::json!([{ "name": "token", "value": "xyz" }])
    );
    assert!(!exported.to_string().contains("ephemeral"));

    // Import into a fresh existing session before navigating: cookie
    // and localStorage land, sessionStorage does not come back.
    {
        let handle = b
            .new_session_with(
                "agent-a",
                jx_core::BrowserMode::Lightweight,
                Permission::Network,
            )
            .expect("session2");
        let mut s = handle.lock().unwrap();
        let report = s.import_storage_state(&exported).expect("import");
        assert_eq!(report["origins"], 1);
        assert_eq!(report["local_storage_entries"], 1);
        let page = s.active().expect("page");
        page.goto(&format!("{base}/app")).expect("goto2");
        let out = page
            .evaluate("document.getElementById('out').innerText")
            .unwrap();
        assert_eq!(out.as_str(), Some("cookie storage nosession"));
    }

    // A Playwright-shaped fixture (as context.storageState() writes
    // it) imports into another fresh session.
    let fixture = serde_json::json!({
        "cookies": [{
            "name": "session", "value": "abc123", "domain": domain,
            "path": "/", "expires": -1, "httpOnly": false, "secure": false,
            "sameSite": "Lax"
        }],
        "origins": [{
            "origin": origin,
            "localStorage": [{ "name": "token", "value": "xyz" }]
        }]
    });
    {
        let handle = b.new_session("agent-a").expect("session3");
        let mut s = handle.lock().unwrap();
        s.import_storage_state(&fixture).expect("fixture import");
        // Malicious shapes are rejected whole and change nothing.
        let mut bad = fixture.clone();
        bad["origins"][0]["sessionStorage"] =
            serde_json::json!([{ "name": "ephemeral", "value": "back" }]);
        assert!(s.import_storage_state(&bad).is_err());
        let mut bad = fixture.clone();
        bad["cookies"][0]["sameSite"] = serde_json::json!("None");
        assert!(s.import_storage_state(&bad).is_err());
        let page = s.active().expect("page");
        page.goto(&format!("{base}/app")).expect("goto3");
        let out = page
            .evaluate("document.getElementById('out').innerText")
            .unwrap();
        assert_eq!(out.as_str(), Some("cookie storage nosession"));

        // HAR import: exact-URL fulfill rule, secrets dropped from
        // the stored rule and its list view, body served locally.
        let har = serde_json::json!({
            "log": {
                "version": "1.2",
                "creator": { "name": "playwright", "version": "1" },
                "entries": [
                    {
                        "request": { "method": "GET", "url": format!("{base}/api/items?full=1"), "headers": [] },
                        "response": {
                            "status": 200,
                            "headers": [
                                { "name": "Content-Type", "value": "application/json" },
                                { "name": "Set-Cookie", "value": "session=harsecret" },
                                { "name": "Authorization", "value": "Bearer harsecret" }
                            ],
                            "content": { "size": 15, "mimeType": "application/json", "text": "{\"mocked\":true}" }
                        }
                    },
                    {
                        "request": { "method": "POST", "url": format!("{base}/api/items"), "headers": [] },
                        "response": {
                            "status": 200, "headers": [],
                            "content": { "size": 2, "mimeType": "application/json", "text": "{}" }
                        }
                    }
                ]
            }
        });
        let report = s
            .import_har(&har, &serde_json::json!({}))
            .expect("har import");
        assert_eq!(report["imported"], 1);
        assert_eq!(report["skipped"], 1);
        assert_eq!(report["headers_dropped"], 2);
        let listed = s.routes.list()[0].to_json().to_string();
        assert!(!listed.contains("harsecret"), "{listed}");
        assert!(!listed.contains("mocked"), "{listed}");
        let page = s.active().expect("page");
        let fetched = page
            .evaluate("fetch('/api/items?full=1').then(r => r.text())")
            .unwrap();
        assert_eq!(fetched.as_str(), Some("{\"mocked\":true}"));
    }
    b.shutdown();
}

#[test]
fn context_mode_shares_process_but_isolates_cookies() {
    let Some(b) = browser("context") else {
        return;
    };
    let base = serve(&[(
        "/app",
        r#"<!doctype html><title>App</title><body><div id="out"></div>
        <script>document.getElementById('out').innerText = document.cookie || 'none';</script>
        </body>"#,
    )]);
    let mut pids = Vec::new();
    let mut ids = Vec::new();
    for owner in ["agent-a", "agent-b"] {
        let handle = b
            .new_session_context(
                owner,
                jx_core::BrowserMode::Lightweight,
                Permission::Interact,
                None,
                &[],
                0,
            )
            .expect("context session");
        let mut s = handle.lock().unwrap();
        assert!(s.process.is_shared());
        assert_eq!(s.info().isolation, "context");
        pids.push(s.process.pid());
        ids.push(s.id.clone());
        let page = s.active().expect("page");
        page.goto(&format!("{base}/app")).expect("goto");
        if owner == "agent-a" {
            page.evaluate("document.cookie = 'who=a; path=/'; 'ok'")
                .unwrap();
        } else {
            let out = page
                .evaluate("document.getElementById('out').innerText")
                .unwrap();
            assert_eq!(
                out.as_str(),
                Some("none"),
                "cookies must not leak across contexts"
            );
        }
    }
    assert_eq!(
        pids[0], pids[1],
        "context sessions share one Chromium process"
    );
    for id in &ids {
        b.close_session(id, Duration::from_secs(5)).unwrap();
    }
    b.shutdown();
}
#[test]
fn density_benchmark() {
    let policy = NavigationPolicy::new(NetworkPolicy {
        block_private_addresses: false,
        ..Default::default()
    });
    let Some(b) = browser_custom(
        "density",
        policy,
        OptimizationConfig {
            max_concurrent_sessions: 16,
            ..Default::default()
        },
    ) else {
        return;
    };
    let base = serve(&[("/", "<!doctype html><title>x</title><button>Go</button>")]);
    for context in [false, true] {
        let start = std::time::Instant::now();
        let mut ids = Vec::new();
        for i in 0..10 {
            let owner = format!("agent-{i}");
            let handle = if context {
                b.new_session_context(
                    &owner,
                    jx_core::BrowserMode::Lightweight,
                    Permission::Interact,
                    None,
                    &[],
                    0,
                )
            } else {
                b.new_session_profile(
                    &owner,
                    jx_core::BrowserMode::Lightweight,
                    Permission::Interact,
                    None,
                )
            }
            .expect("session");
            let mut s = handle.lock().unwrap();
            ids.push(s.id.clone());
            s.active().unwrap().goto(&format!("{base}/")).unwrap();
        }
        let rss: f64 = b.usages().iter().map(|u| u.rss_mb).sum();
        println!(
            "DENSITY context={context} create+navigate10={:?} sum_rss_mb={rss:.0}",
            start.elapsed()
        );
        for id in &ids {
            b.close_session(id, Duration::from_secs(5)).unwrap();
        }
    }
    b.shutdown();
}

#[test]
fn websocket_handshake_to_private_address_is_blocked() {
    // A TCP listener standing in for a private service: if the page's
    // WebSocket handshake reaches it, Fetch interception is not covering
    // WebSocket handshakes.
    let listener = TcpListener::bind(("127.0.0.1", 0)).unwrap();
    let ws_addr = listener.local_addr().unwrap();
    listener.set_nonblocking(true).unwrap();
    let page_html: &'static str = Box::leak(
        format!(
            r#"<!doctype html><title>ws</title><body><script>
              const ws = new WebSocket('ws://{ws_addr}/socket');
              ws.onopen = () => {{ document.title = 'ws-open'; }};
              ws.onerror = () => {{ document.title = 'ws-blocked'; }};
            </script></body>"#
        )
        .into_boxed_str(),
    );
    let routes: &'static [(&'static str, &'static str)] =
        Box::leak(vec![("/ws", page_html)].into_boxed_slice());
    let base = serve(routes);
    let policy = NavigationPolicy::new(NetworkPolicy {
        allow_private_urls: vec![base.clone()],
        ..Default::default()
    });
    let Some(b) = browser_custom(
        "ws-ssrf",
        policy,
        OptimizationConfig {
            max_concurrent_sessions: 2,
            ..Default::default()
        },
    ) else {
        return;
    };
    let handle = b.new_session("agent-a").unwrap();
    let mut s = handle.lock().unwrap();
    let page = s.active().unwrap();
    page.goto(&format!("{base}/ws")).unwrap();
    let deadline = std::time::Instant::now() + Duration::from_secs(10);
    loop {
        // Pump CDP events so Fetch interception can act.
        let title = page.title().unwrap_or_default();
        if title == "ws-blocked" {
            break;
        }
        assert_ne!(title, "ws-open", "websocket reached a private address");
        assert!(
            listener.accept().is_err(),
            "websocket handshake reached the private listener"
        );
        assert!(
            std::time::Instant::now() < deadline,
            "websocket was neither blocked nor opened (title={title})"
        );
        std::thread::sleep(Duration::from_millis(100));
    }
    drop(s);
    b.shutdown();
}

#[test]
fn upload_double_click_check_select_and_drag() {
    let Some(b) = browser("actions") else {
        return;
    };
    let base = serve(ROUTES);
    let dir = std::env::temp_dir().join(format!("jx-upload-e2e-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let f1 = dir.join("alpha.txt");
    let f2 = dir.join("beta.txt");
    std::fs::write(&f1, b"hello").unwrap();
    std::fs::write(&f2, b"world!").unwrap();
    {
        let handle = b.new_session("agent-a").expect("session");
        let mut s = handle.lock().unwrap();
        let page = s.active().expect("page");
        page.goto(&format!("{base}/actions")).expect("goto");

        // Hidden multiple file input: two files.
        page.upload_files(
            &Locator::css("#up"),
            &[
                f1.to_string_lossy().into_owned(),
                f2.to_string_lossy().into_owned(),
            ],
        )
        .unwrap();
        page.wait_for_function("document.getElementById('files').innerText.startsWith('up:')")
            .unwrap();
        let files = page
            .evaluate("document.getElementById('files').innerText")
            .unwrap();
        assert_eq!(files.as_str(), Some("up:alpha.txt=5,beta.txt=6"));

        // Single-file input rejects two files; missing file rejected.
        assert!(page
            .upload_files(
                &Locator::css("#up1"),
                &[
                    f1.to_string_lossy().into_owned(),
                    f2.to_string_lossy().into_owned()
                ],
            )
            .is_err());
        assert!(page
            .upload_files(&Locator::css("#up1"), &["/no/such/file.bin".to_string()])
            .is_err());
        // Non-file element rejected.
        assert!(page
            .upload_files(&Locator::css("#dbl"), &[f1.to_string_lossy().into_owned()])
            .is_err());
        page.upload_files(&Locator::css("#up1"), &[f1.to_string_lossy().into_owned()])
            .unwrap();
        page.wait_for_function("document.getElementById('files').innerText.startsWith('up1:')")
            .unwrap();

        // Trace records the upload count, never the path.
        let trace = serde_json::to_string(page.trace()).unwrap();
        assert!(trace.contains("upload_files"), "{trace}");
        assert!(!trace.contains("alpha.txt"), "trace leaks path: {trace}");

        page.double_click(&Locator::css("#dbl")).unwrap();
        page.wait_for_function("document.getElementById('dblout').innerText === '1'")
            .unwrap();

        page.check(&Locator::css("#cb")).unwrap();
        assert_eq!(
            page.evaluate("document.getElementById('cb').checked")
                .unwrap(),
            serde_json::json!(true)
        );
        page.uncheck(&Locator::css("#cb")).unwrap();
        assert_eq!(
            page.evaluate("document.getElementById('cb').checked")
                .unwrap(),
            serde_json::json!(false)
        );

        page.select_option(&Locator::css("#sel"), "Beta").unwrap();
        assert_eq!(
            page.evaluate("document.getElementById('sel').value")
                .unwrap(),
            serde_json::json!("b")
        );

        page.drag_and_drop(&Locator::css("#src"), &Locator::css("#dst"))
            .unwrap();
        page.wait_for_function("document.getElementById('dropout').innerText.length > 0")
            .unwrap();
        let dropped = page
            .evaluate("document.getElementById('dropout').innerText")
            .unwrap();
        assert_eq!(
            dropped.as_str(),
            Some("dropped"),
            "HTML5 drop event should fire from real mouse drag"
        );
    }
    let _ = std::fs::remove_dir_all(&dir);
}

static WAIT_ROUTES: &[(&str, &str)] = &[
    (
        "/waits",
        r#"<!doctype html><html><head><title>Waits</title></head><body>
        <div id="root">starting</div>
        <div id="gone">temporary</div>
        <script>
          setTimeout(() => {
            const b = document.createElement('button');
            b.id = 'late'; b.textContent = 'Ready Now';
            document.getElementById('root').appendChild(b);
            document.getElementById('gone').remove();
            history.pushState({}, '', '/waits/done');
          }, 300);
          setTimeout(() => { document.getElementById('late').style.display = 'none'; }, 900);
        </script></body></html>"#,
    ),
    (
        "/dialogs",
        r#"<!doctype html><html><head><title>Dialogs</title></head><body>
        <button id="alert" onclick="alert('hello alert'); document.getElementById('out').innerText = 'alert-done'">alert</button>
        <button id="confirm" onclick="document.getElementById('out').innerText = 'confirm:' + confirm('sure?')">confirm</button>
        <button id="prompt" onclick="document.getElementById('out').innerText = 'prompt:' + prompt('name?', 'default-name')">prompt</button>
        <div id="out"></div>
        </body></html>"#,
    ),
    (
        "/net",
        r#"<!doctype html><html><head><title>Net</title></head><body>
        <button id="fetch" onclick="fetch('/slow-api').then(() => document.title = 'fetched')">fetch</button>
        </body></html>"#,
    ),
    ("/slow-api", "slow"),
    (
        "/dl",
        r#"<!doctype html><html><head><title>DL</title></head><body>
        <a id="dl" href="/file">download</a>
        </body></html>"#,
    ),
    (
        "/other",
        "<!doctype html><title>Other</title><h2>other</h2>",
    ),
    (
        "/file",
        "<!doctype html><title>Report</title><h2>report</h2>",
    ),
];

#[test]
fn wait_primitives() {
    let Some(b) = browser("waits") else { return };
    let base = serve(WAIT_ROUTES);
    let handle = b.new_session("agent-a").unwrap();
    let mut s = handle.lock().unwrap();
    let page = s.active().unwrap();
    page.goto(&format!("{base}/waits")).unwrap();

    // Selector becomes visible; text appears (case-insensitive);
    // URL changes via pushState (glob); element detaches.
    let out = page
        .wait_for_selector(
            "#late",
            jx_session::SelectorState::Visible,
            Duration::from_secs(5),
        )
        .unwrap();
    assert_eq!(out["matched"], true);
    assert_eq!(out["state"], "visible");
    page.wait_for_text("ready now", None, false, Duration::from_secs(5))
        .unwrap();
    page.wait_for_text("Ready Now", Some("#root"), true, Duration::from_secs(5))
        .unwrap();
    page.wait_for_url_timeout("*/waits/done", Duration::from_secs(5))
        .unwrap();
    page.wait_for_selector(
        "#gone",
        jx_session::SelectorState::Detached,
        Duration::from_secs(5),
    )
    .unwrap();
    // Then it hides (display:none at 900ms).
    page.wait_for_selector(
        "#late",
        jx_session::SelectorState::Hidden,
        Duration::from_secs(5),
    )
    .unwrap();
    // Load states on the settled page.
    page.wait_for_load_state_timeout(
        jx_session::LoadState::DomContentLoaded,
        Duration::from_secs(5),
    )
    .unwrap();
    page.wait_for_load_state_timeout(jx_session::LoadState::Load, Duration::from_secs(5))
        .unwrap();
    page.wait_for_load_state_timeout(jx_session::LoadState::NetworkIdle, Duration::from_secs(5))
        .unwrap();

    // Timeout names what was awaited and the last observed state.
    let err = page
        .wait_for_selector(
            "#never",
            jx_session::SelectorState::Visible,
            Duration::from_millis(300),
        )
        .unwrap_err();
    assert_eq!(err.kind, jx_core::ErrorKind::Timeout);
    assert!(err.message.contains("#never"), "{}", err.message);
    assert!(err.message.contains("absent"), "{}", err.message);
    // Invalid selector fails fast as invalid argument, not timeout.
    let err = page
        .wait_for_selector(
            "[[[",
            jx_session::SelectorState::Visible,
            Duration::from_secs(5),
        )
        .unwrap_err();
    assert_eq!(err.kind, jx_core::ErrorKind::InvalidArgument);
    drop(s);
    b.shutdown();
}

#[test]
fn network_idle_waits_for_inflight_fetch() {
    let Some(b) = browser("netidle") else { return };
    let base = serve(WAIT_ROUTES);
    let handle = b.new_session("agent-a").unwrap();
    let mut s = handle.lock().unwrap();
    let page = s.active().unwrap();
    page.goto(&format!("{base}/net")).unwrap();
    page.click(&Locator::css("#fetch")).unwrap();
    let started = std::time::Instant::now();
    page.wait_for_load_state_timeout(jx_session::LoadState::NetworkIdle, Duration::from_secs(10))
        .unwrap();
    // The fetch takes ~900ms server-side; idle needs a further 500ms
    // quiet window, so this cannot return instantly.
    assert!(
        started.elapsed() >= Duration::from_millis(900),
        "networkidle returned after {:?} with a fetch in flight",
        started.elapsed()
    );
    assert_eq!(page.title().unwrap(), "fetched");
    drop(s);
    b.shutdown();
}

#[test]
fn dialog_policy_accept_dismiss_and_records() {
    let Some(b) = browser("dialogs") else { return };
    let base = serve(WAIT_ROUTES);
    let handle = b.new_session("agent-a").unwrap();
    let mut s = handle.lock().unwrap();
    s.active()
        .unwrap()
        .goto(&format!("{base}/dialogs"))
        .unwrap();

    // Default policy dismisses: confirm returns false, prompt null,
    // and neither click hangs.
    s.active()
        .unwrap()
        .click(&Locator::css("#confirm"))
        .unwrap();
    assert_eq!(
        s.active()
            .unwrap()
            .evaluate("document.getElementById('out').innerText")
            .unwrap(),
        "confirm:false"
    );
    s.active().unwrap().click(&Locator::css("#prompt")).unwrap();
    assert_eq!(
        s.active()
            .unwrap()
            .evaluate("document.getElementById('out').innerText")
            .unwrap(),
        "prompt:null"
    );

    // Accept with prompt text.
    s.set_dialog_policy(
        jx_session::DialogPolicy::Accept,
        Some("ada lovelace".to_string()),
    )
    .unwrap();
    s.active().unwrap().click(&Locator::css("#alert")).unwrap();
    assert_eq!(
        s.active()
            .unwrap()
            .evaluate("document.getElementById('out').innerText")
            .unwrap(),
        "alert-done"
    );
    s.active()
        .unwrap()
        .click(&Locator::css("#confirm"))
        .unwrap();
    assert_eq!(
        s.active()
            .unwrap()
            .evaluate("document.getElementById('out').innerText")
            .unwrap(),
        "confirm:true"
    );
    s.active().unwrap().click(&Locator::css("#prompt")).unwrap();
    assert_eq!(
        s.active()
            .unwrap()
            .evaluate("document.getElementById('out').innerText")
            .unwrap(),
        "prompt:ada lovelace"
    );

    let view = s.dialogs();
    assert_eq!(view["policy"], "accept");
    assert_eq!(view["prompt_text_set"], true);
    let records = view["dialogs"].as_array().unwrap();
    assert_eq!(records.len(), 5, "{view}");
    assert_eq!(records[0]["type"], "confirm");
    assert_eq!(records[0]["action"], "dismiss");
    assert_eq!(records[0]["message"], "sure?");
    assert_eq!(records[4]["type"], "prompt");
    assert_eq!(records[4]["action"], "accept");
    // The prompt text itself is never echoed in records.
    assert!(!view.to_string().contains("ada lovelace"));
    drop(s);
    b.shutdown();
}

#[test]
fn downloads_listing_is_bounded_and_path_free() {
    let Some(b) = browser("downloads") else {
        return;
    };
    let base = serve(WAIT_ROUTES);
    let handle = b.new_session("agent-a").unwrap();
    let mut s = handle.lock().unwrap();
    let dir = s.download_dir.clone().expect("download dir");
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(dir.join("done.txt"), b"hello").unwrap();
    std::fs::write(dir.join("partial.bin.crdownload"), b"abc").unwrap();
    std::fs::create_dir_all(dir.join("subdir")).unwrap();
    #[cfg(unix)]
    std::os::unix::fs::symlink("/etc/passwd", dir.join("escape")).unwrap();

    let view = s.downloads();
    let files = view["downloads"].as_array().unwrap();
    assert_eq!(files.len(), 2, "{view}");
    assert_eq!(files[0]["filename"], "done.txt");
    assert_eq!(files[0]["bytes"], 5);
    assert_eq!(files[0]["state"], "completed");
    assert_eq!(files[1]["filename"], "partial.bin.crdownload");
    assert_eq!(files[1]["state"], "in_progress");
    assert!(
        !view.to_string().contains(&dir.display().to_string()),
        "no paths leaked: {view}"
    );

    // A real download lands in the same listing.
    s.active().unwrap().goto(&format!("{base}/dl")).unwrap();
    s.set_download_behavior(true).unwrap();
    s.active().unwrap().click(&Locator::css("#dl")).unwrap();
    let deadline = std::time::Instant::now() + Duration::from_secs(10);
    loop {
        let view = s.downloads();
        let done = view["downloads"]
            .as_array()
            .unwrap()
            .iter()
            .any(|f| f["filename"] == "report.html" && f["state"] == "completed");
        if done {
            break;
        }
        if std::time::Instant::now() >= deadline {
            let (title, url) = s.active().unwrap().title_and_url().unwrap_or_default();
            let events = s.active().unwrap().network_events();
            panic!("download never completed: {view} title={title} url={url} events={events:?} dir={dir:?}");
        }
        std::thread::sleep(Duration::from_millis(100));
    }
    s.set_download_behavior(false).unwrap();
    drop(s);
    b.shutdown();
}

#[test]
fn emulation_and_cookies_roundtrip() {
    let Some(b) = browser("emulation") else {
        return;
    };
    let base = serve(&[(
        "/app",
        "<!doctype html><meta name=viewport content=\"width=device-width, initial-scale=1\"><title>App</title><body>app</body>",
    )]);
    let handle = b
        .new_session_with(
            "agent-a",
            jx_core::BrowserMode::Lightweight,
            Permission::Network,
        )
        .expect("session");
    let mut s = handle.lock().unwrap();
    s.active().unwrap().goto(&format!("{base}/app")).unwrap();

    // Viewport/device + locale/timezone/geolocation/UA overrides.
    let update = jx_session::emulation::EmulationOptions::from_json(&serde_json::json!({
        "viewport": {"width": 390, "height": 844, "device_scale_factor": 2, "mobile": true, "touch": true},
        "locale": "de-DE",
        "timezone": "Europe/Berlin",
        "geolocation": {"latitude": 52.52, "longitude": 13.405, "accuracy": 10},
        "user_agent": "JxTestAgent/1.0"
    }))
    .unwrap();
    s.set_emulation(&update).expect("set emulation");
    let page = s.active().unwrap();
    let dims = page
        .evaluate("[window.innerWidth, window.innerHeight, window.devicePixelRatio, navigator.maxTouchPoints]")
        .unwrap();
    assert_eq!(
        dims,
        serde_json::json!([390, 844, 2, 5]),
        "viewport override"
    );
    page.reload().unwrap();
    let env = page
        .evaluate("[navigator.language, Intl.DateTimeFormat().resolvedOptions().timeZone, navigator.userAgent]")
        .unwrap();
    assert_eq!(env[0].as_str(), Some("de-DE"), "locale override");
    assert_eq!(env[1].as_str(), Some("Europe/Berlin"), "timezone override");
    assert_eq!(env[2].as_str(), Some("JxTestAgent/1.0"), "UA override");
    page.evaluate("navigator.permissions.query({name:'geolocation'}).then(p => window.__perm = p.state); 'asked'")
        .unwrap();
    page.wait_for_function("window.__perm !== undefined")
        .unwrap();
    assert_eq!(
        page.evaluate("window.__perm").unwrap().as_str(),
        Some("granted"),
        "geolocation permission granted for the session"
    );
    page.evaluate(
        "navigator.geolocation.getCurrentPosition(p => { window.__geo = [p.coords.latitude, p.coords.longitude]; }, e => { window.__geo = 'err:' + e.code; }); 'asked'",
    )
    .unwrap();
    page.wait_for_function("window.__geo !== undefined")
        .unwrap();
    let geo = page.evaluate("window.__geo").unwrap();
    assert_eq!(
        geo,
        serde_json::json!([52.52, 13.405]),
        "geolocation override"
    );

    // Cookies: set via API, visible to the page and the API, deletable.
    let spec = jx_session::emulation::CookieSpec::from_json(
        &serde_json::json!({"name": "session", "value": "abc123", "path": "/"}),
    )
    .unwrap();
    page.set_cookie(&spec).expect("set cookie");
    let seen = page.evaluate("document.cookie").unwrap();
    assert!(
        seen.as_str().unwrap_or("").contains("session=abc123"),
        "page sees API-set cookie: {seen}"
    );
    let listed = page.get_cookies(None).unwrap();
    assert!(listed["cookies"]
        .as_array()
        .unwrap()
        .iter()
        .any(|c| c["name"] == "session" && c["value"] == "abc123"));
    page.evaluate("localStorage.setItem('token', 'xyz'); 'ok'")
        .unwrap();
    page.delete_cookies("session", None, None, None).unwrap();
    let after_delete = page.evaluate("document.cookie").unwrap();
    assert!(
        !after_delete.as_str().unwrap_or("").contains("session="),
        "cookie deleted: {after_delete}"
    );

    // Clear storage: cookies + localStorage for this origin go away.
    page.set_cookie(&spec).unwrap();
    let cleared = page.clear_storage().unwrap();
    assert_eq!(cleared["cleared_origin"].as_str(), Some(base.as_str()));
    let state = page
        .evaluate("[document.cookie, localStorage.getItem('token')]")
        .unwrap();
    assert_eq!(state, serde_json::json!(["", null]), "storage cleared");

    // Trace must never contain the cookie value.
    let trace = serde_json::to_string(page.trace()).unwrap();
    assert!(!trace.contains("abc123"), "cookie value leaked into trace");

    // Clearing emulation restores the default viewport.
    s.set_emulation(
        &jx_session::emulation::EmulationOptions::from_json(&serde_json::json!({"clear": true}))
            .unwrap(),
    )
    .unwrap();
    let width = s.active().unwrap().evaluate("window.innerWidth").unwrap();
    assert_ne!(width.as_i64(), Some(390), "viewport override cleared");
    drop(s);
    b.shutdown();
}

#[test]
fn context_mode_emulation_and_cookies_stay_isolated() {
    let Some(b) = browser("emulation-context") else {
        return;
    };
    let base = serve(&[("/app", "<!doctype html><meta name=viewport content=\"width=device-width, initial-scale=1\"><title>App</title><body>app</body>")]);
    let mut handles = Vec::new();
    for owner in ["agent-a", "agent-b"] {
        let handle = b
            .new_session_context(
                owner,
                jx_core::BrowserMode::Lightweight,
                Permission::Network,
                None,
                &[],
                0,
            )
            .expect("context session");
        {
            let mut s = handle.lock().unwrap();
            s.active().unwrap().goto(&format!("{base}/app")).unwrap();
        }
        handles.push(handle);
    }
    {
        let mut a = handles[0].lock().unwrap();
        a.set_emulation(
            &jx_session::emulation::EmulationOptions::from_json(&serde_json::json!({
                "viewport": {"width": 390, "height": 844, "mobile": true, "touch": true},
                "geolocation": {"latitude": 52.52, "longitude": 13.405}
            }))
            .unwrap(),
        )
        .expect("emulation on context A");
        let spec = jx_session::emulation::CookieSpec::from_json(
            &serde_json::json!({"name": "who", "value": "a", "path": "/"}),
        )
        .unwrap();
        a.active().unwrap().set_cookie(&spec).unwrap();
        assert_eq!(
            a.active().unwrap().evaluate("window.innerWidth").unwrap(),
            serde_json::json!(390)
        );
    }
    {
        let mut other = handles[1].lock().unwrap();
        let page = other.active().unwrap();
        assert_ne!(
            page.evaluate("window.innerWidth").unwrap().as_i64(),
            Some(390),
            "viewport override must not leak across contexts"
        );
        assert_eq!(
            page.evaluate("document.cookie").unwrap().as_str(),
            Some(""),
            "cookies must not leak across contexts"
        );
        let listed = page.get_cookies(None).unwrap();
        assert!(
            listed["cookies"].as_array().unwrap().is_empty(),
            "cookie list isolated: {listed}"
        );
    }
    b.shutdown();
}

#[test]
fn route_rules_fulfill_abort_and_never_bypass_policy() {
    use jx_network::routing::RouteAction;
    // Real origin is allowlisted; a second loopback origin is NOT. A
    // continue rule matching the second origin must not let the page
    // reach it, while fulfill/abort rules answer locally.
    let private = serve(&[("/secret", "<!doctype html><title>secret</title>real-secret")]);
    let app = format!(
        r#"<!doctype html><title>app</title><body><script>
        (async () => {{
          const out = [];
          const api = await fetch('/api/items').then(r => r.json());
          out.push('api:' + api.items.length + ':' + api.mocked);
          const ext = await fetch('https://nonexistent.invalid/data')
            .then(r => r.text()).catch(e => 'ERR');
          out.push('ext:' + ext);
          const aborted = await fetch('/blocked-thing')
            .then(() => 'reached').catch(() => 'aborted');
          out.push('abort:' + aborted);
          const priv = await fetch('{private}/secret')
            .then(r => r.text()).catch(() => 'blocked');
          out.push('private:' + (priv.includes('real-secret') ? 'REACHED' : priv));
          document.title = out.join('|');
        }})();
        </script></body>"#
    );
    // Leak the page so `serve`'s &'static routes can hold it.
    let app: &'static str = Box::leak(app.into_boxed_str());
    let routes: &'static [(&'static str, &'static str)] =
        Box::leak(vec![("/app", app)].into_boxed_slice());
    let base = serve(routes);
    let policy = NavigationPolicy::new(NetworkPolicy {
        allow_private_urls: vec![base.clone()],
        ..Default::default()
    });
    let Some(b) = browser_custom(
        "routes",
        policy,
        OptimizationConfig {
            max_concurrent_sessions: 2,
            ..Default::default()
        },
    ) else {
        return;
    };
    let handle = b
        .new_session_with(
            "agent-a",
            jx_core::BrowserMode::Lightweight,
            Permission::Network,
        )
        .unwrap();
    // Permission gate: NETWORK may intercept (checked without holding
    // the session lock — manager methods need it).
    let sid = handle.lock().unwrap().id.clone();
    assert!(
        b.get(&sid, "agent-a", Operation::InterceptNetwork).is_ok(),
        "NETWORK session can manage route rules"
    );
    let mut s = handle.lock().unwrap();
    s.routes
        .add(
            "*/api/items*",
            RouteAction::Fulfill {
                status: 200,
                headers: vec![("Content-Type".into(), "application/json".into())],
                body: r#"{"items":[1,2,3],"mocked":true}"#.into(),
            },
        )
        .unwrap();
    s.routes
        .add(
            "https://nonexistent.invalid/*",
            RouteAction::Fulfill {
                status: 201,
                // Cross-origin fetch still obeys CORS on the fulfilled
                // response, exactly like a real one.
                headers: vec![("Access-Control-Allow-Origin".into(), "*".into())],
                body: "mocked-no-network".into(),
            },
        )
        .unwrap();
    s.routes
        .add(
            "*/blocked-thing",
            RouteAction::Abort {
                error_reason: "ConnectionRefused".into(),
            },
        )
        .unwrap();
    // The dangerous one: continue toward a private origin.
    s.routes
        .add(&format!("{private}/*"), RouteAction::Continue)
        .unwrap();
    // Fulfilled navigation to a private URL is answered locally.
    s.routes
        .add(
            "http://127.0.0.1:9/mocked-page",
            RouteAction::Fulfill {
                status: 200,
                headers: vec![("Content-Type".into(), "text/html".into())],
                body: "<!doctype html><title>mocked page</title><h1>local mock</h1>".into(),
            },
        )
        .unwrap();

    let page = s.active().unwrap();
    page.goto(&format!("{base}/app")).unwrap();
    let deadline = std::time::Instant::now() + Duration::from_secs(15);
    loop {
        let title = page.title().unwrap_or_default();
        if title.contains("private:") {
            assert_eq!(
                title, "api:3:true|ext:mocked-no-network|abort:aborted|private:blocked",
                "fulfill/abort local, continue still policy-blocked"
            );
            break;
        }
        assert!(
            std::time::Instant::now() < deadline,
            "routing test page did not finish (title={title})"
        );
        std::thread::sleep(Duration::from_millis(100));
    }
    page.goto("http://127.0.0.1:9/mocked-page").unwrap();
    assert_eq!(page.title().unwrap(), "mocked page");
    assert!(page.text().unwrap().contains("local mock"));
    // Clearing rules restores policy behavior for the same URL.
    assert_eq!(page.routes.clear(), 5);
    assert!(page.goto("http://127.0.0.1:9/mocked-page").is_err());
    drop(s);
    b.shutdown();
}

#[test]
fn page_errors_are_captured_bounded_and_redacted() {
    let base = serve(&[(
        "/boom",
        r#"<!doctype html><title>boom</title><body><script>
          console.log('hello-console');
          setTimeout(() => { throw new Error('kaboom https://api.example.com/x?token=secret123'); }, 50);
        </script></body>"#,
    )]);
    let Some(b) = browser("page-errors") else {
        return;
    };
    let handle = b.new_session("agent-a").unwrap();
    let mut s = handle.lock().unwrap();
    let page = s.active().unwrap();
    page.goto(&format!("{base}/boom")).unwrap();
    let deadline = std::time::Instant::now() + Duration::from_secs(10);
    let errors = loop {
        // Any call pumps CDP events into the page-error ring.
        let _ = page.title();
        let errors = page.page_errors();
        if errors
            .iter()
            .any(|e| e["message"].as_str().unwrap_or("").contains("kaboom"))
        {
            break errors;
        }
        assert!(
            std::time::Instant::now() < deadline,
            "page error was not captured: {errors:?}"
        );
        std::thread::sleep(Duration::from_millis(100));
    };
    let err = errors
        .iter()
        .find(|e| e["message"].as_str().unwrap_or("").contains("kaboom"))
        .unwrap();
    assert_eq!(err["level"], "error");
    let msg = err["message"].as_str().unwrap();
    assert!(msg.contains("token=[REDACTED]"), "{msg}");
    assert!(!msg.contains("secret123"), "{msg}");
    assert!(err["source"].as_str().unwrap_or("").contains("/boom"));
    // Console capture still works alongside, and reading network logs
    // does not discard page errors.
    let _ = page.network_events();
    assert!(!page.page_errors().is_empty());
    let logs = page.console_logs();
    assert!(
        logs.iter().any(|l| l.to_string().contains("hello-console")),
        "console logs: {logs:?}"
    );
    page.clear_page_errors();
    assert!(page.page_errors().is_empty());
    drop(s);
    b.shutdown();
}

#[test]
fn pdf_element_screenshot_evaluate_and_emulation_state() {
    let Some(b) = browser("output") else { return };
    let base = serve(&[(
        "/doc",
        r#"<!doctype html><html><head><title>Doc</title><style>
        body{margin:0} #box{width:200px;height:100px;background:#36c;color:#fff}
        .page{height:1400px}
        </style></head><body>
        <div id="box">boxed</div>
        <div class="page">one</div><div class="page">two</div>
        </body></html>"#,
    )]);
    {
        let handle = b.new_session("agent-out").expect("session");
        let mut s = handle.lock().unwrap();
        // Emulation state getter reflects what was set.
        let update = jx_session::emulation::EmulationOptions::from_json(
            &serde_json::json!({ "locale": "fr-FR", "viewport": { "width": 800, "height": 600 } }),
        )
        .unwrap();
        s.set_emulation(&update).unwrap();
        let state = s.emulation_state();
        assert_eq!(state["locale"], "fr-FR", "get_emulation state: {state}");
        assert_eq!(state["viewport"]["width"], 800);

        let page = s.active().expect("page");
        page.goto(&format!("{base}/doc")).unwrap();

        // PDF: magic bytes + at least one page object.
        let b64 = page.pdf_base64(&jx_core::PdfOptions::default()).unwrap();
        let pdf = jx_session::page::base64_decode(&b64).unwrap();
        assert!(pdf.starts_with(b"%PDF-"), "PDF magic");
        let text = String::from_utf8_lossy(&pdf);
        assert!(
            text.contains("/Type /Page") || text.contains("/Type/Page"),
            "page object present"
        );
        // Landscape A4-ish with background also renders.
        let b64 = page
            .pdf_base64(&jx_core::PdfOptions {
                landscape: true,
                print_background: true,
                paper_width: 8.27,
                paper_height: 11.69,
                ..Default::default()
            })
            .unwrap();
        assert!(jx_session::page::base64_decode(&b64)
            .unwrap()
            .starts_with(b"%PDF-"));
        // Invalid options fail before CDP.
        assert!(page
            .pdf_base64(&jx_core::PdfOptions {
                scale: 99.0,
                ..Default::default()
            })
            .is_err());
        assert!(page
            .pdf_base64(&jx_core::PdfOptions {
                margin_left: 9.0,
                ..Default::default()
            })
            .is_err());

        // Element screenshot via locator: PNG dims match the box.
        let (png, mime) = page
            .screenshot(&ScreenshotOptions {
                locator: Some(Locator::css("#box")),
                ..Default::default()
            })
            .unwrap();
        assert_eq!(mime, "image/png");
        let dim =
            |b: &[u8], at: usize| u32::from_be_bytes([b[at], b[at + 1], b[at + 2], b[at + 3]]);
        assert_eq!(
            (dim(&png, 16), dim(&png, 20)),
            (200, 100),
            "element PNG dims"
        );
        // Clip region screenshot.
        let (png, _) = page
            .screenshot(&ScreenshotOptions {
                clip: Some(jx_core::BoundingBox {
                    x: 0.0,
                    y: 0.0,
                    width: 50.0,
                    height: 40.0,
                }),
                ..Default::default()
            })
            .unwrap();
        assert_eq!((dim(&png, 16), dim(&png, 20)), (50, 40), "clip PNG dims");
        // Bad clip + locator/full_page conflict rejected.
        assert!(page
            .screenshot(&ScreenshotOptions {
                clip: Some(jx_core::BoundingBox {
                    x: 0.0,
                    y: 0.0,
                    width: -1.0,
                    height: 10.0
                }),
                ..Default::default()
            })
            .is_err());
        assert!(page
            .screenshot(&ScreenshotOptions {
                full_page: true,
                locator: Some(Locator::css("#box")),
                ..Default::default()
            })
            .is_err());

        // Evaluate round-trip, error, bounds, trace hygiene.
        assert_eq!(page.evaluate_agent("1 + 2").unwrap(), serde_json::json!(3));
        assert_eq!(
            page.evaluate_agent("document.title").unwrap(),
            serde_json::json!("Doc")
        );
        assert!(page.evaluate_agent("throw new Error('boom')").is_err());
        assert!(
            page.evaluate_agent(&"1".repeat(70_000)).is_err(),
            "expression cap"
        );
        assert!(
            page.evaluate_agent("'x'.repeat(2000000)").is_err(),
            "result cap"
        );
        let trace = serde_json::to_string(page.trace()).unwrap();
        assert!(trace.contains("expression_bytes"), "trace has length only");
        assert!(!trace.contains("document.title"), "expression never traced");
    }
    b.shutdown();
}

#[test]
fn frames_list_snapshot_click_fill_and_wait() {
    let Some(b) = browser("frames") else { return };
    let child: &'static [(&str, &str)] = &[(
        "/child",
        r#"<!doctype html><html><head><title>Child</title></head><body>
        <p>child-content</p>
        <input id="name" placeholder="child name">
        <button id="go" onclick="document.getElementById('out').innerText = 'clicked:' + document.getElementById('name').value">Child Go</button>
        <div id="out"></div>
        </body></html>"#,
    )];
    let base = serve(&[
        (
            "/parent",
            r#"<!doctype html><html><head><title>Parent</title></head><body>
            <h1>parent</h1>
            <iframe id="same" name="same-frame" src="/child" width="400" height="200"></iframe>
            <iframe id="xo" name="xo-frame" width="400" height="200"></iframe>
            </body></html>"#,
        ),
        (
            "/child",
            r#"<!doctype html><html><head><title>Child</title></head><body>
            <p>child-content</p>
            <input id="name" placeholder="child name">
            <button id="go" onclick="document.getElementById('out').innerText = 'clicked:' + document.getElementById('name').value">Child Go</button>
            <div id="out"></div>
            </body></html>"#,
        ),
    ]);
    let other = serve(child);
    let handle = b.new_session("agent-a").unwrap();
    let mut s = handle.lock().unwrap();
    let page = s.active().unwrap();
    page.goto(&format!("{base}/parent")).unwrap();
    page.evaluate(&format!(
        "document.getElementById('xo').src = '{other}/child'"
    ))
    .unwrap();
    let waited = page
        .wait_for_frame(None, Some("/child"), Duration::from_secs(10))
        .unwrap();
    assert_eq!(waited["matched"], true);
    let listing = page.frames().unwrap();
    let frames = listing["frames"].as_array().unwrap();
    assert_eq!(frames.len(), 3, "frames: {listing}");
    assert_eq!(frames[0]["main"], true);
    let same = frames
        .iter()
        .find(|f| f["name"] == "same-frame")
        .expect("same-origin frame");
    let same_id = same["id"].as_str().unwrap().to_string();
    assert_eq!(same["parent_id"], frames[0]["id"]);
    let xo = frames
        .iter()
        .find(|f| f["name"] == "xo-frame")
        .expect("cross-origin frame");
    let xo_id = xo["id"].as_str().unwrap().to_string();

    // Same-origin: text, compact, fill, click inside the frame.
    let text = page.text_frame(&same_id, None).unwrap();
    assert!(text.contains("child-content"), "{text}");
    let compact = page
        .get_compact_page_frame(&same_id, &jx_compress::CompressOptions::default())
        .unwrap();
    assert!(
        compact
            .elements
            .iter()
            .any(|e| e.label.contains("Child Go")),
        "compact: {compact:?}"
    );
    page.fill_frame(&same_id, &Locator::css("#name"), "ada")
        .unwrap();
    page.click_frame(&same_id, &Locator::css("#go")).unwrap();
    page.wait_for_frame(Some(&same_id), Some("/child"), Duration::from_secs(5))
        .unwrap();
    let text = page.text_frame(&same_id, Some("#out")).unwrap();
    assert_eq!(text, "clicked:ada");

    // Cross-origin (second loopback origin): text + click.
    let text = page.text_frame(&xo_id, None).unwrap();
    assert!(text.contains("child-content"), "xo text: {text}");
    page.fill_frame(&xo_id, &Locator::css("#name"), "grace")
        .unwrap();
    page.click_frame(&xo_id, &Locator::css("#go")).unwrap();
    let text = page.text_frame(&xo_id, Some("#out")).unwrap();
    assert_eq!(text, "clicked:grace");

    // Unknown frame id is an explicit error, never main-frame fallback.
    assert!(page.text_frame("no-such-frame", None).is_err());
    drop(s);
    b.shutdown();
}

static LOCATOR_ROUTES: &[(&str, &str)] = &[(
    "/locators",
    r#"<!doctype html><html><head><title>Locators</title></head><body>
    <h1>Checkout</h1>
    <button class="dup" onclick="document.getElementById('out').innerText='first'">Save</button>
    <button class="dup" onclick="document.getElementById('out').innerText='second'">Save</button>
    <button aria-label="Close dialog" onclick="document.getElementById('out').innerText='closed'">×</button>
    <a href="/locators">Save and continue</a>
    <label for="email">Email address</label>
    <input id="email" type="email" placeholder="you@example.com">
    <label>Wrapped name <input id="wrapped" type="text"></label>
    <input id="search" type="search" aria-label="Site search" placeholder="Search the site">
    <div data-testid="total-price">$42</div>
    <input id="agree" type="checkbox" checked>
    <button disabled>Unavailable</button>
    <label>Labelled action <button id="labelled-btn">Inner text</button></label>
    <div contenteditable aria-label="Notes editor">draft</div>
    <section aria-label="Summary region"><p>Totals</p></section>
    <div id="out"></div>
    </body></html>"#,
)];

fn role_name(role: &str, name: &str) -> Locator {
    Locator {
        role: Some(role.into()),
        accessible_name: Some(name.into()),
        exact: Some(true),
        ..Default::default()
    }
}

#[test]
fn semantic_locators_strict_mode_and_aria_snapshot() {
    let Some(b) = browser("locators") else {
        return;
    };
    let base = serve(LOCATOR_ROUTES);
    {
        let handle = b.new_session("agent-loc").expect("session");
        let mut s = handle.lock().unwrap();
        let page = s.active().expect("page");
        page.goto(&format!("{base}/locators")).unwrap();

        // Strict mode: two visible "Save" buttons -> ambiguous error
        // naming the count, not a silent first-match click.
        let err = page
            .click(&Locator {
                role: Some("button".into()),
                accessible_name: Some("Save".into()),
                exact: Some(true),
                ..Default::default()
            })
            .unwrap_err();
        assert_eq!(err.kind, jx_core::ErrorKind::AmbiguousLocator, "{err}");
        assert!(err.message.contains("matched 2"), "{err}");

        // nth picks in document order.
        page.click(&Locator {
            role: Some("button".into()),
            accessible_name: Some("Save".into()),
            exact: Some(true),
            nth: Some(1),
            ..Default::default()
        })
        .unwrap();
        assert_eq!(
            page.evaluate("document.getElementById('out').innerText")
                .unwrap()
                .as_str(),
            Some("second")
        );

        // role+name via aria-label (name differs from visible text).
        let out = page
            .click(&Locator {
                role: Some("button".into()),
                accessible_name: Some("close".into()),
                ..Default::default()
            })
            .unwrap();
        assert_eq!(out.strategy, "role+name");
        assert_eq!(
            page.evaluate("document.getElementById('out').innerText")
                .unwrap()
                .as_str(),
            Some("closed")
        );

        // Label (for= and wrapping), placeholder substring, test-id,
        // accessible name alone.
        page.fill(
            &Locator {
                label: Some("email".into()),
                ..Default::default()
            },
            "a@b.c",
        )
        .unwrap();
        page.fill(
            &Locator {
                label: Some("Wrapped name".into()),
                exact: Some(true),
                ..Default::default()
            },
            "Ada",
        )
        .unwrap();
        page.fill(
            &Locator {
                placeholder: Some("search the".into()),
                ..Default::default()
            },
            "query",
        )
        .unwrap();
        let total = page
            .resolve(&Locator {
                test_id: Some("total-price".into()),
                ..Default::default()
            })
            .unwrap();
        assert_eq!(total.element.text.as_deref(), Some("$42"));
        let search = page
            .resolve(&Locator {
                accessible_name: Some("Site search".into()),
                exact: Some(true),
                ..Default::default()
            })
            .unwrap();
        assert_eq!(search.element.role.as_deref(), Some("searchbox"));

        // Text: substring matches the link only with exact=false
        // scoping; exact "Save" is ambiguous across buttons, while
        // exact full link text resolves uniquely.
        let link = page
            .resolve(&Locator {
                text: Some("Save and continue".into()),
                exact: Some(true),
                ..Default::default()
            })
            .unwrap();
        assert_eq!(link.element.tag, "a");
        let err = page
            .resolve(&Locator {
                css: Some("button.dup".into()),
                ..Default::default()
            })
            .unwrap_err();
        assert_eq!(err.kind, jx_core::ErrorKind::AmbiguousLocator, "{err}");

        // Accessible-name precedence: a wrapping <label> names even
        // a button (label text includes the button's own text), and
        // implicit roles cover contenteditable/section/heading.
        let labelled = page
            .resolve(&Locator {
                role: Some("button".into()),
                accessible_name: Some("Labelled action Inner text".into()),
                exact: Some(true),
                ..Default::default()
            })
            .unwrap();
        assert_eq!(labelled.element.tag, "button");
        let notes = page.resolve(&role_name("textbox", "Notes editor")).unwrap();
        assert_eq!(notes.element.tag, "div");
        let region = page
            .resolve(&role_name("region", "Summary region"))
            .unwrap();
        assert_eq!(region.element.tag, "section");
        let heading = page.resolve(&role_name("heading", "Checkout")).unwrap();
        assert_eq!(heading.element.tag, "h1");

        // Compact page carries role/name/label/placeholder signals.
        let compact = page
            .get_compact_page(&jx_compress::CompressOptions::default())
            .unwrap();
        let email = compact
            .elements
            .iter()
            .find(|e| e.label.contains("Email"))
            .expect("email in compact page");
        assert_eq!(email.role.as_deref(), Some("textbox"));
        assert!(
            email.placeholder.as_deref() == Some("you@example.com")
                || email.value.as_deref() == Some("you@example.com"),
            "placeholder signal kept: {email:?}"
        );
        eprintln!(
            "compact fixture: {} elements, json {} bytes, markdown {} bytes",
            compact.elements.len(),
            jx_compress::to_json(&compact).len(),
            jx_compress::to_markdown(&compact).len()
        );

        // ARIA snapshot: role/name/state text, bounded.
        let snap = page.aria_snapshot(None).unwrap();
        let text = snap["snapshot"].as_str().unwrap();
        eprintln!("aria snapshot:\n{text}");
        assert!(text.contains("- heading \"Checkout\""), "{text}");
        assert!(text.contains("- button \"Save\""), "{text}");
        assert!(text.contains("- button \"Close dialog\""), "{text}");
        assert!(text.contains("- textbox \"Email address\""), "{text}");
        assert!(text.contains("[checked]"), "{text}");
        assert!(
            text.contains("- button \"Unavailable\" [disabled]"),
            "{text}"
        );
        let bounded = page.aria_snapshot(Some(3)).unwrap();
        assert_eq!(bounded["nodes"], 3);
        assert!(bounded["truncated"].as_u64().unwrap() > 0);
    }
    b.shutdown();
}

#[test]
fn service_worker_and_worker_requests_are_policy_checked_and_routed() {
    use jx_network::routing::RouteAction;
    // A second loopback origin is NOT allowlisted. Fetches issued by
    // the service worker and by a dedicated worker toward it must be
    // blocked by Fetch interception on their own sessions — before
    // auto-attach arming they bypassed the page's Fetch session.
    let private = serve(&[("/secret", "real-secret")]);
    let app = r#"<!doctype html><title>sw-app</title><body><script>
        window.__out = [];
        navigator.serviceWorker.addEventListener('message', e => window.__out.push(e.data));
        window.askSw = u => navigator.serviceWorker.controller.postMessage(u);
        window.worker = new Worker('/worker.js');
        window.worker.onmessage = e => window.__out.push(e.data);
        window.askWorker = u => window.worker.postMessage(u);
        navigator.serviceWorker.register('/sw.js')
          .then(() => navigator.serviceWorker.ready)
          .then(() => {{ document.title = 'sw-ready'; }});
        </script></body>"#;
    let app: &'static str = app;
    let sw_js: &'static str = "self.addEventListener('install', () => self.skipWaiting());\
        self.addEventListener('activate', e => e.waitUntil(clients.claim()));\
        self.addEventListener('message', async e => {\
          try { const r = await fetch(e.data); e.source.postMessage('sw:' + r.status + ':' + await r.text()); }\
          catch (err) { e.source.postMessage('sw:error'); } });";
    let worker_js: &'static str = "self.onmessage = async e => {\
          try { const r = await fetch(e.data); postMessage('worker:' + r.status + ':' + await r.text()); }\
          catch (err) { postMessage('worker:error'); } };";
    let routes: &'static [(&'static str, &'static str)] = Box::leak(
        vec![
            ("/app", app),
            ("/sw.js", sw_js),
            ("/worker.js", worker_js),
            ("/api.json", "{\"ok\":true}"),
        ]
        .into_boxed_slice(),
    );
    let base = serve(routes);
    let policy = NavigationPolicy::new(NetworkPolicy {
        allow_private_urls: vec![base.clone()],
        ..Default::default()
    });
    let Some(b) = browser_custom(
        "sw-intercept",
        policy,
        OptimizationConfig {
            max_concurrent_sessions: 2,
            ..Default::default()
        },
    ) else {
        return;
    };
    let handle = b
        .new_session_with(
            "agent-a",
            jx_core::BrowserMode::Lightweight,
            Permission::Network,
        )
        .unwrap();
    let mut s = handle.lock().unwrap();
    // Route rule fulfilled for a service-worker fetch: answered
    // locally on the SW session, no network/DNS.
    s.routes
        .add(
            "https://mocked.invalid/*",
            RouteAction::Fulfill {
                status: 200,
                headers: vec![("Access-Control-Allow-Origin".into(), "*".into())],
                body: "sw-mocked".into(),
            },
        )
        .unwrap();
    let page = s.active().unwrap();
    page.goto(&format!("{base}/app")).unwrap();
    page.wait_for_function("document.title === 'sw-ready'")
        .unwrap();
    // Wait until the SW controls the page.
    page.wait_for_function("!!navigator.serviceWorker.controller")
        .unwrap();

    let ask_and_wait = |page: &mut jx_session::Page, expr: &str, needle: &str| -> String {
        page.evaluate(expr).unwrap();
        let deadline = std::time::Instant::now() + Duration::from_secs(10);
        loop {
            let out = page
                .evaluate("window.__out.join('|')")
                .unwrap()
                .as_str()
                .unwrap_or("")
                .to_string();
            if out.contains(needle) {
                return out;
            }
            assert!(
                std::time::Instant::now() < deadline,
                "waiting for {needle:?} in {out:?}"
            );
            std::thread::sleep(Duration::from_millis(100));
        }
    };

    // Allowlisted API from the SW: allowed.
    let out = ask_and_wait(page, &format!("window.askSw('{base}/api.json')"), "sw:200");
    assert!(out.contains("{\"ok\":true}"), "{out}");
    // Private non-allowlisted origin from the SW: blocked, secret
    // never arrives (the server would have returned it).
    let out = ask_and_wait(
        page,
        &format!("window.askSw('{private}/secret')"),
        "sw:error",
    );
    assert!(!out.contains("real-secret"), "{out}");
    // Route-ruled URL from the SW: fulfilled locally.
    let out = ask_and_wait(
        page,
        "window.askSw('https://mocked.invalid/data')",
        "sw:200:sw-mocked",
    );
    assert!(out.contains("sw-mocked"), "{out}");
    // Dedicated worker: same policy.
    let out = ask_and_wait(
        page,
        &format!("window.askWorker('{private}/secret')"),
        "worker:error",
    );
    assert!(!out.contains("real-secret"), "{out}");
    let out = ask_and_wait(
        page,
        &format!("window.askWorker('{base}/api.json')"),
        "worker:200",
    );
    assert!(out.contains("{\"ok\":true}"), "{out}");
    drop(s);

    // Context mode (flat-mode page session in a shared process): the
    // SW child session must still be armed and policy-checked.
    let handle = b
        .new_session_context(
            "agent-a",
            jx_core::BrowserMode::Lightweight,
            Permission::Network,
            None,
            &[],
            0,
        )
        .unwrap();
    let mut s = handle.lock().unwrap();
    assert!(s.process.is_shared());
    let page = s.active().unwrap();
    page.goto(&format!("{base}/app")).unwrap();
    page.wait_for_function("document.title === 'sw-ready'")
        .unwrap();
    page.wait_for_function("!!navigator.serviceWorker.controller")
        .unwrap();
    let out = ask_and_wait(
        page,
        &format!("window.askSw('{private}/secret')"),
        "sw:error",
    );
    assert!(!out.contains("real-secret"), "context SW: {out}");
    let out = ask_and_wait(page, &format!("window.askSw('{base}/api.json')"), "sw:200");
    assert!(out.contains("{\"ok\":true}"), "context SW: {out}");
    drop(s);
    b.shutdown();
}

#[test]
fn response_body_capture_is_opt_in_capped_and_in_har() {
    let big: &'static str = Box::leak("x".repeat(5000).into_boxed_str());
    let routes: &'static [(&'static str, &'static str)] = Box::leak(
        vec![
            (
                "/app",
                "<!doctype html><title>body</title><body><script>\
                 window.go = async () => { \
                   await fetch('/api.json').then(r => r.text()); \
                   await fetch('/big.json').then(r => r.text()); \
                   await fetch('/img.png').then(r => r.text()); \
                   document.title = 'done'; };\
                 </script></body>",
            ),
            ("/api.json", "{\"hello\":\"world\"}"),
            ("/big.json", big),
            ("/img.png", "not-really-a-png"),
        ]
        .into_boxed_slice(),
    );
    let base = serve(routes);
    let policy = NavigationPolicy::new(NetworkPolicy {
        allow_private_urls: vec![base.clone()],
        ..Default::default()
    });
    let Some(b) = browser_custom(
        "body-capture",
        policy,
        OptimizationConfig {
            max_concurrent_sessions: 2,
            ..Default::default()
        },
    ) else {
        return;
    };
    let handle = b
        .new_session_with(
            "agent-a",
            jx_core::BrowserMode::Lightweight,
            Permission::Network,
        )
        .unwrap();
    let mut s = handle.lock().unwrap();
    let page = s.active().unwrap();
    page.goto(&format!("{base}/app")).unwrap();

    // Off by default: no bodies recorded.
    page.evaluate("window.go()").unwrap();
    page.wait_for_function("document.title === 'done'").unwrap();
    let events = page.network_events();
    assert!(
        events.iter().all(|e| e.body.is_none()),
        "bodies must not be captured by default: {events:?}"
    );

    // Enable with a small per-body cap, fetch again.
    let state = s.set_body_capture(true, Some(1024)).unwrap();
    assert_eq!(state["enabled"], true);
    assert_eq!(state["max_body_bytes"], 1024);
    let page = s.active().unwrap();
    page.evaluate("document.title = 'again'; window.go()")
        .unwrap();
    page.wait_for_function("document.title === 'done'").unwrap();
    // Body fetch happens on drain; poll briefly.
    let deadline = std::time::Instant::now() + Duration::from_secs(10);
    let events = loop {
        let events = page.network_events();
        if events
            .iter()
            .any(|e| e.body.as_deref() == Some("{\"hello\":\"world\"}"))
        {
            break events;
        }
        assert!(
            std::time::Instant::now() < deadline,
            "body not captured: {events:?}"
        );
        std::thread::sleep(Duration::from_millis(100));
    };
    let api = events
        .iter()
        .find(|e| e.body.as_deref() == Some("{\"hello\":\"world\"}"))
        .unwrap();
    assert_eq!(api.body_encoding.as_deref(), Some("utf-8"));
    assert!(!api.body_truncated);
    // Oversized body truncated to the cap and flagged.
    let big_ev = events
        .iter()
        .find(|e| e.url.contains("/big.json") && e.event == "response" && e.body.is_some())
        .expect("big body captured");
    assert_eq!(big_ev.body.as_ref().unwrap().len(), 1024);
    assert!(big_ev.body_truncated);
    assert!(big_ev.body_bytes.unwrap() >= 5000);
    // Non-allowlisted content type never stored.
    assert!(
        events
            .iter()
            .filter(|e| e.url.contains("/img.png"))
            .all(|e| e.body.is_none()),
        "image body must not be captured"
    );
    // HAR carries the captured body as content.text.
    let har = page.har();
    let entries = har["log"]["entries"].as_array().unwrap();
    assert!(
        entries
            .iter()
            .any(|e| e["response"]["content"]["text"] == "{\"hello\":\"world\"}"),
        "HAR missing captured body: {har}"
    );
    // Disabling stops capture for later fetches.
    s.set_body_capture(false, None).unwrap();
    let page = s.active().unwrap();
    page.clear_network_log();
    page.evaluate("document.title = 'again'; window.go()")
        .unwrap();
    page.wait_for_function("document.title === 'done'").unwrap();
    let events = page.network_events();
    assert!(
        events.iter().all(|e| e.body.is_none()),
        "capture off must record no bodies: {events:?}"
    );
    drop(s);
    b.shutdown();
}

#[test]
fn recording_export_replay_and_frame_bundle() {
    let Some(b) = browser("recording") else {
        return;
    };
    let base = serve(&[(
        "/app",
        r#"<!doctype html><html><head><title>App</title></head><body>
            <label for="name">Name</label><input id="name">
            <button id="save" onclick="document.getElementById('out').innerText =
              'saved:' + document.getElementById('name').value">Save</button>
            <div id="out"></div>
            <div id="tick">0</div>
            <script>
              let n = 0;
              setInterval(() => {
                n++;
                document.getElementById('tick').innerText = String(n);
                document.body.style.background = n % 2 ? '#fee' : '#efe';
              }, 100);
            </script>
            </body></html>"#,
    )]);
    // Record a flow with a secret typed value and a token-bearing URL.
    let export = {
        let handle = b.new_session("agent-a").unwrap();
        let mut s = handle.lock().unwrap();
        let page = s.active().unwrap();
        page.goto(&format!("{base}/app?token=supersecret")).unwrap();
        page.fill(&Locator::css("#name"), "ada-lovelace").unwrap();
        page.click(&Locator::css("#save")).unwrap();
        page.wait_for_text("saved:ada-lovelace", None, false, Duration::from_secs(5))
            .unwrap();
        page.recording_export()
    };
    let exported = serde_json::to_string(&export).unwrap();
    assert!(
        !exported.contains("ada-lovelace") && !exported.contains("supersecret"),
        "export must not contain typed text or URL tokens: {exported}"
    );
    let steps = export["steps"].as_array().unwrap();
    assert_eq!(steps.len(), 4, "goto/fill/click/wait steps: {export}");
    assert_eq!(steps[0]["action"], "goto");
    assert!(
        steps[0]["url"].as_str().unwrap().starts_with("{{url_"),
        "credential URL must be a placeholder: {export}"
    );
    assert!(export["typescript"]
        .as_str()
        .unwrap()
        .contains("process.env.FILL_"));
    assert!(export["python"]
        .as_str()
        .unwrap()
        .contains("os.environ.get"));
    // Playwright codegen: placeholders from env, wait step asserted.
    let pw_ts = export["playwright_typescript"].as_str().unwrap();
    assert!(pw_ts.contains("@playwright/test"), "{pw_ts}");
    assert!(pw_ts.contains("process.env.FILL_"), "{pw_ts}");
    assert!(pw_ts.contains("toContainText(wait_text_"), "{pw_ts}");
    assert!(export["playwright_python"]
        .as_str()
        .unwrap()
        .contains("sync_playwright"));
    assert!(export["pytest"]
        .as_str()
        .unwrap()
        .contains("def test_recorded_flow(page"));
    // Replay on a fresh session with substitutions.
    let placeholders = export["placeholders"].as_array().unwrap();
    let mut subs = serde_json::Map::new();
    for p in placeholders {
        let name = p["name"].as_str().unwrap();
        let value = match p["kind"].as_str().unwrap() {
            "url" => format!("{base}/app"),
            "fill" => "grace-hopper".to_string(),
            "wait_text" => "saved:grace-hopper".to_string(),
            other => panic!("unexpected placeholder kind {other}"),
        };
        subs.insert(name.to_string(), serde_json::json!(value));
    }
    {
        let handle = b.new_session("agent-b").unwrap();
        let mut s = handle.lock().unwrap();
        let page = s.active().unwrap();
        // Evaluate steps are rejected before anything runs.
        let err = page
            .replay(
                &serde_json::json!([{ "action": "evaluate", "expression": "1" }]),
                &serde_json::json!({}),
                Duration::from_secs(5),
                true,
            )
            .unwrap_err();
        assert_eq!(err.kind, jx_core::ErrorKind::PermissionDenied);
        let report = page
            .replay(
                &export["steps"],
                &serde_json::Value::Object(subs),
                Duration::from_secs(10),
                true,
            )
            .unwrap();
        assert_eq!(report["failed_at"], serde_json::Value::Null, "{report}");
        assert_eq!(report["steps_run"], 4);
        assert_eq!(
            page.evaluate("document.getElementById('out').innerText")
                .unwrap(),
            serde_json::json!("saved:grace-hopper")
        );
        // Replay did not append itself to this session's recording.
        assert_eq!(
            page.recording_export()["steps"].as_array().unwrap().len(),
            0
        );
        // Frame bundle on the animated page: bounded, timed, JPEG.
        let bundle = page.capture_frame_bundle(1200, 10, 60, 800, 600).unwrap();
        assert_eq!(bundle["format"], "jpeg-frame-bundle");
        let frames = bundle["frames"].as_array().unwrap();
        assert!(
            !frames.is_empty(),
            "animated page must yield frames: {bundle}"
        );
        assert!(frames.len() <= 10);
        assert!(frames[0]["data"].as_str().unwrap().len() > 100);
        let mut last = 0u64;
        for f in frames {
            let at = f["at_ms"].as_u64().unwrap();
            assert!(at >= last, "at_ms must be monotonic");
            last = at;
        }
        // Bounds are enforced.
        assert!(page.capture_frame_bundle(50, 10, 60, 800, 600).is_err());
        assert!(page
            .capture_frame_bundle(1000, 10_000, 60, 800, 600)
            .is_err());
    }
    b.shutdown();
}

#[test]
#[cfg(unix)]
fn pipe_transport_session_end_to_end_and_context_mode() {
    // Pipe mode: no DevTools TCP listener; navigate/snapshot/click,
    // a second tab, raw-CDP refusal, and context mode on the shared
    // pipe process must all work (or fail explicitly).
    let policy = NavigationPolicy::new(NetworkPolicy {
        block_private_addresses: false,
        ..Default::default()
    });
    let Some(b) = browser_custom_transport(
        "pipe",
        policy,
        OptimizationConfig {
            max_concurrent_sessions: 4,
            ..Default::default()
        },
        jx_core::CdpTransport::Pipe,
    ) else {
        return;
    };
    let base = serve(ROUTES);
    {
        let handle = b.new_session("agent-a").expect("pipe session");
        let mut s = handle.lock().unwrap();
        assert_eq!(s.process.addr(), None, "pipe mode has no DevTools port");
        assert_eq!(s.info().transport, "pipe");
        // Raw CDP endpoint needs the TCP socket pipe mode removes.
        let err = s.cdp_browser_endpoint().unwrap_err();
        assert!(
            err.message.contains("pipe transport"),
            "explicit pipe refusal: {}",
            err.message
        );
        // devtools_version still answers, without a ws URL.
        let version = s.devtools_version().unwrap();
        assert!(version.browser.contains("Chrome"));
        assert!(version.web_socket_debugger_url.is_none());
        let page = s.active().expect("page");
        page.goto(&format!("{base}/form")).expect("goto");
        assert_eq!(page.title().unwrap(), "Form Page");
        let elements = page
            .get_interactive_elements(&InteractiveQuery::default())
            .unwrap();
        assert!(!elements.is_empty(), "snapshot over pipe");
        page.fill(&Locator::css("#email"), "ada@example.com")
            .unwrap();
        page.click(&Locator::css("#submit")).unwrap();
        let out = page
            .evaluate("document.getElementById('out').innerText")
            .unwrap();
        assert_eq!(out.as_str(), Some("submitted:ada@example.com:free"));
        // Second tab over the same pipe.
        let mut opts = jx_session::SessionOptions::new(
            "agent-a",
            std::path::PathBuf::from("/bin/true"),
            std::path::PathBuf::from("/tmp"),
        );
        opts.policy = NavigationPolicy::new(NetworkPolicy {
            block_private_addresses: false,
            ..Default::default()
        });
        s.new_page(&opts).expect("second tab over pipe");
        assert_eq!(s.pages.len(), 2);
        let page = s.active().expect("page");
        page.goto(&format!("{base}/other")).expect("goto tab 2");
        assert_eq!(page.title().unwrap(), "Other Page");
    }
    // Context mode over a shared pipe process: cookies stay isolated.
    let mut pids = Vec::new();
    for owner in ["agent-a", "agent-b"] {
        let handle = b
            .new_session_context(
                owner,
                jx_core::BrowserMode::Lightweight,
                Permission::Interact,
                None,
                &[],
                0,
            )
            .expect("pipe context session");
        let mut s = handle.lock().unwrap();
        assert_eq!(s.process.addr(), None);
        assert_eq!(s.info().transport, "pipe");
        pids.push(s.process.pid());
        let page = s.active().expect("page");
        page.goto(&format!("{base}/form")).expect("goto");
        if owner == "agent-a" {
            page.evaluate("document.cookie = 'who=a; path=/'; 'ok'")
                .unwrap();
        } else {
            let cookie = page.evaluate("document.cookie").unwrap();
            assert_eq!(
                cookie.as_str(),
                Some(""),
                "context cookies isolated over pipe"
            );
        }
    }
    assert_eq!(pids[0], pids[1], "contexts share the pipe process");
    b.shutdown();
}

#[test]
fn popups_are_intercepted_adopted_and_permissions_apply() {
    // Only the main origin is allowlisted for private access. A
    // popup to the second loopback origin must be stopped by Fetch
    // interception armed before its first navigation — popups used
    // to navigate with no interception at all.
    let secret = serve(&[(
        "/secret",
        "<!doctype html><title>Secret</title><body>SECRET-DATA</body>",
    )]);
    let base = serve(&[
        (
            "/popups",
            r#"<!doctype html><title>Popups</title><body>
            <button id="open-allowed" onclick="window.open('/child','_blank')">allowed</button>
            <button id="open-secret" onclick="window.open(window.__secret,'_blank')">secret</button>
            </body>"#,
        ),
        (
            "/child",
            "<!doctype html><title>Child</title><body>child-page</body>",
        ),
    ]);
    let policy = NavigationPolicy::new(NetworkPolicy {
        allow_private_urls: vec![base.clone()],
        ..Default::default()
    });
    let Some(b) = browser_custom(
        "popups",
        policy,
        OptimizationConfig {
            max_concurrent_sessions: 2,
            ..Default::default()
        },
    ) else {
        return;
    };
    let handle = b.new_session("agent-a").unwrap();
    let mut s = handle.lock().unwrap();
    let opener_tab = s.pages[0].id.to_string();
    s.active().unwrap().goto(&format!("{base}/popups")).unwrap();
    s.active()
        .unwrap()
        .evaluate(&format!("window.__secret = '{secret}/secret'"))
        .unwrap();

    // Allowed popup: captured with opener, adopted, focusable.
    s.active()
        .unwrap()
        .click(&Locator::css("#open-allowed"))
        .unwrap();
    let popup = s
        .wait_for_popup(Duration::from_secs(10), None, Some("/child"))
        .unwrap();
    assert_eq!(popup["state"], "adopted", "popup: {popup}");
    assert_eq!(popup["opener_tab_id"], opener_tab.as_str());
    let child_tab = popup["tab_id"].as_str().unwrap().to_string();
    let seq = popup["seq"].as_u64().unwrap();
    s.focus_page(&child_tab).unwrap();
    s.active()
        .unwrap()
        .wait_for_function("document.body && document.body.innerText.includes('child-page')")
        .unwrap();
    s.focus_page(&opener_tab).unwrap();

    // Secret popup: adopted as a tab but its navigation is blocked.
    s.active()
        .unwrap()
        .click(&Locator::css("#open-secret"))
        .unwrap();
    let popup = s
        .wait_for_popup(Duration::from_secs(10), Some(seq), Some("/secret"))
        .unwrap();
    assert_eq!(popup["state"], "adopted", "popup: {popup}");
    let secret_tab = popup["tab_id"].as_str().unwrap().to_string();
    let seq = popup["seq"].as_u64().unwrap();
    s.focus_page(&secret_tab).unwrap();
    std::thread::sleep(Duration::from_millis(500));
    let text = s.active().unwrap().text().unwrap_or_default();
    assert!(
        !text.contains("SECRET-DATA"),
        "popup reached non-allowlisted private origin: {text}"
    );
    s.focus_page(&opener_tab).unwrap();

    // Auto-close policy: popup closed, tab count unchanged.
    s.set_popup_policy(jx_session::PopupPolicy::AutoClose);
    let tabs_before = s.info().tabs.len();
    s.active()
        .unwrap()
        .click(&Locator::css("#open-allowed"))
        .unwrap();
    let popup = s
        .wait_for_popup(Duration::from_secs(10), Some(seq), None)
        .unwrap();
    assert_eq!(popup["state"], "auto_closed", "popup: {popup}");
    assert_eq!(s.info().tabs.len(), tabs_before);
    s.set_popup_policy(jx_session::PopupPolicy::Allow);

    // Permissions: grant reflected in navigator.permissions, deny
    // overrides, list records, reset clears.
    s.set_permission("geolocation", "granted", None).unwrap();
    let state = s
        .active()
        .unwrap()
        .evaluate("navigator.permissions.query({name:'geolocation'}).then(p => p.state)")
        .unwrap();
    assert_eq!(state, serde_json::json!("granted"));
    s.set_permission("geolocation", "denied", None).unwrap();
    let state = s
        .active()
        .unwrap()
        .evaluate("navigator.permissions.query({name:'geolocation'}).then(p => p.state)")
        .unwrap();
    assert_eq!(state, serde_json::json!("denied"));
    let listed = s.list_permissions();
    assert!(
        listed["permissions"]
            .as_array()
            .unwrap()
            .iter()
            .any(|p| p["permission"] == "geolocation" && p["setting"] == "denied"),
        "list: {listed}"
    );
    assert!(s.set_permission("root-access", "granted", None).is_err());
    assert!(s
        .set_permission("camera", "granted", Some("http://example.com/path"))
        .is_err());
    s.reset_permissions().unwrap();
    assert_eq!(
        s.list_permissions()["permissions"]
            .as_array()
            .unwrap()
            .len(),
        0
    );

    // Tab lifecycle events recorded across the flow.
    let events = s.tab_events();
    let kinds: Vec<&str> = events["events"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|e| e["type"].as_str())
        .collect();
    for expected in [
        "tab_opened",
        "popup_opened",
        "popup_auto_closed",
        "tab_navigated",
    ] {
        assert!(kinds.contains(&expected), "missing {expected} in {kinds:?}");
    }
    drop(s);
    b.shutdown();
}

#[test]
fn context_mode_popups_are_adopted_per_tenant_and_policy_checked() {
    // Wave-3 integration: popup watcher in context mode must only
    // adopt/arm its own context's popups; the other tenant sharing
    // the process must be unaffected, and a popup to a
    // non-allowlisted private origin must still be blocked.
    let secret = serve(&[(
        "/secret",
        "<!doctype html><title>Secret</title><body>SECRET-DATA</body>",
    )]);
    let base = serve(&[
        (
            "/popups",
            r#"<!doctype html><title>Popups</title><body>
            <button id="open-allowed" onclick="window.open('/child','_blank')">allowed</button>
            <button id="open-secret" onclick="window.open(window.__secret,'_blank')">secret</button>
            </body>"#,
        ),
        (
            "/child",
            "<!doctype html><title>Child</title><body>child-page</body>",
        ),
    ]);
    let policy = NavigationPolicy::new(NetworkPolicy {
        allow_private_urls: vec![base.clone()],
        ..Default::default()
    });
    let Some(b) = browser_custom(
        "ctx-popups",
        policy,
        OptimizationConfig {
            max_concurrent_sessions: 4,
            ..Default::default()
        },
    ) else {
        return;
    };
    let ha = b
        .new_session_context(
            "agent-a",
            jx_core::BrowserMode::Lightweight,
            Permission::Interact,
            None,
            &[],
            0,
        )
        .unwrap();
    let hb = b
        .new_session_context(
            "agent-b",
            jx_core::BrowserMode::Lightweight,
            Permission::Interact,
            None,
            &[],
            0,
        )
        .unwrap();
    let mut sa = ha.lock().unwrap();
    let mut sb = hb.lock().unwrap();
    assert_eq!(sa.process.pid(), sb.process.pid(), "shared process");
    sa.active()
        .unwrap()
        .goto(&format!("{base}/popups"))
        .unwrap();
    sa.active()
        .unwrap()
        .evaluate(&format!("window.__secret = '{secret}/secret'; 'ok'"))
        .unwrap();
    sb.active().unwrap().goto(&format!("{base}/child")).unwrap();
    let b_tabs = sb.info().tabs.len();

    sa.active()
        .unwrap()
        .click(&Locator::css("#open-allowed"))
        .unwrap();
    let popup = sa
        .wait_for_popup(Duration::from_secs(10), None, Some("/child"))
        .unwrap();
    assert_eq!(popup["state"], "adopted", "popup: {popup}");
    let child_tab = popup["tab_id"].as_str().unwrap().to_string();
    let seq = popup["seq"].as_u64().unwrap();
    sa.focus_page(&child_tab).unwrap();
    sa.active()
        .unwrap()
        .wait_for_function("document.body && document.body.innerText.includes('child-page')")
        .unwrap();
    assert_eq!(sb.info().tabs.len(), b_tabs, "other tenant unaffected");
    assert!(
        sb.popups()["popups"].as_array().unwrap().is_empty(),
        "other tenant sees no popups"
    );

    // Back to opener, secret popup blocked in context mode too.
    let opener = sa.pages[0].id.to_string();
    sa.focus_page(&opener).unwrap();
    sa.active()
        .unwrap()
        .click(&Locator::css("#open-secret"))
        .unwrap();
    let popup = sa
        .wait_for_popup(Duration::from_secs(10), Some(seq), Some("/secret"))
        .unwrap();
    assert_eq!(popup["state"], "adopted", "popup: {popup}");
    let secret_tab = popup["tab_id"].as_str().unwrap().to_string();
    sa.focus_page(&secret_tab).unwrap();
    std::thread::sleep(Duration::from_millis(500));
    let text = sa.active().unwrap().text().unwrap_or_default();
    assert!(
        !text.contains("SECRET-DATA"),
        "context popup reached non-allowlisted private origin: {text}"
    );
    assert_eq!(
        sb.info().tabs.len(),
        b_tabs,
        "other tenant still unaffected"
    );
    drop(sa);
    drop(sb);
    b.shutdown();
}

#[cfg(unix)]
#[test]
fn pipe_mode_popups_are_adopted_and_policy_checked() {
    // Wave-3 integration: popup watcher + adoption over the pipe
    // transport (no DevTools TCP listener to dial per-target).
    let secret = serve(&[(
        "/secret",
        "<!doctype html><title>Secret</title><body>SECRET-DATA</body>",
    )]);
    let base = serve(&[
        (
            "/popups",
            r#"<!doctype html><title>Popups</title><body>
            <button id="open-allowed" onclick="window.open('/child','_blank')">allowed</button>
            <button id="open-secret" onclick="window.open(window.__secret,'_blank')">secret</button>
            </body>"#,
        ),
        (
            "/child",
            "<!doctype html><title>Child</title><body>child-page</body>",
        ),
    ]);
    let policy = NavigationPolicy::new(NetworkPolicy {
        allow_private_urls: vec![base.clone()],
        ..Default::default()
    });
    let Some(b) = browser_custom_transport(
        "pipe-popups",
        policy,
        OptimizationConfig {
            max_concurrent_sessions: 2,
            ..Default::default()
        },
        jx_core::CdpTransport::Pipe,
    ) else {
        return;
    };
    let handle = b.new_session("agent-a").unwrap();
    let mut s = handle.lock().unwrap();
    assert_eq!(s.info().transport, "pipe");
    assert_eq!(s.process.addr(), None);
    let opener = s.pages[0].id.to_string();
    s.active().unwrap().goto(&format!("{base}/popups")).unwrap();
    s.active()
        .unwrap()
        .evaluate(&format!("window.__secret = '{secret}/secret'; 'ok'"))
        .unwrap();
    s.active()
        .unwrap()
        .click(&Locator::css("#open-allowed"))
        .unwrap();
    let popup = s
        .wait_for_popup(Duration::from_secs(10), None, Some("/child"))
        .unwrap();
    assert_eq!(popup["state"], "adopted", "popup: {popup}");
    let child_tab = popup["tab_id"].as_str().unwrap().to_string();
    let seq = popup["seq"].as_u64().unwrap();
    s.focus_page(&child_tab).unwrap();
    s.active()
        .unwrap()
        .wait_for_function("document.body && document.body.innerText.includes('child-page')")
        .unwrap();
    s.focus_page(&opener).unwrap();
    s.active()
        .unwrap()
        .click(&Locator::css("#open-secret"))
        .unwrap();
    let popup = s
        .wait_for_popup(Duration::from_secs(10), Some(seq), Some("/secret"))
        .unwrap();
    assert_eq!(popup["state"], "adopted", "popup: {popup}");
    let secret_tab = popup["tab_id"].as_str().unwrap().to_string();
    s.focus_page(&secret_tab).unwrap();
    std::thread::sleep(Duration::from_millis(500));
    let text = s.active().unwrap().text().unwrap_or_default();
    assert!(
        !text.contains("SECRET-DATA"),
        "pipe popup reached non-allowlisted private origin: {text}"
    );
    drop(s);
    b.shutdown();
}

#[test]
fn shadow_dom_snapshot_locators_actions_and_closed_root() {
    let Some(b) = browser("shadow") else { return };
    let base = serve(&[
        (
            "/shadow",
            r#"<!doctype html><html><head><title>Shadow</title></head><body>
            <h1>Components</h1>
            <button id="light-save" onclick="window.__out='light-save'">Save</button>
            <x-login></x-login>
            <x-outer></x-outer>
            <x-dup></x-dup>
            <x-closed></x-closed>
            <x-slot><button id="slotted" onclick="window.__out='slotted'">Slotted Go</button></x-slot>
            <iframe name="shadow-frame" width="400" height="200" src="/frame"></iframe>
            <script>
            class XLogin extends HTMLElement { connectedCallback() {
              const r = this.attachShadow({mode:'open'});
              r.innerHTML = '<label for="email">Shadow Email</label>' +
                '<input id="email" placeholder="shadow@example.com">' +
                '<input id="agree" type="checkbox">' +
                '<select id="plan"><option value="free">Free</option><option value="pro">Pro</option></select>' +
                '<input id="up" type="file">' +
                '<a href="/shadow">Shadow Link</a>' +
                '<button id="go">Shadow Go</button><p>shadow body text</p>';
              r.getElementById('go').onclick = () => {
                window.__out = 'shadow:' + r.getElementById('email').value + ':' +
                  r.getElementById('agree').checked + ':' + r.getElementById('plan').value;
              };
              r.getElementById('up').addEventListener('change', e => {
                window.__files = Array.from(e.target.files).map(f => f.name).join(',');
              });
            }}
            class XInner extends HTMLElement { connectedCallback() {
              const r = this.attachShadow({mode:'open'});
              r.innerHTML = '<input placeholder="nested field">' +
                '<button onclick="window.__out=\'nested-go\'">Nested Go</button>';
            }}
            class XOuter extends HTMLElement { connectedCallback() {
              const r = this.attachShadow({mode:'open'});
              r.innerHTML = '<x-inner></x-inner>';
            }}
            class XDup extends HTMLElement { connectedCallback() {
              const r = this.attachShadow({mode:'open'});
              r.innerHTML = '<button onclick="window.__out=\'shadow-save\'">Save</button>';
            }}
            class XClosed extends HTMLElement { connectedCallback() {
              const r = this.attachShadow({mode:'closed'});
              r.innerHTML = '<button>Closed Go</button><p>closed body text</p>';
            }}
            class XSlot extends HTMLElement { connectedCallback() {
              const r = this.attachShadow({mode:'open'});
              r.innerHTML = '<div><slot></slot></div>';
            }}
            customElements.define('x-login', XLogin);
            customElements.define('x-inner', XInner);
            customElements.define('x-outer', XOuter);
            customElements.define('x-dup', XDup);
            customElements.define('x-closed', XClosed);
            customElements.define('x-slot', XSlot);
            </script></body></html>"#,
        ),
        (
            "/frame",
            r#"<!doctype html><html><head><title>Frame</title></head><body>
            <x-frame></x-frame>
            <script>
            class XFrame extends HTMLElement { connectedCallback() {
              const r = this.attachShadow({mode:'open'});
              r.innerHTML = '<input id="name" placeholder="frame shadow name">' +
                '<button id="go">Frame Shadow Go</button><div id="out"></div>';
              r.getElementById('go').onclick = () => {
                r.getElementById('out').innerText = 'frame:' + r.getElementById('name').value;
              };
            }}
            customElements.define('x-frame', XFrame);
            </script></body></html>"#,
        ),
    ]);
    let handle = b.new_session("agent-shadow").unwrap();
    let mut s = handle.lock().unwrap();
    let page = s.active().unwrap();
    page.goto(&format!("{base}/shadow")).unwrap();

    // Snapshot pierces open + nested roots; closed root stays invisible.
    let snap = page.snapshot().unwrap();
    let names: Vec<&str> = snap
        .elements
        .iter()
        .filter_map(|e| e.accessible_name.as_deref())
        .collect();
    for want in ["Shadow Go", "Shadow Email", "Nested Go", "Slotted Go"] {
        assert!(names.contains(&want), "snapshot missing {want}: {names:?}");
    }
    assert!(
        !names.contains(&"Closed Go"),
        "closed shadow leaked into snapshot: {names:?}"
    );
    let go = snap
        .elements
        .iter()
        .find(|e| e.accessible_name.as_deref() == Some("Shadow Go"))
        .expect("shadow button in snapshot");
    assert!(
        go.selector.as_deref().unwrap_or("").contains(" >> "),
        "shadow selector should show the boundary: {:?}",
        go.selector
    );
    let go_ref = go.reference.clone();
    // Refs are stable across snapshots, including inside shadow roots.
    let snap2 = page.snapshot().unwrap();
    let go2 = snap2
        .elements
        .iter()
        .find(|e| e.accessible_name.as_deref() == Some("Shadow Go"))
        .expect("shadow button in second snapshot");
    assert_eq!(go_ref, go2.reference);

    // Compact + aria + text + links all see open shadow content.
    let compact = page
        .get_compact_page(&jx_compress::CompressOptions::default())
        .unwrap();
    assert!(
        compact
            .elements
            .iter()
            .any(|e| e.label.contains("Nested Go")),
        "compact: {compact:?}"
    );
    let aria = page.aria_snapshot(None).unwrap();
    let aria_text = aria["snapshot"].as_str().unwrap();
    assert!(aria_text.contains("- button \"Shadow Go\""), "{aria_text}");
    assert!(aria_text.contains("- button \"Nested Go\""), "{aria_text}");
    // Closed roots: Chromium's AX tree still names their controls
    // (documented), but no locator/snapshot/text surface can reach them.
    assert!(aria_text.contains("- button \"Closed Go\""), "{aria_text}");
    let text = page.text().unwrap();
    assert!(text.contains("shadow body text"), "{text}");
    assert!(text.contains("Nested Go"), "{text}");
    assert!(!text.contains("closed body text"), "{text}");
    assert_eq!(text.matches("Slotted Go").count(), 1, "{text}");
    let links = page.get_links().unwrap();
    assert!(
        links.iter().any(|l| l["text"] == "Shadow Link"),
        "links: {links:?}"
    );

    // Strict mode counts across the shadow boundary: light "Save" +
    // shadow "Save" is ambiguous; nth picks in composed order.
    let err = page
        .click(&Locator {
            role: Some("button".into()),
            accessible_name: Some("Save".into()),
            exact: Some(true),
            ..Default::default()
        })
        .unwrap_err();
    assert_eq!(err.kind, jx_core::ErrorKind::AmbiguousLocator, "{err}");
    assert!(err.message.contains("matched 2"), "{err}");
    page.click(&Locator {
        role: Some("button".into()),
        accessible_name: Some("Save".into()),
        exact: Some(true),
        nth: Some(1),
        ..Default::default()
    })
    .unwrap();
    assert_eq!(
        page.evaluate("window.__out").unwrap().as_str(),
        Some("shadow-save")
    );

    // Fill by label (inside shadow), check, select, upload, then click
    // by snapshot ref with real mouse events.
    page.fill(
        &Locator {
            label: Some("Shadow Email".into()),
            exact: Some(true),
            ..Default::default()
        },
        "ada@example.com",
    )
    .unwrap();
    page.check(&Locator::css("#agree")).unwrap();
    page.select_option(&Locator::css("#plan"), "pro").unwrap();
    let upload = std::env::temp_dir().join(format!("jx-shadow-upload-{}.txt", std::process::id()));
    std::fs::write(&upload, b"hello").unwrap();
    page.upload_files(
        &Locator::css("#up"),
        &[upload.to_string_lossy().into_owned()],
    )
    .unwrap();
    let _ = std::fs::remove_file(&upload);
    page.wait_for_function("window.__files && window.__files.length > 0")
        .unwrap();
    page.click(&Locator {
        reference: Some(go_ref),
        ..Default::default()
    })
    .unwrap();
    assert_eq!(
        page.evaluate("window.__out").unwrap().as_str(),
        Some("shadow:ada@example.com:true:pro")
    );

    // Nested shadow: placeholder fill + role/name click.
    page.fill(
        &Locator {
            placeholder: Some("nested field".into()),
            ..Default::default()
        },
        "deep",
    )
    .unwrap();
    page.click(&Locator {
        role: Some("button".into()),
        accessible_name: Some("Nested Go".into()),
        exact: Some(true),
        ..Default::default()
    })
    .unwrap();
    assert_eq!(
        page.evaluate("window.__out").unwrap().as_str(),
        Some("nested-go")
    );

    // Waits pierce too; closed-root content is not findable.
    page.wait_for_selector(
        "#go",
        jx_session::page::SelectorState::Visible,
        Duration::from_secs(5),
    )
    .unwrap();
    page.wait_for_text("Nested Go", None, false, Duration::from_secs(5))
        .unwrap();
    let err = page.resolve(&Locator::text("Closed Go")).unwrap_err();
    assert_eq!(err.kind, jx_core::ErrorKind::ElementNotFound, "{err}");

    // Frame + shadow combined.
    page.wait_for_frame(None, Some("/frame"), Duration::from_secs(10))
        .unwrap();
    let listing = page.frames().unwrap();
    let frame_id = listing["frames"]
        .as_array()
        .unwrap()
        .iter()
        .find(|f| f["name"] == "shadow-frame")
        .expect("shadow frame")["id"]
        .as_str()
        .unwrap()
        .to_string();
    page.fill_frame(&frame_id, &Locator::css("#name"), "grace")
        .unwrap();
    page.click_frame(&frame_id, &Locator::css("#go")).unwrap();
    let frame_text = page.text_frame(&frame_id, None).unwrap();
    assert!(frame_text.contains("frame:grace"), "{frame_text}");

    drop(s);
    b.shutdown();
}

#[test]
fn shadow_recording_export_and_replay() {
    let Some(b) = browser("shadow-replay") else {
        return;
    };
    let base = serve(&[(
        "/shadow",
        r#"<!doctype html><html><body><x-login></x-login><script>
          class XLogin extends HTMLElement {
            connectedCallback() {
              const r = this.attachShadow({mode:'open'});
              r.innerHTML = '<label>Email <input id="email"></label>' +
                '<button id="go">Shadow Go</button>';
              r.getElementById('go').onclick = () => {
                window.__out = 'shadow:' + r.getElementById('email').value;
              };
            }
          }
          customElements.define('x-login', XLogin);
        </script></body></html>"#,
    )]);
    // Record a flow whose fill/click targets live in a shadow root.
    let export = {
        let handle = b.new_session("agent-a").unwrap();
        let mut s = handle.lock().unwrap();
        let page = s.active().unwrap();
        page.goto(&format!("{base}/shadow")).unwrap();
        page.fill(
            &Locator {
                label: Some("Email".into()),
                exact: Some(true),
                ..Default::default()
            },
            "ada@example.com",
        )
        .unwrap();
        page.click(&Locator::css("#go")).unwrap();
        assert_eq!(
            page.evaluate("window.__out").unwrap().as_str(),
            Some("shadow:ada@example.com")
        );
        page.recording_export()
    };
    let exported = serde_json::to_string(&export).unwrap();
    assert!(
        !exported.contains("ada@example.com"),
        "typed text must stay a placeholder: {exported}"
    );
    let mut subs = serde_json::Map::new();
    for p in export["placeholders"].as_array().unwrap() {
        let name = p["name"].as_str().unwrap();
        let value = match p["kind"].as_str().unwrap() {
            "fill" => "grace@example.com".to_string(),
            other => panic!("unexpected placeholder kind {other}"),
        };
        subs.insert(name.to_string(), serde_json::json!(value));
    }
    // Replay pierces the shadow root on a fresh session.
    {
        let handle = b.new_session("agent-b").unwrap();
        let mut s = handle.lock().unwrap();
        let page = s.active().unwrap();
        let report = page
            .replay(
                &export["steps"],
                &serde_json::Value::Object(subs),
                Duration::from_secs(10),
                true,
            )
            .unwrap();
        assert_eq!(report["failed_at"], serde_json::Value::Null, "{report}");
        assert_eq!(
            page.evaluate("window.__out").unwrap().as_str(),
            Some("shadow:grace@example.com")
        );
    }
    b.shutdown();
}

#[test]
fn checkpoint_resume_across_restart() {
    let Some(b) = browser("checkpoint") else {
        return;
    };
    let paths = b.handle.paths.clone();
    let base = serve(&[
        (
            "/app",
            r#"<!doctype html><title>App</title><body><div id="out"></div>
            <script>
              document.getElementById('out').innerText =
                (document.cookie.includes('session=abc123') ? 'cookie ' : '') +
                (localStorage.getItem('token') === 'xyz' ? 'storage' : '');
            </script></body>"#,
        ),
        (
            "/other",
            "<!doctype html><title>Other</title><body>other</body>",
        ),
    ]);
    let session_id;
    {
        let handle = b
            .new_session_profile(
                "agent-a",
                jx_core::BrowserMode::Lightweight,
                Permission::Admin,
                None,
            )
            .expect("session");
        let mut s = handle.lock().unwrap();
        session_id = s.id.clone();
        s.active()
            .unwrap()
            .goto(&format!("{base}/app?token=secret123"))
            .expect("goto");
        s.active()
            .unwrap()
            .evaluate(
                "document.cookie = 'session=abc123; path=/'; localStorage.setItem('token', 'xyz'); 'ok'",
            )
            .unwrap();
        s.set_emulation(
            &jx_session::emulation::EmulationOptions::from_json(&serde_json::json!({
                "viewport": { "width": 800, "height": 600 },
                "locale": "de-DE"
            }))
            .unwrap(),
        )
        .unwrap();
        s.set_dialog_policy(
            jx_session::DialogPolicy::Accept,
            Some("prompt-secret".into()),
        )
        .unwrap();
        s.set_popup_policy(jx_session::PopupPolicy::AutoClose);
        s.routes
            .add(
                "https://blocked.invalid/*",
                jx_network::routing::RouteAction::Abort {
                    error_reason: "BlockedByClient".into(),
                },
            )
            .unwrap();
        s.routes
            .add(
                "https://mock.invalid/*",
                jx_network::routing::RouteAction::Fulfill {
                    status: 200,
                    headers: vec![
                        ("content-type".into(), "text/plain".into()),
                        ("authorization".into(), "Bearer planted-secret".into()),
                    ],
                    body: "secret-body".into(),
                },
            )
            .unwrap();
        s.set_body_capture(true, None).unwrap();
        // Second tab, left active.
        let mut opts = jx_session::session::SessionOptions::new(
            "agent-a",
            std::path::PathBuf::new(),
            std::env::temp_dir().join("jx-test-unused"),
        );
        opts.policy = s.policy.clone();
        s.new_page(&opts).unwrap();
        s.active().unwrap().goto(&format!("{base}/other")).unwrap();
    }
    let meta = b
        .create_checkpoint(&session_id, "agent-a", Some("resume"), Some(3600))
        .expect("checkpoint");
    let checkpoint_id = meta["checkpoint_id"].as_str().unwrap().to_string();
    assert_eq!(meta["tabs"].as_array().unwrap().len(), 2);
    assert_eq!(meta["active_tab"], 1);
    assert_eq!(meta["fulfill_bodies_dropped"], 1);
    assert!(
        !meta.to_string().contains("secret123"),
        "meta must redact tab URL tokens: {meta}"
    );
    // The file is a 0600 credential, but fulfill bodies/headers and
    // dialog prompt text are never persisted.
    let file = paths
        .checkpoints
        .join("agent-a")
        .join(format!("{checkpoint_id}.json"));
    let raw = std::fs::read_to_string(&file).unwrap();
    assert!(!raw.contains("secret-body"), "fulfill body persisted");
    assert!(!raw.contains("planted-secret"), "fulfill header persisted");
    assert!(!raw.contains("prompt-secret"), "prompt text persisted");
    assert!(raw.contains("abc123"), "cookie should be checkpointed");
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mode = std::fs::metadata(&file).unwrap().permissions().mode();
        assert_eq!(mode & 0o777, 0o600, "checkpoint file mode {mode:o}");
        let dir_mode = std::fs::metadata(file.parent().unwrap())
            .unwrap()
            .permissions()
            .mode();
        assert_eq!(dir_mode & 0o777, 0o700, "checkpoint dir mode {dir_mode:o}");
    }
    // Owner isolation: another owner sees/restores/deletes nothing.
    assert_eq!(
        b.list_checkpoints("agent-b").unwrap()["checkpoints"]
            .as_array()
            .unwrap()
            .len(),
        0
    );
    assert!(b
        .restore_checkpoint(
            "agent-b",
            &checkpoint_id,
            None,
            Permission::Interact,
            None,
            &[],
            0,
            jx_core::UsageQuota::default()
        )
        .is_err());
    assert!(b.delete_checkpoint("agent-b", &checkpoint_id).is_err());
    assert!(b
        .create_checkpoint(&session_id, "agent-b", None, None)
        .is_err());

    // Simulate a server restart: shut the manager down, build a new
    // one over the same data directory.
    b.shutdown();
    drop(b);
    let binary = discover_chromium(None).expect("chromium");
    let policy = NavigationPolicy::new(NetworkPolicy {
        block_private_addresses: false,
        ..Default::default()
    });
    let b2 = Browser::new(BrowserHandle {
        binary,
        paths: paths.clone(),
        no_sandbox: true,
        optimization: OptimizationConfig {
            max_concurrent_sessions: 4,
            ..Default::default()
        },
        policy,
        navigation_timeout: Duration::from_secs(20),
        action_timeout: Duration::from_secs(10),
        default_mode: jx_core::BrowserMode::Lightweight,
        headless_shell: None,
        extra_args: Vec::new(),
        transport: jx_core::CdpTransport::Tcp,
    })
    .expect("browser after restart");
    assert_eq!(
        b2.list_checkpoints("agent-a").unwrap()["checkpoints"]
            .as_array()
            .unwrap()
            .len(),
        1
    );
    let (handle, report) = b2
        .restore_checkpoint(
            "agent-a",
            &checkpoint_id,
            None,
            Permission::Admin,
            None,
            &[],
            0,
            jx_core::UsageQuota {
                max_actions: Some(500),
                max_snapshot_bytes: None,
            },
        )
        .expect("restore");
    assert_eq!(report["tabs_restored"], 2, "report: {report}");
    assert!(
        report["warnings"].to_string().contains("fulfill"),
        "warnings name dropped bodies: {report}"
    );
    {
        let mut s = handle.lock().unwrap();
        let info = s.info();
        assert_eq!(info.tabs.len(), 2);
        assert!(info.tabs[0].url.contains("/app"), "tabs: {:?}", info.tabs);
        assert!(info.tabs[1].url.contains("/other"));
        assert!(info.tabs[1].is_active, "active tab restored");
        // Usage counters are not persisted: restore starts fresh,
        // with the caller's quota (never the checkpoint's).
        assert_eq!(info.usage.actions_total, 0);
        assert_eq!(info.usage.quota.max_actions, Some(500));
        assert_eq!(info.takeover.status, "idle");
        // Emulation, policies, routes restored; body capture off.
        assert_eq!(s.emulation_state()["viewport"]["width"], 800);
        assert_eq!(s.emulation_state()["locale"], "de-DE");
        assert_eq!(s.dialog_policy.as_str(), "accept");
        assert_eq!(s.popup_policy().as_str(), "auto_close");
        assert_eq!(s.body_capture_state()["enabled"], false);
        let rules = s.routes.list();
        assert_eq!(rules.len(), 2);
        assert!(matches!(
            &rules[1].action,
            jx_network::routing::RouteAction::Fulfill { body, .. } if body.is_empty()
        ));
        // Cookie + localStorage live again on the first tab.
        let first = info.tabs[0].id.clone();
        s.focus_page(&first).unwrap();
        s.active().unwrap().goto(&format!("{base}/app")).unwrap();
        let out = s
            .active()
            .unwrap()
            .evaluate("document.getElementById('out').innerText")
            .unwrap();
        assert_eq!(out.as_str(), Some("cookie storage"));
        // Fulfill rule answers locally with the (empty) restored body.
        s.active().unwrap().goto("https://mock.invalid/x").unwrap();
        let text = s.active().unwrap().text().unwrap_or_default();
        assert!(!text.contains("secret-body"));
    }
    // Corrupt checkpoint: explicit error on restore, flagged in list.
    let corrupt_id = "chk_0123456789abcdef";
    std::fs::write(
        paths
            .checkpoints
            .join("agent-a")
            .join(format!("{corrupt_id}.json")),
        "{not json",
    )
    .unwrap();
    let list = b2.list_checkpoints("agent-a").unwrap();
    assert!(
        list["checkpoints"]
            .as_array()
            .unwrap()
            .iter()
            .any(|c| c["corrupt"] == true),
        "list flags corrupt: {list}"
    );
    let err = b2
        .restore_checkpoint(
            "agent-a",
            corrupt_id,
            None,
            Permission::Interact,
            None,
            &[],
            0,
            jx_core::UsageQuota::default(),
        )
        .unwrap_err();
    assert!(err.to_string().contains("corrupt"), "err: {err}");
    b2.delete_checkpoint("agent-a", corrupt_id).unwrap();
    b2.delete_checkpoint("agent-a", &checkpoint_id).unwrap();
    assert_eq!(
        b2.list_checkpoints("agent-a").unwrap()["checkpoints"]
            .as_array()
            .unwrap()
            .len(),
        0
    );
    b2.shutdown();
}

#[test]
fn structured_extraction_schema_errors_shadow_frame_and_caps() {
    let Some(b) = browser("extract") else { return };
    let base = serve(&[
        (
            "/shop",
            r#"<!doctype html><html><head><title>Shop</title></head><body>
            <h1>  Spring   Sale </h1>
            <div class="card" data-sku="A1">
              <a class="name" href="/p/1">Widget</a>
              <span class="price">$1,299.00</span>
              <span class="rating">4.5 stars</span>
              <span class="stock">yes</span>
              <ul><li class="tag">new</li><li class="tag">sale</li></ul>
              <x-badge></x-badge>
            </div>
            <div class="card" data-sku="B2">
              <a class="name" href="/p/2">Gadget</a>
              <span class="price">free</span>
              <span class="stock">no</span>
            </div>
            <div class="card" data-sku="C3">
              <a class="name" href="javascript:alert(1)">Trap</a>
              <span class="price">10</span>
            </div>
            <input id="pw" type="password" value="hunter2">
            <input id="agree" type="checkbox" checked>
            <table id="t"><thead><tr><th>Name</th><th>Qty</th></tr></thead>
            <tbody><tr><td>apples</td><td>3</td></tr><tr><td>pears</td><td></td></tr></tbody></table>
            <iframe name="ex-frame" src="/frame"></iframe>
            <script>
            class XBadge extends HTMLElement { connectedCallback() {
              const r = this.attachShadow({mode:'open'});
              r.innerHTML = '<span class="badge">shadow-badge</span>';
            }}
            customElements.define('x-badge', XBadge);
            </script></body></html>"#,
        ),
        (
            "/frame",
            r#"<!doctype html><html><body><div class="item"><span class="v">frame-value</span></div></body></html>"#,
        ),
    ]);
    let handle = b.new_session("agent-extract").unwrap();
    let mut s = handle.lock().unwrap();
    let page = s.active().unwrap();
    page.goto(&format!("{base}/shop")).unwrap();

    let result = page
        .extract(&serde_json::json!([
            {"name": "title", "css": "h1", "required": true},
            {"name": "missing_opt", "css": ".nope"},
            {"name": "missing_req", "css": ".nope", "required": true},
            {"name": "ambiguous", "css": ".price", "type": "number"},
            {"name": "second_price", "locator": {"css": ".price", "nth": 2}, "type": "number"},
            {"name": "bad_css", "css": "[[["},
            {"name": "password", "css": "#pw"},
            {"name": "agree", "css": "#agree", "type": "bool"},
            {"name": "products", "type": "list", "css": ".card", "required": true, "fields": [
                {"name": "sku", "type": "attr", "attr": "data-sku"},
                {"name": "name", "css": ".name", "required": true},
                {"name": "url", "css": ".name", "type": "url"},
                {"name": "price", "css": ".price", "type": "number", "required": true},
                {"name": "rating", "css": ".rating", "type": "number"},
                {"name": "in_stock", "css": ".stock", "type": "bool"},
                {"name": "tags", "css": ".tag", "multiple": true},
                {"name": "badge", "css": ".badge"}
            ]},
            {"name": "skus", "type": "list", "css": ".card", "item_type": "attr", "attr": "data-sku", "max_items": 2},
            {"name": "specs", "css": "#t", "type": "table"}
        ]))
        .unwrap();
    let data = &result["data"];
    assert_eq!(data["title"], "Spring Sale", "{result}");
    assert_eq!(data["missing_opt"], serde_json::Value::Null);
    assert_eq!(data["second_price"], 10);
    assert_eq!(data["password"], serde_json::Value::Null);
    assert_eq!(data["agree"], true);
    let products = data["products"].as_array().unwrap();
    assert_eq!(products.len(), 3);
    assert_eq!(products[0]["sku"], "A1");
    assert_eq!(products[0]["name"], "Widget");
    assert_eq!(products[0]["url"], format!("{base}/p/1"));
    assert_eq!(products[0]["price"], 1299);
    assert_eq!(products[0]["rating"], 4.5);
    assert_eq!(products[0]["in_stock"], true);
    assert_eq!(products[0]["tags"], serde_json::json!(["new", "sale"]));
    assert_eq!(
        products[0]["badge"], "shadow-badge",
        "shadow pierced in list scope"
    );
    assert_eq!(
        products[1]["price"],
        serde_json::Value::Null,
        "type error is null"
    );
    assert_eq!(products[1]["in_stock"], false);
    assert_eq!(products[1]["rating"], serde_json::Value::Null);
    assert_eq!(
        products[2]["url"],
        serde_json::Value::Null,
        "javascript: rejected"
    );
    assert_eq!(
        data["skus"],
        serde_json::json!(["A1", "B2"]),
        "max_items caps"
    );
    assert_eq!(data["specs"]["headers"], serde_json::json!(["Name", "Qty"]));
    assert_eq!(data["specs"]["rows"][0]["Name"], "apples");
    assert_eq!(data["specs"]["rows"][0]["Qty"], "3");
    assert_eq!(data["specs"]["rows"][1]["Qty"], serde_json::Value::Null);

    let errors: Vec<(&str, &str)> = result["errors"]
        .as_array()
        .unwrap()
        .iter()
        .map(|e| (e["path"].as_str().unwrap(), e["code"].as_str().unwrap()))
        .collect();
    for want in [
        ("missing_req", "missing_required"),
        ("ambiguous", "ambiguous"),
        ("bad_css", "invalid_locator"),
        ("password", "sensitive_value"),
        ("products[1].price", "type_error"),
        ("products[2].url", "type_error"),
        ("skus", "truncated"),
    ] {
        assert!(
            errors.contains(&want),
            "missing error {want:?} in {errors:?}"
        );
    }
    assert!(
        !result.to_string().contains("hunter2"),
        "password value must never appear"
    );

    // Nested lists + semantic locator + object scope.
    let nested = page
        .extract(&serde_json::json!([
            {"name": "first", "type": "object", "locator": {"css": ".card", "nth": 0}, "fields": [
                {"name": "buy", "locator": {"role": "link", "accessible_name": "Widget"}, "type": "url"},
                {"name": "tag_groups", "type": "list", "css": "ul", "fields": [
                    {"name": "tags", "css": ".tag", "multiple": true}
                ]}
            ]}
        ]))
        .unwrap();
    assert_eq!(
        nested["data"]["first"]["buy"],
        format!("{base}/p/1"),
        "{nested}"
    );
    assert_eq!(
        nested["data"]["first"]["tag_groups"][0]["tags"],
        serde_json::json!(["new", "sale"])
    );
    assert_eq!(nested["errors"].as_array().unwrap().len(), 0, "{nested}");

    // Frame extraction.
    let listing = page.frames().unwrap();
    let frame_id = listing["frames"]
        .as_array()
        .unwrap()
        .iter()
        .find(|f| f["name"] == "ex-frame")
        .expect("frame")["id"]
        .as_str()
        .unwrap()
        .to_string();
    let framed = page
        .extract_frame(
            &frame_id,
            &serde_json::json!([{"name": "v", "css": ".v", "required": true}]),
        )
        .unwrap();
    assert_eq!(framed["data"]["v"], "frame-value", "{framed}");

    // Schema problems fail the call before anything runs.
    for bad in [
        serde_json::json!([{"name": "a", "type": "nope"}]),
        serde_json::json!([{"name": "a"}, {"name": "a"}]),
        serde_json::json!([{"name": "a", "css": ".x", "multiple": true, "max_items": 1001}]),
    ] {
        let err = page.extract(&bad).unwrap_err();
        assert_eq!(err.kind, jx_core::ErrorKind::InvalidArgument, "{err}");
    }
    drop(s);
    b.shutdown();
}

#[test]
fn a11y_audit_console_ring_and_clipboard() {
    let base = serve(&[
        (
            "/bad",
            r#"<!doctype html><html><head><title>bad</title></head><body>
            <h1>Title</h1><h3>Skipped</h3><h2></h2>
            <img src="/x.png">
            <img src="/y.png" alt="">
            <input id="nolabel" type="text" placeholder="Name">
            <button id="icon"></button>
            <a href="/clean">click here</a>
            <div id="dup"></div><span id="dup"></span>
            <p style="color:#bbbbbb;background:#ffffff">faint text</p>
            <div tabindex="3">tab</div>
            <div aria-hidden="true"><button>hidden btn</button></div>
            <script>
              console.log('hello log');
              console.warn('careful https://api.example.com/x?token=secret123');
              console.error('bad thing', 42);
            </script>
            </body></html>"#,
        ),
        (
            "/clean",
            r#"<!doctype html><html lang="en"><head><title>clean</title></head><body>
            <h1>Welcome</h1><h2>Section</h2>
            <img src="/x.png" alt="A chart">
            <label for="email">Email</label><input id="email" type="email">
            <button>Save changes</button>
            <a href="/bad">Read the audit guide</a>
            <p style="color:#111111;background:#ffffff">readable text</p>
            </body></html>"#,
        ),
    ]);
    let Some(b) = browser("a11y") else { return };
    let handle = b.new_session("agent-a").unwrap();
    let mut s = handle.lock().unwrap();
    let page = s.active().unwrap();
    page.goto(&format!("{base}/bad")).unwrap();

    let audit = page.a11y_audit(None).unwrap();
    let checks: Vec<&str> = audit["findings"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|f| f["check"].as_str())
        .collect();
    for expected in [
        "interactive_missing_name",
        "img_missing_alt",
        "form_control_missing_label",
        "heading_order_skip",
        "empty_heading",
        "generic_link_text",
        "duplicate_id",
        "html_missing_lang",
        "positive_tabindex",
        "aria_hidden_focusable",
        "low_contrast",
    ] {
        assert!(checks.contains(&expected), "missing {expected}: {audit}");
    }
    assert_eq!(audit["by_check"]["img_missing_alt"], 1, "{audit}");
    assert!(audit["total"].as_u64().unwrap() >= 11, "{audit}");
    assert!(audit["note"].as_str().unwrap().contains("not a WCAG"));
    assert!(
        audit["accessibility_tree"]["unnamed_interactive"]
            .as_u64()
            .unwrap()
            >= 1
    );
    // Bounded findings: totals still count everything.
    let capped = page.a11y_audit(Some(2)).unwrap();
    assert_eq!(capped["returned"], 2);
    assert!(capped["truncated"].as_u64().unwrap() >= 9, "{capped}");
    assert_eq!(capped["findings"][0]["severity"], "serious");

    // Console ring: levels, seq paging, redaction, non-destructive.
    let logs = page.console_query(None, None, None, false).unwrap();
    let entries = logs["logs"].as_array().unwrap();
    assert!(
        entries
            .iter()
            .any(|e| e["level"] == "log" && e["text"].as_str().unwrap().contains("hello log")),
        "{logs}"
    );
    let warn = entries.iter().find(|e| e["level"] == "warning").unwrap();
    assert!(
        !warn["text"].as_str().unwrap().contains("secret123"),
        "{warn}"
    );
    assert!(
        entries
            .iter()
            .any(|e| e["level"] == "error" && e["text"].as_str().unwrap().contains("42")),
        "{logs}"
    );
    let errors_only = page
        .console_query(Some("error"), None, None, false)
        .unwrap();
    assert!(errors_only["logs"]
        .as_array()
        .unwrap()
        .iter()
        .all(|e| e["level"] == "error"));
    let first_seq = entries[0]["seq"].as_u64().unwrap();
    let paged = page
        .console_query(None, None, Some(first_seq), false)
        .unwrap();
    assert!(paged["logs"]
        .as_array()
        .unwrap()
        .iter()
        .all(|e| e["seq"].as_u64().unwrap() > first_seq));
    // Non-destructive until clear.
    assert_eq!(
        page.console_query(None, None, None, false).unwrap()["total"],
        logs["total"]
    );
    let cleared = page.console_query(None, None, None, true).unwrap();
    assert!(!cleared["logs"].as_array().unwrap().is_empty());
    assert_eq!(
        page.console_query(None, None, None, false).unwrap()["total"],
        0
    );
    assert!(page
        .console_query(Some("shout"), None, None, false)
        .is_err());

    // Clean page: no findings from the subset.
    page.goto(&format!("{base}/clean")).unwrap();
    let clean = page.a11y_audit(None).unwrap();
    assert_eq!(clean["total"], 0, "{clean}");
    assert!(clean["findings"].as_array().unwrap().is_empty());

    // Clipboard round-trip (loopback is a secure context). Content
    // must not land in the trace.
    match s.clipboard_write("clip-secret-value") {
        Ok(written) => {
            assert_eq!(written["written"], true, "{written}");
            let read = s.clipboard_read().unwrap();
            assert_eq!(read["text"], "clip-secret-value", "{read}");
            assert_eq!(read["truncated"], false);
        }
        Err(e) => {
            // macOS headless-shell clipboard silently no-ops; the
            // write must say so explicitly instead of claiming
            // success. Any other platform must round-trip.
            if !cfg!(target_os = "macos") {
                panic!("clipboard write failed on non-macOS: {e}");
            }
            assert!(e.to_string().contains("did not land"), "{e}");
        }
    }
    let trace = serde_json::to_string(s.active().unwrap().trace()).unwrap();
    assert!(!trace.contains("clip-secret-value"), "{trace}");
    assert!(s.clipboard_write(&"x".repeat(256 * 1024 + 1)).is_err());
    drop(s);
    b.shutdown();
}

#[test]
fn page_change_watching_events_and_signed_webhook() {
    let Some(b) = browser("watch") else {
        return;
    };
    let base = serve(&[
        (
            "/watch",
            r#"<!doctype html><html><head><title>Watch</title></head><body>
        <div id="price">$10</div><div id="status">Out of stock</div>
        <button id="buy" type="button" onclick="document.getElementById('price').innerText='$12';document.getElementById('status').innerText='In stock'">Buy</button>
        </body></html>"#,
        ),
        ("/done", "<!doctype html><title>Done</title><h1>done</h1>"),
    ]);

    // Webhook receiver: capture one request, answer 200.
    let listener = TcpListener::bind(("127.0.0.1", 0)).expect("bind receiver");
    let receiver_addr = listener.local_addr().unwrap();
    let (tx, rx) = std::sync::mpsc::channel::<String>();
    std::thread::spawn(move || {
        if let Ok((mut stream, _)) = listener.accept() {
            let _ = stream.set_read_timeout(Some(Duration::from_secs(10)));
            let mut buf = Vec::new();
            let mut chunk = [0u8; 4096];
            loop {
                match stream.read(&mut chunk) {
                    Ok(0) => break,
                    Ok(n) => {
                        buf.extend_from_slice(&chunk[..n]);
                        let text = String::from_utf8_lossy(&buf).to_string();
                        if let Some((head, body)) = text.split_once("\r\n\r\n") {
                            let len: usize = head
                                .lines()
                                .find_map(|l| {
                                    l.to_ascii_lowercase()
                                        .strip_prefix("content-length:")
                                        .and_then(|v| v.trim().parse().ok())
                                })
                                .unwrap_or(0);
                            if body.len() >= len {
                                break;
                            }
                        }
                    }
                    Err(_) => break,
                }
            }
            let _ = stream
                .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\nConnection: close\r\n\r\nok");
            let _ = tx.send(String::from_utf8_lossy(&buf).to_string());
        }
    });

    std::env::set_var("JX_WATCH_E2E_SECRET", "e2e-webhook-secret-0123456789");
    let cfg = jx_core::WatchConfig {
        webhook_allowed_hosts: vec![format!("127.0.0.1:{}", receiver_addr.port())],
        webhook_secret_env: "JX_WATCH_E2E_SECRET".into(),
        webhook_timeout_ms: 3000,
    };
    let handle = b.new_session("agent-a").expect("session");
    let mut s = handle.lock().unwrap();
    s.active().unwrap().goto(&format!("{base}/watch")).unwrap();

    // SSRF-ish webhook destinations are refused before any watch
    // starts: private without exact allowlist entry, and metadata
    // even though a receiver is allowlisted.
    let blocked = s.start_watch(
        jx_session::watch::WatchSpec::from_json(&serde_json::json!({
            "kind": "locator", "selector": "#price",
            "webhook_url": "http://127.0.0.1:9/hook"
        }))
        .unwrap(),
        cfg.clone(),
    );
    assert!(blocked.is_err(), "non-allowlisted loopback webhook refused");
    let metadata = s.start_watch(
        jx_session::watch::WatchSpec::from_json(&serde_json::json!({
            "kind": "locator", "selector": "#price",
            "webhook_url": "http://169.254.169.254/latest/meta-data"
        }))
        .unwrap(),
        jx_core::WatchConfig {
            webhook_allowed_hosts: vec!["169.254.169.254".into()],
            ..cfg.clone()
        },
    );
    assert!(metadata.is_err(), "metadata webhook always refused");

    // Locator + text + url watches, one with a signed webhook.
    let price = s
        .start_watch(
            jx_session::watch::WatchSpec::from_json(&serde_json::json!({
                "kind": "locator", "selector": "#price", "interval_ms": 250,
                "webhook_url": format!("http://{receiver_addr}/hook?token=receiver-token")
            }))
            .unwrap(),
            cfg.clone(),
        )
        .unwrap();
    let price_id = price["watch"]["watch_id"].as_str().unwrap().to_string();
    assert_eq!(price["watch"]["state"], "active");
    // The webhook URL (with its query token) and secret never surface.
    let price_text = price.to_string();
    assert!(!price_text.contains("receiver-token"), "{price_text}");
    assert!(!price_text.contains("e2e-webhook-secret"), "{price_text}");

    let stock = s
        .start_watch(
            jx_session::watch::WatchSpec::from_json(&serde_json::json!({
                "kind": "text", "selector": "#status", "text": "In stock",
                "interval_ms": 250, "include_text": true
            }))
            .unwrap(),
            cfg.clone(),
        )
        .unwrap();
    let stock_id = stock["watch"]["watch_id"].as_str().unwrap().to_string();
    let url_watch = s
        .start_watch(
            jx_session::watch::WatchSpec::from_json(&serde_json::json!({
                "kind": "url", "url_pattern": "/done", "interval_ms": 250
            }))
            .unwrap(),
            cfg.clone(),
        )
        .unwrap();
    let url_id = url_watch["watch"]["watch_id"].as_str().unwrap().to_string();

    // DOM mutation via a real click.
    s.active().unwrap().click(&Locator::css("#buy")).unwrap();

    let price_handle = s.watch_handle(&price_id).unwrap();
    let changed = price_handle.wait_for_change(0, Duration::from_secs(10));
    assert_eq!(changed["timed_out"], false, "{changed}");
    let event = &changed["events"][0];
    assert_eq!(event["type"], "page.changed");
    assert_ne!(event["previous_hash"], event["hash"]);
    assert_eq!(event["state"]["present"], true);
    // include_text defaults off: no page content in the event.
    assert!(event.get("text").is_none(), "{event}");

    let stock_handle = s.watch_handle(&stock_id).unwrap();
    let stock_changed = stock_handle.wait_for_change(0, Duration::from_secs(10));
    let stock_event = &stock_changed["events"][0];
    assert_eq!(stock_event["state"]["present"], true, "{stock_changed}");
    assert_eq!(stock_event["text"], "In stock");

    // Webhook delivery: signed, content-free, verifiable.
    let request = rx
        .recv_timeout(Duration::from_secs(10))
        .expect("webhook delivered");
    let (head, body) = request.split_once("\r\n\r\n").expect("http request");
    assert!(
        head.starts_with("POST /hook?token=receiver-token"),
        "{head}"
    );
    let signature = head
        .lines()
        .find_map(|l| l.strip_prefix("X-JX-Signature: "))
        .expect("signature header")
        .trim()
        .to_string();
    let expected = format!(
        "sha256={}",
        jx_core::hash::hmac_sha256_hex(b"e2e-webhook-secret-0123456789", body.as_bytes())
    );
    assert_eq!(signature, expected);
    assert!(body.contains("\"page.changed\""), "{body}");
    assert!(!body.contains("$12"), "no page content in webhook: {body}");
    assert!(!body.contains("e2e-webhook-secret"), "{body}");

    // URL watch fires on navigation.
    s.active().unwrap().goto(&format!("{base}/done")).unwrap();
    let url_handle = s.watch_handle(&url_id).unwrap();
    let url_changed = url_handle.wait_for_change(0, Duration::from_secs(10));
    let url_event = &url_changed["events"][0];
    assert_eq!(url_event["state"]["matched"], true, "{url_changed}");
    assert!(
        url_event["state"]["url"]
            .as_str()
            .unwrap()
            .ends_with("/done"),
        "{url_event}"
    );

    // List + stop.
    let listed = s.list_watches();
    assert_eq!(listed["watches"].as_array().unwrap().len(), 3);
    let stopped = s.stop_watch(&price_id).unwrap();
    assert_eq!(stopped["watch"]["state"], "stopped");
    assert_eq!(stopped["watch"]["webhook"]["deliveries"], 1);
    std::env::remove_var("JX_WATCH_E2E_SECRET");
}

#[test]
fn form_schema_and_fill_validation_shadow_submit_and_frame() {
    let Some(b) = browser("formfill") else { return };
    let base = serve(&[
        (
            "/apply",
            r#"<!doctype html><html><head><title>Apply</title></head><body>
            <form id="apply" method="post" action="/submit?token=sekret">
              <label>Full name <input name="full_name" required minlength="2"></label>
              <label for="em">Email</label><input id="em" name="email" type="email" required>
              <label>Password <input name="password" type="password" value="preset-secret"></label>
              <label>Age <input name="age" type="number" min="18" max="99"></label>
              <label>Start date <input name="start" type="date"></label>
              <label>Country <select name="country" required>
                <option value="">Choose</option><option value="af">Afghanistan</option>
                <option value="de">Germany</option></select></label>
              <fieldset><legend>Plan</legend>
                <label><input type="radio" name="plan" value="free"> Free</label>
                <label><input type="radio" name="plan" value="pro"> Pro</label>
              </fieldset>
              <fieldset><legend>Extras</legend>
                <label><input type="checkbox" name="extras" value="a"> Alpha</label>
                <label><input type="checkbox" name="extras" value="b"> Beta</label>
              </fieldset>
              <label>Subscribe <input type="checkbox" name="subscribe"></label>
              <label>CV <input name="cv" type="file" accept=".pdf"></label>
              <label>Note <input name="note1"></label>
              <label>Note <input name="note2"></label>
              <x-city></x-city>
              <input type="hidden" name="csrf" value="hidden-secret">
              <button type="submit">Send</button>
            </form>
            <iframe name="ff-frame" src="/frame"></iframe>
            <script>
            class XCity extends HTMLElement { connectedCallback() {
              const r = this.attachShadow({mode:'open'});
              r.innerHTML = '<label>City <input name="city"></label>';
            }}
            customElements.define('x-city', XCity);
            document.getElementById('apply').addEventListener('submit', e => {
              e.preventDefault(); document.title = 'Submitted:' +
                new FormData(e.target).get('full_name');
            });
            </script></body></html>"#,
        ),
        (
            "/frame",
            r#"<!doctype html><html><body><form><label>Code <input name="code" required></label></form></body></html>"#,
        ),
    ]);
    let handle = b.new_session("agent-a").expect("session");
    let mut s = handle.lock().unwrap();
    let page = s.active().unwrap();
    page.goto(&format!("{base}/apply")).unwrap();

    // Schema: labels/types/options/constraints, shadow field, no values.
    let schema = page.form_schema().unwrap();
    let schema_text = schema.to_string();
    assert!(
        !schema_text.contains("preset-secret"),
        "schema leaks value: {schema}"
    );
    assert!(
        !schema_text.contains("hidden-secret"),
        "schema leaks hidden: {schema}"
    );
    assert!(
        !schema_text.contains("token=sekret"),
        "action not redacted: {schema}"
    );
    let fields = schema["fields"].as_array().unwrap();
    let by_name = |n: &str| {
        fields
            .iter()
            .find(|f| f["name"] == n)
            .unwrap_or_else(|| panic!("field {n} in {schema}"))
    };
    assert_eq!(by_name("full_name")["label"], "Full name");
    assert_eq!(by_name("full_name")["required"], true);
    assert_eq!(by_name("email")["type"], "email");
    assert_eq!(by_name("age")["constraints"]["min"], "18");
    assert_eq!(by_name("country")["options"][1]["label"], "Afghanistan");
    assert_eq!(by_name("plan")["options"].as_array().unwrap().len(), 2);
    assert_eq!(by_name("city")["label"], "City", "shadow field: {schema}");
    assert_eq!(schema["forms"][0]["id"], "apply");

    let opts = |dry_run, submit, allow_upload| jx_session::form::FillFormOptions {
        dry_run,
        submit,
        form_index: None,
        allow_upload,
    };
    let value_of = |page: &mut jx_session::Page, name: &str| -> String {
        page.evaluate(&format!(
            "document.querySelector('[name={name}]')?.value ?? ''"
        ))
        .unwrap()
        .as_str()
        .unwrap_or_default()
        .to_string()
    };

    // Dry run validates but does not mutate.
    let dry = page
        .fill_form(
            &serde_json::json!({ "Full name": "Grace Hopper", "email": "grace@example.com" }),
            &opts(true, false, false),
        )
        .unwrap();
    assert_eq!(dry["ok"], true, "{dry}");
    assert_eq!(dry["filled"].as_array().unwrap().len(), 0);
    assert_eq!(value_of(page, "full_name"), "");

    // Invalid batch: per-field errors, nothing mutates (atomicity).
    let bad = page
        .fill_form(
            &serde_json::json!({
                "full_name": "Grace Hopper",
                "email": "not-an-email",
                "age": 12,
                "country": "Atlantis",
                "Note": "ambiguous label",
                "nope": "x"
            }),
            &opts(false, false, false),
        )
        .unwrap();
    assert_eq!(bad["ok"], false, "{bad}");
    let codes: Vec<(&str, &str)> = bad["errors"]
        .as_array()
        .unwrap()
        .iter()
        .map(|e| (e["key"].as_str().unwrap(), e["code"].as_str().unwrap()))
        .collect();
    assert!(codes.contains(&("email", "type_error")), "{codes:?}");
    assert!(codes.contains(&("age", "constraint")), "{codes:?}");
    assert!(codes.contains(&("country", "invalid_option")), "{codes:?}");
    assert!(codes.contains(&("Note", "ambiguous")), "{codes:?}");
    assert!(codes.contains(&("nope", "not_found")), "{codes:?}");
    assert_eq!(value_of(page, "full_name"), "", "invalid batch mutated");

    // Valid multi-field fill incl. shadow, select by label, radio,
    // checkbox group, date, password (never echoed).
    let filled = page
        .fill_form(
            &serde_json::json!({
                "Full name": "Grace Hopper",
                "em": "grace@example.com",
                "password": "new-secret-123",
                "age": 37,
                "start": "2027-01-15",
                "country": "Germany",
                "plan": "pro",
                "extras": ["a", "Beta"],
                "subscribe": true,
                "city": "Herat"
            }),
            &opts(false, false, false),
        )
        .unwrap();
    assert_eq!(filled["ok"], true, "{filled}");
    assert!(
        !filled.to_string().contains("new-secret-123"),
        "echoed: {filled}"
    );
    assert_eq!(value_of(page, "full_name"), "Grace Hopper");
    assert_eq!(value_of(page, "country"), "de");
    assert_eq!(
        page.evaluate("document.querySelector('x-city').shadowRoot.querySelector('input').value")
            .unwrap(),
        "Herat"
    );
    assert_eq!(
        page.evaluate("document.querySelector('[name=plan]:checked').value")
            .unwrap(),
        "pro"
    );
    assert_eq!(
        page.evaluate("Array.from(document.querySelectorAll('[name=extras]:checked')).map(e=>e.value).join(',')")
            .unwrap(),
        "a,b"
    );

    // File field: permission gate, accept check, then real upload.
    let denied = page
        .fill_form(
            &serde_json::json!({ "cv": "/tmp/whatever.pdf" }),
            &opts(false, false, false),
        )
        .unwrap();
    assert_eq!(denied["errors"][0]["code"], "permission_denied", "{denied}");
    let tmp = std::env::temp_dir().join(format!("jx-formfill-{}.pdf", std::process::id()));
    std::fs::write(&tmp, b"%PDF-fake").unwrap();
    let wrong_ext = page
        .fill_form(
            &serde_json::json!({ "cv": tmp.with_extension("txt").to_string_lossy() }),
            &opts(false, false, true),
        )
        .unwrap();
    assert_eq!(
        wrong_ext["errors"][0]["code"], "invalid_option",
        "{wrong_ext}"
    );
    let uploaded = page
        .fill_form(
            &serde_json::json!({ "cv": tmp.to_string_lossy() }),
            &opts(false, false, true),
        )
        .unwrap();
    assert_eq!(uploaded["ok"], true, "{uploaded}");
    assert_eq!(
        page.evaluate("document.querySelector('[name=cv]').files.length")
            .unwrap(),
        1
    );
    let _ = std::fs::remove_file(&tmp);

    // Submit with a required field cleared: refused in prevalidation.
    page.evaluate("document.querySelector('[name=country]').value=''")
        .unwrap();
    let refused = page
        .fill_form(&serde_json::json!({ "age": 40 }), &opts(false, true, false))
        .unwrap();
    assert_eq!(refused["ok"], false, "{refused}");
    assert_eq!(refused["submitted"], false);
    assert!(
        refused["errors"]
            .as_array()
            .unwrap()
            .iter()
            .any(|e| e["code"] == "required"),
        "{refused}"
    );
    assert_eq!(value_of(page, "age"), "37", "refused submit mutated");

    // Explicit submit after refilling the required field.
    let submitted = page
        .fill_form(
            &serde_json::json!({ "country": "af" }),
            &opts(false, true, false),
        )
        .unwrap();
    assert_eq!(submitted["ok"], true, "{submitted}");
    assert_eq!(submitted["submitted"], true, "{submitted}");
    assert_eq!(page.title().unwrap(), "Submitted:Grace Hopper");

    // Trace/recording never carry typed values.
    let trace = page.trace_bundle().unwrap().to_string();
    assert!(!trace.contains("new-secret-123"), "trace leaks password");
    assert!(!trace.contains("grace@example.com"), "trace leaks email");

    // Frame schema + fill.
    let frames = page.frames().unwrap();
    let frame_id = frames["frames"]
        .as_array()
        .unwrap()
        .iter()
        .find(|f| f["main"] == false)
        .and_then(|f| f["id"].as_str())
        .expect("iframe id")
        .to_string();
    let fschema = page.form_schema_frame(&frame_id).unwrap();
    assert_eq!(fschema["fields"][0]["name"], "code", "{fschema}");
    let ffilled = page
        .fill_form_frame(
            &frame_id,
            &serde_json::json!({ "Code": "42" }),
            &opts(false, false, false),
        )
        .unwrap();
    assert_eq!(ffilled["ok"], true, "{ffilled}");
}

#[test]
fn visual_baseline_diff_mask_and_owner_isolation() {
    let Some(b) = browser("visualdiff") else {
        return;
    };
    let _paths = b.handle.paths.clone();
    let base = serve(&[(
        "/page",
        r#"<!doctype html><title>Visual</title>
        <body style="margin:0;background:#ffffff">
          <div id="box" style="position:absolute;left:40px;top:40px;width:120px;height:80px;background:#2244cc"></div>
          <div id="clock" style="position:absolute;left:400px;top:40px;width:120px;height:80px;background:#111111"></div>
        </body>"#,
    )]);
    let session_id;
    {
        let handle = b.new_session("agent-a").unwrap();
        let mut s = handle.lock().unwrap();
        session_id = s.id.clone();
        s.active().unwrap().goto(&format!("{base}/page")).unwrap();
    }
    // Capture + identical diff.
    let meta = b
        .capture_baseline(&session_id, "agent-a", "home")
        .expect("capture baseline");
    assert!(meta["width"].as_u64().unwrap() > 0, "{meta}");
    assert!(meta["png_bytes"].as_u64().unwrap() > 0, "{meta}");
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let file = _paths.visual_baselines.join("agent-a").join("home.json");
        let mode = std::fs::metadata(&file).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o600, "baseline file must be 0600");
    }
    let same = b
        .visual_diff(
            &session_id,
            "agent-a",
            "home",
            &jx_session::visual::VisualDiffOptions::default(),
        )
        .expect("identical diff");
    assert_eq!(same["changed_pixels"], 0, "{same}");
    assert_eq!(same["diff_ratio"], 0.0, "{same}");
    assert_eq!(same["identical"], true, "{same}");

    // Change both boxes: diff detects regions covering #box.
    {
        let handle = b.handle_of(&session_id).unwrap();
        let mut s = handle.lock().unwrap();
        s.active()
            .unwrap()
            .evaluate(
                "document.getElementById('box').style.background='#cc2222';\
                 document.getElementById('clock').style.background='#eeeeee'; 'ok'",
            )
            .unwrap();
    }
    let changed = b
        .visual_diff(
            &session_id,
            "agent-a",
            "home",
            &jx_session::visual::VisualDiffOptions {
                max_diff_ratio: Some(0.0001),
                include_diff_image: true,
                ..Default::default()
            },
        )
        .expect("changed diff");
    assert!(
        changed["changed_pixels"].as_u64().unwrap() > 1000,
        "{changed}"
    );
    assert_eq!(changed["identical"], false, "{changed}");
    assert_eq!(changed["passed"], false, "{changed}");
    let regions = changed["regions"].as_array().unwrap();
    assert!(!regions.is_empty(), "{changed}");
    assert!(
        regions.iter().any(|r| {
            r["x"].as_u64().unwrap() <= 40
                && r["y"].as_u64().unwrap() <= 40
                && r["x"].as_u64().unwrap() + r["width"].as_u64().unwrap() >= 160
        }),
        "a region must cover #box: {changed}"
    );
    assert!(
        changed["diff_image_base64"]
            .as_str()
            .is_some_and(|s| s.len() > 100),
        "diff image present: {}",
        changed["diff_image_mime"]
    );

    // Masking both changed elements returns to identical; an
    // unmatched mask selector is reported, not silently ignored.
    let masked = b
        .visual_diff(
            &session_id,
            "agent-a",
            "home",
            &jx_session::visual::VisualDiffOptions {
                mask_selectors: vec!["#box".into(), "#clock".into(), "#nope".into()],
                ..Default::default()
            },
        )
        .expect("masked diff");
    assert_eq!(masked["changed_pixels"], 0, "{masked}");
    assert!(masked["masked_pixels"].as_u64().unwrap() > 1000, "{masked}");
    assert_eq!(
        masked["mask_not_found"],
        serde_json::json!(["#nope"]),
        "{masked}"
    );

    // Owner isolation: agent-b cannot see, diff, or delete it.
    let listed_b = b.list_baselines("agent-b").unwrap();
    assert_eq!(listed_b["baselines"].as_array().unwrap().len(), 0);
    assert!(b
        .visual_diff(
            &session_id,
            "agent-b",
            "home",
            &jx_session::visual::VisualDiffOptions::default(),
        )
        .is_err());
    assert!(b.delete_baseline("agent-b", "home").is_err());
    let listed_a = b.list_baselines("agent-a").unwrap();
    assert_eq!(listed_a["baselines"].as_array().unwrap().len(), 1);
    assert!(
        !listed_a.to_string().contains("png_base64"),
        "list must not carry image data"
    );
    b.delete_baseline("agent-a", "home").unwrap();
    assert!(b
        .visual_diff(
            &session_id,
            "agent-a",
            "home",
            &jx_session::visual::VisualDiffOptions::default(),
        )
        .is_err());
    b.shutdown();
}
