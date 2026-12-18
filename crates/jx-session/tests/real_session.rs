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
                let body = routes
                    .iter()
                    .find(|(p, _)| *p == path)
                    .map(|(_, b)| *b)
                    .unwrap_or("<!doctype html><title>404</title><h1>not found</h1>");
                let response = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: text/html; charset=utf-8\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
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
];

fn ensure_chromium() -> Option<std::path::PathBuf> {
    match discover_chromium(None) {
        Ok(b) => Some(b.path),
        Err(_) => {
            eprintln!("SKIP: no Chromium on this host");
            None
        }
    }
}

fn browser(name: &str) -> Option<Browser> {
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
            ..Default::default()
        },
        policy,
        navigation_timeout: Duration::from_secs(20),
        action_timeout: Duration::from_secs(10),
        default_mode: jx_core::BrowserMode::Lightweight,
    };
    Some(Browser::new(handle).expect("browser"))
}

#[test]
fn navigate_inspect_and_interact() {
    let Some(mut b) = browser("interact") else {
        return;
    };
    let base = serve(ROUTES);
    {
        let s = b.new_session("agent-a").expect("session");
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
    let Some(mut b) = browser("dynamic") else {
        return;
    };
    let base = serve(ROUTES);
    {
        let s = b.new_session("agent-b").expect("session");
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
    let Some(mut b) = browser("shot") else { return };
    let base = serve(ROUTES);
    {
        let s = b.new_session("agent-c").expect("session");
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
    let Some(mut b) = browser("isolation") else {
        return;
    };
    let base = serve(ROUTES);
    let (id_a, id_b) = {
        let s = b.new_session("agent-a").unwrap();
        let id_a = s.id.clone();
        s.active().unwrap().goto(&format!("{base}/form")).unwrap();
        // Set a cookie and a localStorage value in A.
        s.active()
            .unwrap()
            .evaluate("document.cookie = 'who=a'; localStorage.setItem('who', 'a'); 1")
            .unwrap();
        let s = b.new_session("agent-b").unwrap();
        let id_b = s.id.clone();
        s.active().unwrap().goto(&format!("{base}/form")).unwrap();
        (id_a, id_b)
    };
    // B must not see A's cookie or storage.
    let b_page = b
        .get(&id_b, "agent-b", Operation::GetDom)
        .unwrap()
        .active()
        .unwrap();
    let cookie = b_page.evaluate("document.cookie").unwrap();
    let storage = b_page.evaluate("localStorage.getItem('who')").unwrap();
    assert_ne!(cookie.as_str(), Some("who=a"), "cookie isolated");
    assert_ne!(storage.as_str(), Some("a"), "localStorage isolated");

    // agent-b cannot touch agent-a's session without a grant.
    let err = b.get(&id_a, "agent-b", Operation::GetDom).unwrap_err();
    assert_eq!(err.kind, jx_core::ErrorKind::PermissionDenied);

    // agent-a can.
    assert!(b.get(&id_a, "agent-a", Operation::GetDom).is_ok());

    // A read-only agent cannot click.
    {
        let s = b.get(&id_a, "agent-a", Operation::GetDom).unwrap();
        s.grant = jx_permission::AgentGrant::new("agent-a", Permission::Read);
    }
    let err = b.get(&id_a, "agent-a", Operation::Click).unwrap_err();
    assert_eq!(err.kind, jx_core::ErrorKind::PermissionDenied);
    b.shutdown();
}

#[test]
fn concurrency_cap_and_optimizer() {
    let Some(mut b) = browser("cap") else { return };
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
        let id = b.sessions.keys().next().unwrap().clone();
        let s = b.sessions.get_mut(&id).unwrap();
        s.last_activity = std::time::Instant::now() - Duration::from_secs(400);
        acted = b.optimize();
    }
    assert!(
        acted
            .iter()
            .any(|(_, r)| *r == jx_resource::Recommendation::Suspend),
        "idle session suspended: {acted:?}"
    );

    // A suspended session can be resumed and used.
    let id = acted[0].0.clone();
    let s = b.get(&id, "agent-a", Operation::Navigate).unwrap();
    assert!(s.suspended);
    s.resume().unwrap();
    assert!(!s.suspended);
    s.active().unwrap().goto(&format!("{base}/other")).unwrap();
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
    let s = b.new_session("agent-a").unwrap();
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
    b.shutdown();
}

#[test]
fn multi_tab_management() {
    let Some(mut b) = browser("tabs") else { return };
    let base = serve(ROUTES);
    let exe = b.handle.binary.path.clone();
    let policy = b.handle.policy.clone();
    let s = b.new_session("agent-a").unwrap();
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
    assert!(
        s.close_page(&s.pages[0].id.to_string()).is_err(),
        "cannot close last tab"
    );
    b.shutdown();
}

/// Benchmark: how much smaller is the compact agent representation than a
/// full DOM dump of the same page?
#[test]
fn compact_page_is_much_smaller_than_dom_dump() {
    let Some(mut b) = browser("compress") else {
        return;
    };
    let base = serve(ROUTES);
    let (dom_len, json_len, md_len, elements, omitted) = {
        let s = b.new_session("agent-c").expect("session");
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
