//! Real-site corpus: local fixtures simulating messy real pages
//! (SPA re-render, infinite scroll, cookie wall, heavy DOM,
//! shadow+iframe mix, tables/forms). No external network: fixtures
//! are committed under `tests/corpus/` and served on loopback.
//!
//! The harness asserts snapshot/locator/action success and payload
//! bounds on every fixture. `corpus_perf` is `#[ignore]`d: run it
//! explicitly to measure snapshot/compact/locator medians
//! before/after a change on the same host:
//!
//! ```bash
//! cargo test -p jx-session --test corpus corpus_perf -- --ignored --nocapture
//! ```

use jx_core::{Locator, NetworkPolicy, OptimizationConfig};
use jx_network::policy::NavigationPolicy;
use jx_platform::{discover_chromium, PlatformPaths};
use jx_session::browser::{Browser, BrowserHandle};
use jx_session::page::Page;
use std::io::{Read, Write};
use std::net::TcpListener;
use std::time::{Duration, Instant};

const ROUTES: &[(&str, &str)] = &[
    ("/spa", include_str!("corpus/spa.html")),
    ("/infinite", include_str!("corpus/infinite.html")),
    ("/cookie-wall", include_str!("corpus/cookie-wall.html")),
    ("/heavy", include_str!("corpus/heavy.html")),
    ("/shadow-iframe", include_str!("corpus/shadow-iframe.html")),
    ("/frame-inner", include_str!("corpus/frame-inner.html")),
    ("/tables-forms", include_str!("corpus/tables-forms.html")),
];

fn serve() -> String {
    let listener = TcpListener::bind(("127.0.0.1", 0)).expect("bind");
    let addr = listener.local_addr().expect("addr");
    std::thread::spawn(move || {
        for stream in listener.incoming() {
            let Ok(mut stream) = stream else { break };
            std::thread::spawn(move || {
                let mut buf = [0u8; 8192];
                let n = stream.read(&mut buf).unwrap_or(0);
                let req = String::from_utf8_lossy(&buf[..n]).to_string();
                let path = req
                    .lines()
                    .next()
                    .and_then(|l| l.split_whitespace().nth(1))
                    .unwrap_or("/")
                    .split('?')
                    .next()
                    .unwrap_or("/")
                    .to_string();
                let body = ROUTES
                    .iter()
                    .find(|(p, _)| *p == path)
                    .map(|(_, b)| *b)
                    .unwrap_or("<!doctype html><title>404</title>");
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

fn browser(name: &str) -> Option<Browser> {
    if std::env::var("JX_SKIP_BROWSER_TESTS").is_ok_and(|v| v == "1") {
        eprintln!("SKIP: JX_SKIP_BROWSER_TESTS=1");
        return None;
    }
    let binary = match discover_chromium(None) {
        Ok(b) => b,
        Err(_) => {
            if std::env::var("JX_REQUIRE_BROWSER").is_ok_and(|v| v == "1") {
                panic!("no Chromium on this host (JX_REQUIRE_BROWSER=1)");
            }
            eprintln!("SKIP: no Chromium on this host");
            return None;
        }
    };
    let paths = PlatformPaths::new(
        std::env::temp_dir().join(format!("jx-corpus-{name}-{}", std::process::id())),
    );
    let _ = std::fs::remove_dir_all(&paths.data);
    let handle = BrowserHandle {
        binary,
        paths,
        no_sandbox: true,
        optimization: OptimizationConfig {
            max_concurrent_sessions: 4,
            warm_pool_size: 0,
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
    Some(Browser::new(handle).expect("browser"))
}

fn role_name(role: &str, name: &str) -> Locator {
    Locator {
        role: Some(role.into()),
        accessible_name: Some(name.into()),
        exact: Some(true),
        ..Default::default()
    }
}

/// Snapshot + compact payload bounds shared by every fixture.
/// Returns (element count, truncated, compact markdown bytes).
fn assert_payload_bounds(
    page: &mut Page,
    fixture: &str,
    max_markdown: usize,
) -> (usize, usize, usize) {
    let snap = page.snapshot().expect("snapshot");
    assert!(
        snap.elements.len() <= 2000,
        "{fixture}: snapshot exceeds cap: {}",
        snap.elements.len()
    );
    let compact = page
        .get_compact_page(&jx_compress::CompressOptions::default())
        .expect("compact");
    let markdown = jx_compress::to_markdown(&compact);
    assert!(
        markdown.len() <= max_markdown,
        "{fixture}: compact markdown {} B exceeds bound {max_markdown} B",
        markdown.len()
    );
    eprintln!(
        "corpus {fixture}: {} elements, {} truncated, compact {} B markdown",
        snap.elements.len(),
        snap.truncated,
        markdown.len()
    );
    (snap.elements.len(), snap.truncated, markdown.len())
}

fn status(page: &mut Page) -> String {
    page.text().expect("text")
}

#[test]
fn corpus_messy_real_pages() {
    let Some(b) = browser("messy") else { return };
    let base = serve();
    let handle = b.new_session("corpus").expect("session");
    let mut s = handle.lock().unwrap();
    let page = s.active().expect("page");

    // --- SPA: full re-render per route; refs from before a render
    // must not be needed — fresh snapshot + semantic locators work.
    page.goto(&format!("{base}/spa")).expect("goto spa");
    let (n, _, _) = assert_payload_bounds(page, "spa", 16_384);
    assert!(n >= 33, "spa home elements: {n}");
    page.click(&role_name("button", "Like post 3"))
        .expect("like");
    assert!(status(page).contains("liked:3"));
    page.click(&role_name("button", "Orders"))
        .expect("orders route");
    page.wait_for_text("Track order 1005", None, true, Duration::from_secs(5))
        .expect("orders rendered");
    assert_payload_bounds(page, "spa-orders", 16_384);
    page.click(&role_name("button", "Track order 1005"))
        .expect("track");
    assert!(status(page).contains("tracking:5"));
    page.click(&role_name("button", "Settings"))
        .expect("settings");
    page.fill(
        &Locator {
            label: Some("Display name".into()),
            ..Default::default()
        },
        "Grace",
    )
    .expect("fill display name");
    page.check(&Locator {
        label: Some("Email notifications".into()),
        ..Default::default()
    })
    .expect("check emails");
    page.click(&role_name("button", "Save settings"))
        .expect("save");
    assert!(
        status(page).contains("saved:Grace:true"),
        "{}",
        status(page)
    );

    // --- Infinite scroll: batches append on sentinel intersection;
    // snapshot stays bounded and late items become actionable.
    page.goto(&format!("{base}/infinite"))
        .expect("goto infinite");
    let (n0, _, _) = assert_payload_bounds(page, "infinite-initial", 16_384);
    assert_eq!(n0, 50, "two initial batches of 25 buttons");
    for _ in 0..6 {
        page.scroll(None, 0.0, 100_000.0).expect("scroll");
        std::thread::sleep(Duration::from_millis(150));
    }
    page.wait_for_text("Open item 149", None, true, Duration::from_secs(10))
        .expect("more batches loaded");
    let (n1, _, _) = assert_payload_bounds(page, "infinite-grown", 32_768);
    assert!(n1 > n0, "feed grew: {n0} -> {n1}");
    page.click(&role_name("button", "Open item 149"))
        .expect("open late item");
    assert!(status(page).contains("opened:149"));

    // --- Cookie wall: dialog + overlay; hidden promo excluded;
    // underlying action works after dismissal.
    page.goto(&format!("{base}/cookie-wall"))
        .expect("goto wall");
    let snap = page.snapshot().expect("wall snapshot");
    let names: Vec<&str> = snap
        .elements
        .iter()
        .filter_map(|e| e.accessible_name.as_deref())
        .collect();
    assert!(names.contains(&"Accept all cookies"), "{names:?}");
    assert!(
        !names.contains(&"Hidden promo action"),
        "hidden element leaked: {names:?}"
    );
    assert_payload_bounds(page, "cookie-wall", 8_192);
    page.click(&role_name("button", "Accept all cookies"))
        .expect("accept cookies");
    assert!(status(page).contains("consent:accepted"));
    page.click(&role_name("button", "Subscribe now"))
        .expect("subscribe after wall");
    assert!(status(page).contains("subscribed"));

    // --- Heavy DOM: 5000 interactive elements; snapshot cap and
    // truncated count hold, compact payload bounded, a deep item is
    // still actionable by semantic locator.
    page.goto(&format!("{base}/heavy")).expect("goto heavy");
    let (n, truncated, _) = assert_payload_bounds(page, "heavy", 32_768);
    assert_eq!(n, 2000, "snapshot cap");
    assert!(truncated >= 3000, "truncated count: {truncated}");
    page.click(&role_name("button", "Add product 2499 to cart"))
        .expect("add deep product");
    assert!(status(page).contains("added:2499"));
    // Locator semantics at scale (strict counting past the
    // candidate-info cap, nth, smallest-text, name/label scans):
    // these lock the optimized scan paths to the same outcomes.
    let err = page
        .resolve(&Locator {
            role: Some("button".into()),
            ..Default::default()
        })
        .unwrap_err();
    assert_eq!(err.kind, jx_core::ErrorKind::AmbiguousLocator, "{err}");
    assert!(err.message.contains("matched 2500"), "{err}");
    let nth = page
        .resolve(&Locator {
            css: Some("button.add".into()),
            nth: Some(99),
            ..Default::default()
        })
        .expect("css nth 99");
    assert_eq!(nth.element.text.as_deref(), Some("Add product 99 to cart"));
    let by_name = page
        .resolve(&Locator {
            accessible_name: Some("Add product 2499 to cart".into()),
            exact: Some(true),
            ..Default::default()
        })
        .expect("accessible name deep");
    assert_eq!(by_name.element.tag, "button");
    // Substring text matches buttons 249 and 2490..=2499; ancestor
    // <li> matches are dropped as non-smallest, so exactly 11.
    let err = page
        .resolve(&Locator {
            text: Some("Add product 249".into()),
            ..Default::default()
        })
        .unwrap_err();
    assert_eq!(err.kind, jx_core::ErrorKind::AmbiguousLocator, "{err}");
    assert!(err.message.contains("matched 11"), "{err}");
    let by_label = page
        .resolve(&Locator {
            label: Some("Filter products".into()),
            exact: Some(true),
            ..Default::default()
        })
        .expect("label filter");
    assert_eq!(by_label.element.tag, "input");

    // --- Shadow + iframe mix: shadow controls in main snapshot,
    // iframe controls via frame API.
    page.goto(&format!("{base}/shadow-iframe"))
        .expect("goto shadow-iframe");
    let (n, _, _) = assert_payload_bounds(page, "shadow-iframe", 16_384);
    assert!(n >= 42, "shadow login + 40 cart buttons: {n}");
    page.fill(
        &Locator {
            label: Some("Username".into()),
            ..Default::default()
        },
        "ada",
    )
    .expect("fill shadow username");
    page.click(&role_name("button", "Sign in to account"))
        .expect("shadow sign in");
    assert!(status(page).contains("login:ada"));
    page.click(&role_name("button", "Remove item 39"))
        .expect("shadow remove");
    assert!(status(page).contains("removed:39"));
    let frame = page
        .wait_for_frame(None, Some("frame-inner"), Duration::from_secs(10))
        .expect("payment frame");
    let frame_id = frame["frame"]["id"].as_str().expect("frame id").to_string();
    page.fill_frame(
        &frame_id,
        &Locator {
            label: Some("Card number".into()),
            ..Default::default()
        },
        "4242",
    )
    .expect("fill card in frame");
    page.click_frame(&frame_id, &role_name("button", "Pay now"))
        .expect("pay in frame");
    let frame_text = page.text_frame(&frame_id, None).expect("frame text");
    assert!(frame_text.contains("paid:4242"), "{frame_text}");

    // --- Tables + forms: 200-row table, labelled form controls.
    page.goto(&format!("{base}/tables-forms"))
        .expect("goto tables-forms");
    let (n, _, _) = assert_payload_bounds(page, "tables-forms", 32_768);
    assert!(n >= 204, "200 edit buttons + form: {n}");
    page.fill(
        &Locator {
            label: Some("Search users".into()),
            ..Default::default()
        },
        "user42",
    )
    .expect("fill search");
    page.select_option(
        &Locator {
            label: Some("Role filter".into()),
            ..Default::default()
        },
        "admin",
    )
    .expect("select role");
    page.check(&Locator {
        label: Some("Active only".into()),
        ..Default::default()
    })
    .expect("check active only");
    page.click(&role_name("button", "Run search"))
        .expect("search");
    assert!(status(page).contains("search:user42:admin:true"));
    page.click(&role_name("button", "Edit user 199"))
        .expect("edit last row");
    assert!(status(page).contains("editing:199"));
}

fn median_ms(mut samples: Vec<f64>) -> f64 {
    samples.sort_by(|a, b| a.partial_cmp(b).unwrap());
    samples[samples.len() / 2]
}

/// Snapshot/compact/locator medians per fixture. Ignored by
/// default (timing); run explicitly for before/after numbers.
#[test]
#[ignore = "timing harness; run explicitly with --ignored --nocapture"]
fn corpus_perf() {
    let Some(b) = browser("perf") else { return };
    let base = serve();
    let handle = b.new_session("corpus-perf").expect("session");
    let mut s = handle.lock().unwrap();
    let page = s.active().expect("page");
    let rounds = 15;
    for (fixture, path, locator) in [
        ("spa", "/spa", role_name("button", "Like post 29")),
        (
            "cookie-wall",
            "/cookie-wall",
            role_name("button", "Accept all cookies"),
        ),
        (
            "heavy",
            "/heavy",
            role_name("button", "Add product 2499 to cart"),
        ),
        (
            "shadow-iframe",
            "/shadow-iframe",
            role_name("button", "Remove item 39"),
        ),
        (
            "tables-forms",
            "/tables-forms",
            role_name("button", "Edit user 199"),
        ),
    ] {
        page.goto(&format!("{base}{path}")).expect("goto");
        // Warm up (JIT, layout, ref assignment).
        let _ = page.snapshot().expect("warm snapshot");
        let mut snap_ms = Vec::new();
        let mut compact_ms = Vec::new();
        let mut locator_ms = Vec::new();
        let mut elements = 0;
        let mut markdown = 0;
        for _ in 0..rounds {
            let t = Instant::now();
            let snap = page.snapshot().expect("snapshot");
            snap_ms.push(t.elapsed().as_secs_f64() * 1000.0);
            elements = snap.elements.len();
            let t = Instant::now();
            let compact = page
                .get_compact_page(&jx_compress::CompressOptions::default())
                .expect("compact");
            compact_ms.push(t.elapsed().as_secs_f64() * 1000.0);
            markdown = jx_compress::to_markdown(&compact).len();
            let t = Instant::now();
            page.resolve(&locator).expect("resolve locator");
            locator_ms.push(t.elapsed().as_secs_f64() * 1000.0);
        }
        println!(
            "corpus_perf {fixture}: elements={elements} markdown={markdown}B \
             snapshot_p50={:.2}ms compact_p50={:.2}ms locator_p50={:.2}ms (rounds={rounds})",
            median_ms(snap_ms),
            median_ms(compact_ms),
            median_ms(locator_ms),
        );
    }
    // Per-strategy locator medians on the heavy fixture: semantic
    // strategies scan the whole composed tree, so this is where
    // accName/label/text costs show up.
    page.goto(&format!("{base}/heavy")).expect("goto heavy");
    let _ = page.snapshot().expect("warm snapshot");
    for (name, locator) in [
        ("role+name", role_name("button", "Add product 2499 to cart")),
        (
            "role-nth99",
            Locator {
                role: Some("button".into()),
                nth: Some(99),
                ..Default::default()
            },
        ),
        (
            "accessible_name",
            Locator {
                accessible_name: Some("Add product 2499 to cart".into()),
                exact: Some(true),
                ..Default::default()
            },
        ),
        (
            "text",
            Locator {
                text: Some("Add product 2499 to cart".into()),
                exact: Some(true),
                ..Default::default()
            },
        ),
        (
            "label",
            Locator {
                label: Some("Filter products".into()),
                ..Default::default()
            },
        ),
        (
            "placeholder",
            Locator {
                placeholder: Some("Filter".into()),
                ..Default::default()
            },
        ),
        (
            "css-nth99",
            Locator {
                css: Some("button.add".into()),
                nth: Some(99),
                ..Default::default()
            },
        ),
        (
            "css-id",
            Locator {
                css: Some("#filter".into()),
                ..Default::default()
            },
        ),
    ] {
        let mut ms = Vec::new();
        for _ in 0..rounds {
            let t = Instant::now();
            page.resolve(&locator).expect("resolve strategy");
            ms.push(t.elapsed().as_secs_f64() * 1000.0);
        }
        println!(
            "corpus_perf heavy-locator {name}: p50={:.2}ms (rounds={rounds})",
            median_ms(ms)
        );
    }
}
