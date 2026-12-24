//! `jx-browser` command-line interface.

mod bench;
mod mcp;

use jx_core::{BrowserConfig, JxResult};
use std::path::PathBuf;
use std::process::ExitCode;

const USAGE: &str = "\
jx-browser - The Web, Built for Agents

USAGE:
  jx-browser <command> [options]

COMMANDS:
  doctor                    Check host dependencies and Chromium discovery
  status                    Show platform, paths and configuration
  install [--from <dir>]    Provision Chromium from a local directory into JX_BROWSER_HOME
  launch [--mode <m>]       Launch a browser and keep it running until Ctrl-C
  screenshot <url> [--out <file>] [--full-page]
                            Navigate to a URL and save a PNG screenshot
  extract <url> [--text|--links|--interactive]
                            Navigate and print text (default), links or interactive elements
  benchmark [--json <file>] Run the local benchmark suite against this host's Chromium
  mcp start                 Serve the MCP tool server over stdio
  serve [--addr <ip:port>]   Serve the REST/WebSocket API (token via --token or
                            JX_API_TOKEN; loopback without a token)
  config                    Print the effective configuration
  config validate <file>    Validate a JSON configuration file

COMMON OPTIONS:
  --json                    Machine-readable output where supported
  --no-sandbox              Run Chromium without its sandbox (restricted hosts only)
  --executable <path>       Explicit Chromium executable
  --help                    Show this help
";

fn main() -> ExitCode {
    let args: Vec<String> = std::env::args().skip(1).collect();
    match run(&args) {
        Ok(code) => code,
        Err(e) => {
            eprintln!("error: {e}");
            ExitCode::FAILURE
        }
    }
}

fn flag(args: &[String], name: &str) -> bool {
    args.iter().any(|a| a == name)
}

fn option(args: &[String], name: &str) -> Option<String> {
    args.iter()
        .position(|a| a == name)
        .and_then(|i| args.get(i + 1))
        .cloned()
}

fn positional(args: &[String]) -> Option<String> {
    let mut skip_next = false;
    for a in args {
        if skip_next {
            skip_next = false;
            continue;
        }
        if matches!(
            a.as_str(),
            "--mode" | "--out" | "--executable" | "--from" | "--json"
        ) {
            skip_next = true;
            continue;
        }
        if a.starts_with("--") {
            continue;
        }
        return Some(a.clone());
    }
    None
}

fn load_config() -> JxResult<BrowserConfig> {
    // $JX_BROWSER_CONFIG, then ./jx-browser.json, then defaults.
    let path = std::env::var("JX_BROWSER_CONFIG")
        .map(PathBuf::from)
        .unwrap_or_else(|_| PathBuf::from("jx-browser.json"));
    if path.is_file() {
        let text = std::fs::read_to_string(&path)?;
        BrowserConfig::from_json(&text).map_err(|e| {
            jx_core::JxError::new(
                jx_core::ErrorKind::Configuration,
                format!("{}: {e}", path.display()),
            )
        })
    } else {
        Ok(BrowserConfig::default())
    }
}

fn chromium_binary(cfg: &BrowserConfig) -> JxResult<jx_platform::chromium::ChromiumBinary> {
    jx_platform::discover_chromium(cfg.executable.as_deref())
}

fn run(args: &[String]) -> JxResult<ExitCode> {
    let Some(cmd) = args.first().map(String::as_str) else {
        print!("{USAGE}");
        return Ok(ExitCode::SUCCESS);
    };
    match cmd {
        "--help" | "-h" | "help" => {
            print!("{USAGE}");
            Ok(ExitCode::SUCCESS)
        }
        "doctor" => doctor(),
        "status" => status(),
        "config" => config_cmd(&args[1..]),
        "install" => install(&args[1..]),
        "launch" => launch(&args[1..]),
        "screenshot" => screenshot(&args[1..]),
        "extract" => extract(&args[1..]),
        "benchmark" => bench::run(&args[1..]),
        "serve" => serve(&args[1..]),
        "mcp" => match args.get(1).map(String::as_str) {
            Some("start") => mcp::serve_stdio().map(|_| ExitCode::SUCCESS),
            _ => Err(jx_core::JxError::invalid_argument(
                "usage: jx-browser mcp start",
            )),
        },
        other => Err(jx_core::JxError::invalid_argument(format!(
            "unknown command {other}; see --help"
        ))),
    }
}

fn doctor() -> JxResult<ExitCode> {
    let cfg = load_config()?;
    let platform = jx_platform::Platform::current();
    println!("JX Browser doctor");
    println!(
        "  platform:        {} ({})",
        platform.as_str(),
        platform.arch()
    );
    println!("  data dir:        {}", jx_platform::data_dir().display());
    match chromium_binary(&cfg) {
        Ok(b) => {
            println!(
                "  chromium:        {} ({:?}{})",
                b.path.display(),
                b.source,
                b.version
                    .as_deref()
                    .map(|v| format!(", {v}"))
                    .unwrap_or_default()
            );
            // Quick usability check: ELF/Mach-O/PE file with exec bit was already checked.
            println!("  chromium status: ok");
        }
        Err(e) => {
            println!("  chromium:        NOT FOUND");
            println!();
            println!("Run `jx-browser install` with a Chromium distribution, or set JX_BROWSER_EXECUTABLE.");
            eprintln!("{e}");
            return Ok(ExitCode::FAILURE);
        }
    }
    let dl = jx_session::browser::default_paths().downloads;
    println!("  downloads:       {}", dl.display());
    Ok(ExitCode::SUCCESS)
}

fn status() -> JxResult<ExitCode> {
    let cfg = load_config()?;
    let platform = jx_platform::Platform::current();
    let chromium = chromium_binary(&cfg)
        .map(|b| b.path.display().to_string())
        .unwrap_or_else(|_| "not found".into());
    let value = serde_json::json!({
        "platform": platform.as_str(),
        "arch": platform.arch(),
        "data_dir": jx_platform::data_dir().display().to_string(),
        "chromium": chromium,
        "optimization": cfg.optimization,
        "network_policy": cfg.network,
        "navigation_timeout_ms": cfg.navigation_timeout_ms,
        "sessions_running": 0,
    });
    println!("{}", serde_json::to_string_pretty(&value)?);
    Ok(ExitCode::SUCCESS)
}

fn config_cmd(args: &[String]) -> JxResult<ExitCode> {
    match args.first().map(String::as_str) {
        Some("validate") => {
            let path = args.get(1).ok_or_else(|| {
                jx_core::JxError::invalid_argument("usage: jx-browser config validate <file>")
            })?;
            let text = std::fs::read_to_string(path)?;
            BrowserConfig::from_json(&text)
                .map_err(|e| jx_core::JxError::new(jx_core::ErrorKind::Configuration, e))?;
            println!("ok: {path}");
            Ok(ExitCode::SUCCESS)
        }
        None => {
            let cfg = load_config()?;
            println!("{}", serde_json::to_string_pretty(&cfg)?);
            Ok(ExitCode::SUCCESS)
        }
        Some(other) => Err(jx_core::JxError::invalid_argument(format!(
            "unknown config subcommand {other}"
        ))),
    }
}

/// Provision Chromium into `JX_BROWSER_HOME` from a local directory.
/// No downloads are attempted without explicit approval.
fn install(args: &[String]) -> JxResult<ExitCode> {
    let Some(from) = option(args, "--from") else {
        println!("Nothing to install automatically: JX Browser does not download browsers without explicit approval.");
        println!("Provide an existing Chromium/Chrome-For-Testing directory:");
        println!("  jx-browser install --from /path/to/chrome-linux64");
        println!(
            "or point directly at an executable with --executable <path> or JX_BROWSER_EXECUTABLE."
        );
        return Ok(ExitCode::SUCCESS);
    };
    let from = PathBuf::from(from);
    let exe = from.join(jx_platform::executable_name("chrome"));
    if !exe.is_file() {
        return Err(jx_core::JxError::new(
            jx_core::ErrorKind::Configuration,
            format!("no chrome executable in {}", from.display()),
        ));
    }
    let home = jx_platform::data_dir().join("browser");
    std::fs::create_dir_all(&home)?;
    let dest = home.join(from.file_name().unwrap_or_default());
    if dest.exists() {
        std::fs::remove_dir_all(&dest)?;
    }
    copy_dir(&from, &dest)?;
    println!("installed Chromium into {}", dest.display());
    println!(
        "set JX_BROWSER_HOME={} (or rely on discovery)",
        home.display()
    );
    Ok(ExitCode::SUCCESS)
}

fn copy_dir(from: &std::path::Path, to: &std::path::Path) -> JxResult<()> {
    std::fs::create_dir_all(to)?;
    for entry in std::fs::read_dir(from)? {
        let entry = entry?;
        let src = entry.path();
        let dst = to.join(entry.file_name());
        let ft = entry.file_type()?;
        if ft.is_dir() {
            copy_dir(&src, &dst)?;
        } else if ft.is_symlink() {
            let target = std::fs::read_link(&src)?;
            #[cfg(unix)]
            {
                std::os::unix::fs::symlink(&target, &dst)?;
            }
            #[cfg(not(unix))]
            {
                // Creating symlinks on Windows needs privileges; copy instead.
                if target.is_dir() {
                    copy_dir(&target, &dst)?;
                } else {
                    std::fs::copy(&target, &dst)?;
                }
            }
        } else {
            std::fs::copy(&src, &dst)?;
        }
    }
    Ok(())
}

fn make_browser(cfg: &BrowserConfig) -> JxResult<jx_session::Browser> {
    let binary = chromium_binary(cfg)?;
    let paths = match &cfg.data_dir {
        Some(dir) => jx_session::browser::paths_at(dir.clone()),
        None => jx_session::browser::default_paths(),
    };
    let handle = jx_session::BrowserHandle {
        binary,
        paths,
        no_sandbox: cfg.no_sandbox
            || std::env::var("JX_BROWSER_NO_SANDBOX")
                .map(|v| v == "1")
                .unwrap_or(false),
        optimization: cfg.optimization.clone(),
        policy: jx_network::NavigationPolicy::new(cfg.network.clone()),
        navigation_timeout: std::time::Duration::from_millis(cfg.navigation_timeout_ms),
        action_timeout: std::time::Duration::from_millis(cfg.action_timeout_ms),
        default_mode: jx_core::BrowserMode::Lightweight,
        headless_shell: None,
        // Configured Chromium flags actually reach the spawn.
        extra_args: cfg.extra_args.clone(),
    };
    jx_session::Browser::new(handle)
}

/// Install SIGINT/SIGTERM handlers that request a clean shutdown, so the
/// browser process is reaped instead of orphaned.
#[cfg(unix)]
fn install_shutdown_handlers() {
    extern "C" fn on_signal(_: libc::c_int) {
        jx_api::request_shutdown();
    }
    // Storing an atomic is async-signal-safe.
    unsafe {
        let handler = on_signal as *const () as libc::sighandler_t;
        libc::signal(libc::SIGINT, handler);
        libc::signal(libc::SIGTERM, handler);
    }
}

#[cfg(not(unix))]
fn install_shutdown_handlers() {}

fn serve(args: &[String]) -> JxResult<ExitCode> {
    let mut cfg = load_config()?;
    if flag(args, "--no-sandbox") {
        cfg.no_sandbox = true;
    }
    if let Some(exe) = option(args, "--executable") {
        cfg.executable = Some(PathBuf::from(exe));
    }
    let addr_text = option(args, "--addr").unwrap_or_else(|| "127.0.0.1:8080".into());
    let addr: std::net::SocketAddr = addr_text.parse().map_err(|_| {
        jx_core::JxError::invalid_argument(format!("invalid --addr {addr_text}; expected ip:port"))
    })?;
    let token = option(args, "--token").or_else(|| std::env::var("JX_API_TOKEN").ok());
    if token.is_none() && !addr.ip().is_loopback() {
        return Err(jx_core::JxError::invalid_argument(
            "refusing to serve on a non-loopback address without a token; \
             pass --token or set JX_API_TOKEN",
        ));
    }
    let browser = make_browser(&cfg)?;
    install_shutdown_handlers();
    jx_api::serve(
        browser,
        jx_api::ServerConfig {
            addr,
            token,
            shutdown: None,
        },
    )
    .map(|_| ExitCode::SUCCESS)
}

fn launch(args: &[String]) -> JxResult<ExitCode> {
    let mut cfg = load_config()?;
    if flag(args, "--no-sandbox") {
        cfg.no_sandbox = true;
    }
    if let Some(exe) = option(args, "--executable") {
        cfg.executable = Some(PathBuf::from(exe));
    }
    let mode = option(args, "--mode").unwrap_or_else(|| "lightweight".into());
    let mode = jx_core::BrowserMode::parse(&mode).ok_or_else(|| {
        jx_core::JxError::invalid_argument("mode must be lightweight, full or headed")
    })?;
    let mut browser = make_browser(&cfg)?;
    browser.handle.default_mode = mode;
    let handle = browser.new_session("cli")?;
    let session = handle.lock().unwrap();
    let id = session.id.to_string();
    let addr = session.process.addr();
    let version = session.process.browser_version().to_string();
    drop(session);
    println!(
        "launched: session={id} mode={} cdp=http://{addr} ({version})",
        mode.as_str()
    );
    println!("press Ctrl-C to stop");
    // Wait until a shutdown signal arrives; Drop then stops Chromium.
    install_shutdown_handlers();
    while !jx_api::shutdown_requested() {
        std::thread::sleep(std::time::Duration::from_millis(100));
    }
    println!("shutting down");
    Ok(ExitCode::SUCCESS)
}

fn one_shot(args: &[String]) -> JxResult<(jx_session::Browser, String, jx_core::SessionId)> {
    let url = positional(args).ok_or_else(|| jx_core::JxError::invalid_argument("missing url"))?;
    let mut cfg = load_config()?;
    if flag(args, "--no-sandbox") {
        cfg.no_sandbox = true;
    }
    if let Some(exe) = option(args, "--executable") {
        cfg.executable = Some(PathBuf::from(exe));
    }
    let browser = make_browser(&cfg)?;
    let id = {
        let handle = browser.new_session("cli")?;
        let mut session = handle.lock().unwrap();
        let id = session.id.clone();
        session.active()?.goto(&url)?;
        id
    };
    Ok((browser, url, id))
}

fn screenshot(args: &[String]) -> JxResult<ExitCode> {
    let out = option(args, "--out");
    let full_page = flag(args, "--full-page");
    let (browser, url, id) = one_shot(args)?;
    let handle = browser.get(&id, "cli", jx_permission::guard::Operation::Screenshot)?;
    let mut session = handle.lock().unwrap();
    let page = session.active()?;
    let opts = jx_core::ScreenshotOptions {
        full_page,
        ..Default::default()
    };
    let (bytes, _mime) = page.screenshot(&opts)?;
    let title = page.title().unwrap_or_default();
    let path = out
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from(format!("screenshot-{}.png", sanitize(&title))));
    std::fs::write(&path, &bytes)?;
    println!(
        "{} -> {} ({} bytes, {url})",
        title,
        path.display(),
        bytes.len()
    );
    browser.shutdown();
    Ok(ExitCode::SUCCESS)
}

fn sanitize(s: &str) -> String {
    let out: String = s
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() {
                c.to_ascii_lowercase()
            } else {
                '-'
            }
        })
        .collect();
    let trimmed = out.trim_matches('-').to_string();
    if trimmed.is_empty() {
        "page".into()
    } else {
        trimmed.chars().take(48).collect()
    }
}

fn extract(args: &[String]) -> JxResult<ExitCode> {
    let (browser, _url, id) = one_shot(args)?;
    let handle = browser.get(&id, "cli", jx_permission::guard::Operation::GetDom)?;
    let mut session = handle.lock().unwrap();
    let page = session.active()?;
    if flag(args, "--links") {
        println!("{}", serde_json::to_string_pretty(&page.get_links()?)?);
    } else if flag(args, "--interactive") {
        let elements = page.get_interactive_elements(&jx_core::InteractiveQuery::default())?;
        println!("{}", serde_json::to_string_pretty(&elements)?);
    } else {
        println!("{}", page.text()?);
    }
    browser.shutdown();
    Ok(ExitCode::SUCCESS)
}
