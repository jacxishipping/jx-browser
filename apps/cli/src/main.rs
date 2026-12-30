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
  install --download [--version <v>]
                            Download pinned Chrome for Testing (full + headless
                            shell) into JX_BROWSER_HOME; explicit opt-in only
  launch [--mode <m>]       Launch a browser and keep it running until Ctrl-C
  screenshot <url> [--out <file>] [--full-page]
                            Navigate to a URL and save a PNG screenshot
  extract <url> [--text|--links|--interactive]
                            Navigate and print text (default), links or interactive elements
  benchmark [--json <file>] Run the local benchmark suite against this host's Chromium
  mcp start [--viewer-addr <ip:port>]
                            Serve the MCP tool server over stdio; with
                            --viewer-addr also serve REST/viewer/remote
                            MCP on that address sharing the same sessions
                            (human takeover; credential via JX_API_TOKEN)
  serve [--addr <ip:port>]   Serve the REST/WebSocket API and remote MCP
                            (Streamable HTTP at POST /mcp; credential via
                            --token or JX_API_TOKEN; loopback without one)
  config                    Print the effective configuration
  config validate <file>    Validate a JSON configuration file

COMMON OPTIONS:
  --json                    Machine-readable output where supported
  --no-sandbox              Run Chromium without its sandbox (restricted hosts only)
  --executable <path>       Explicit Chromium executable
  --version                 Show version
  --help                    Show this help

CONFIG:
  Set JX_BROWSER_CONFIG to a JSON config file. A jx-browser.json in the
  working directory is NOT loaded automatically (a cloned repo must not
  be able to reconfigure your browser); point JX_BROWSER_CONFIG at it
  explicitly if you trust it. JX_LOG=error|warn|info|debug controls logs.

EXIT CODES: 0 success, 1 runtime error, 2 usage error.
";

fn main() -> ExitCode {
    let args: Vec<String> = std::env::args().skip(1).collect();
    match run(&args) {
        Ok(code) => code,
        Err(e) => {
            eprintln!("error: {e}");
            // Usage errors are distinguishable from runtime failures.
            if e.kind == jx_core::ErrorKind::InvalidArgument {
                ExitCode::from(2)
            } else {
                ExitCode::FAILURE
            }
        }
    }
}

/// Reject unknown flags and missing flag values instead of silently
/// ignoring them (a typo'd --addr must not serve on the default port).
fn validate_flags(args: &[String], with_value: &[&str], boolean: &[&str]) -> JxResult<()> {
    let mut i = 0;
    while i < args.len() {
        let a = &args[i];
        if with_value.contains(&a.as_str()) {
            match args.get(i + 1) {
                Some(v) if !v.starts_with("--") => i += 2,
                _ => {
                    return Err(jx_core::JxError::invalid_argument(format!(
                        "{a} requires a value"
                    )))
                }
            }
        } else if boolean.contains(&a.as_str()) {
            i += 1;
        } else if a.starts_with("--") {
            return Err(jx_core::JxError::invalid_argument(format!(
                "unknown flag {a}; see --help"
            )));
        } else {
            i += 1;
        }
    }
    Ok(())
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
    Ok(load_config_with_source()?.0)
}

/// The explicit config file path, if one was given. Live reload
/// re-reads exactly this file.
fn config_path() -> Option<PathBuf> {
    std::env::var("JX_BROWSER_CONFIG")
        .ok()
        .filter(|v| !v.is_empty())
        .map(PathBuf::from)
}

/// Load configuration and report where it came from.
///
/// Only an explicit `$JX_BROWSER_CONFIG` is read. A `jx-browser.json` in
/// the working directory is deliberately NOT auto-loaded: config can set
/// the Chromium executable, extra switches, sandbox and data dir, so
/// running inside a cloned repo must not silently reconfigure the
/// browser. An explicit path that does not exist is an error, not a
/// silent fall back to defaults (a typo must not disable the operator's
/// network policy).
fn load_config_with_source() -> JxResult<(BrowserConfig, String)> {
    match std::env::var("JX_BROWSER_CONFIG") {
        Ok(path) if !path.is_empty() => {
            let path = PathBuf::from(&path);
            let text = std::fs::read_to_string(&path).map_err(|e| {
                jx_core::JxError::new(
                    jx_core::ErrorKind::Configuration,
                    format!("cannot read JX_BROWSER_CONFIG {}: {e}", path.display()),
                )
            })?;
            let cfg = BrowserConfig::from_json(&text).map_err(|e| {
                jx_core::JxError::new(
                    jx_core::ErrorKind::Configuration,
                    format!("{}: {e}", path.display()),
                )
            })?;
            Ok((cfg, path.display().to_string()))
        }
        _ => {
            if PathBuf::from("jx-browser.json").is_file() {
                jx_core::log::warn(
                    "jx-browser",
                    "./jx-browser.json exists but is not loaded automatically;                      set JX_BROWSER_CONFIG=./jx-browser.json to use it",
                );
            }
            Ok((BrowserConfig::default(), "defaults".to_string()))
        }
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
        "--version" | "-V" | "version" => {
            println!("jx-browser {}", env!("CARGO_PKG_VERSION"));
            Ok(ExitCode::SUCCESS)
        }
        "doctor" => doctor(&args[1..]),
        "status" => status(&args[1..]),
        "config" => config_cmd(&args[1..]),
        "install" => install(&args[1..]),
        "launch" => launch(&args[1..]),
        "screenshot" => screenshot(&args[1..]),
        "extract" => extract(&args[1..]),
        "benchmark" => bench::run(&args[1..]),
        "serve" => serve(&args[1..]),
        "mcp" => match args.get(1).map(String::as_str) {
            Some("start") => {
                validate_flags(&args[2..], &["--viewer-addr"], &[])?;
                // Before any spawn: SIGTERM (container/systemd stop) must
                // shut Chromium down, not orphan it.
                install_shutdown_handlers();
                let viewer = match option(&args[2..], "--viewer-addr") {
                    Some(addr_text) => {
                        let addr: std::net::SocketAddr = addr_text.parse().map_err(|_| {
                            jx_core::JxError::invalid_argument(format!(
                                "invalid --viewer-addr {addr_text}; expected ip:port"
                            ))
                        })?;
                        let token = std::env::var("JX_API_TOKEN")
                            .ok()
                            .filter(|t| !t.trim().is_empty());
                        if token.is_none() && !addr.ip().is_loopback() {
                            return Err(jx_core::JxError::invalid_argument(
                                "refusing to serve the viewer on a non-loopback address without a token; set JX_API_TOKEN",
                            ));
                        }
                        if token.is_none() {
                            jx_core::log::warn(
                                "jx-browser",
                                "viewer without JX_API_TOKEN: any local process is the operator and can take over sessions; set JX_API_TOKEN",
                            );
                        }
                        let cfg = load_config()?;
                        Some(mcp::ViewerConfig {
                            addr,
                            token,
                            api_tokens: cfg.api_tokens.clone(),
                            cdp_endpoint_enabled: cfg.cdp_endpoint_enabled,
                            config: Some(cfg.clone()),
                            config_path: config_path(),
                        })
                    }
                    None => None,
                };
                mcp::serve_stdio(viewer).map(|_| ExitCode::SUCCESS)
            }
            _ => Err(jx_core::JxError::invalid_argument(
                "usage: jx-browser mcp start [--viewer-addr <ip:port>]",
            )),
        },
        other => Err(jx_core::JxError::invalid_argument(format!(
            "unknown command {other}; see --help"
        ))),
    }
}

fn doctor(args: &[String]) -> JxResult<ExitCode> {
    validate_flags(args, &["--executable"], &["--json", "--no-sandbox"])?;
    let (mut cfg, source) = load_config_with_source()?;
    if let Some(exe) = option(args, "--executable") {
        cfg.executable = Some(PathBuf::from(exe));
    }
    let platform = jx_platform::Platform::current();
    let data_dir = cfg.data_dir.clone().unwrap_or_else(jx_platform::data_dir);
    // Data dir must be creatable/writable, not just printable.
    let data_writable = std::fs::create_dir_all(&data_dir).is_ok() && {
        let probe = data_dir.join(".jx-doctor-probe");
        std::fs::write(&probe, b"ok").is_ok() && std::fs::remove_file(&probe).is_ok()
    };
    let chromium = chromium_binary(&cfg);
    let shell = jx_platform::discover_headless_shell();
    if flag(args, "--json") {
        let value = serde_json::json!({
            "version": env!("CARGO_PKG_VERSION"),
            "platform": platform.as_str(),
            "arch": platform.arch(),
            "config_source": source,
            "data_dir": data_dir.display().to_string(),
            "data_dir_writable": data_writable,
            "chromium": chromium.as_ref().ok().map(|b| serde_json::json!({
                "path": b.path.display().to_string(),
                "source": format!("{:?}", b.source),
                "version": b.version,
            })),
            "chromium_error": chromium.as_ref().err().map(|e| e.to_string()),
            "headless_shell": shell.as_ref().map(|b| b.path.display().to_string()),
            "ok": chromium.is_ok() && data_writable,
        });
        println!("{}", serde_json::to_string_pretty(&value)?);
        return Ok(if chromium.is_ok() && data_writable {
            ExitCode::SUCCESS
        } else {
            ExitCode::FAILURE
        });
    }
    println!("JX Browser doctor");
    println!("  version:         {}", env!("CARGO_PKG_VERSION"));
    println!(
        "  platform:        {} ({})",
        platform.as_str(),
        platform.arch()
    );
    println!("  config source:   {source}");
    println!(
        "  data dir:        {} ({})",
        data_dir.display(),
        if data_writable {
            "writable"
        } else {
            "NOT WRITABLE"
        }
    );
    match &chromium {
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
        }
        Err(e) => {
            println!("  chromium:        NOT FOUND");
            println!();
            println!("Run `jx-browser install` with a Chromium distribution, or set JX_BROWSER_EXECUTABLE.");
            eprintln!("{e}");
            return Ok(ExitCode::FAILURE);
        }
    }
    match &shell {
        Some(b) => println!("  headless shell:  {}", b.path.display()),
        None => {
            println!("  headless shell:  not found (lightweight mode falls back to full Chromium)")
        }
    }
    let dl = jx_session::browser::default_paths().downloads;
    println!("  downloads:       {}", dl.display());
    Ok(if data_writable {
        ExitCode::SUCCESS
    } else {
        ExitCode::FAILURE
    })
}

fn status(args: &[String]) -> JxResult<ExitCode> {
    validate_flags(args, &[], &["--json"])?;
    let (cfg, source) = load_config_with_source()?;
    let platform = jx_platform::Platform::current();
    let chromium = chromium_binary(&cfg)
        .map(|b| b.path.display().to_string())
        .unwrap_or_else(|_| "not found".into());
    // This is a config/host report. Live session state belongs to the
    // running server (`GET /v1/status`, MCP browser_get_status); a
    // one-shot CLI cannot know it and must not invent a number.
    let value = serde_json::json!({
        "version": env!("CARGO_PKG_VERSION"),
        "platform": platform.as_str(),
        "arch": platform.arch(),
        "config_source": source,
        "data_dir": jx_platform::data_dir().display().to_string(),
        "chromium": chromium,
        "headless_shell": jx_platform::discover_headless_shell()
            .map(|b| b.path.display().to_string()),
        "optimization": cfg.optimization,
        "network_policy": cfg.network,
        "navigation_timeout_ms": cfg.navigation_timeout_ms,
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

/// Default Chrome for Testing pin for `install --download`. Keep in
/// sync with `CFT_VERSION` in `.github/workflows/ci.yml` and the
/// Dockerfile; bump deliberately, not implicitly.
const DEFAULT_CFT_VERSION: &str = "159.0.8154.112";

const INSTALL_USAGE: &str = "\
usage:
  jx-browser install --from <dir>            copy a local Chromium/Chrome-for-Testing dir
  jx-browser install --download [--version <v>]
                                             download Chrome for Testing (full + headless
                                             shell) into JX_BROWSER_HOME
Downloads happen only with the explicit --download flag; discovery
never downloads. Default version is pinned; --version overrides it.
";

/// Provision Chromium into `JX_BROWSER_HOME`, from a local directory
/// (`--from`) or, only on explicit request, by downloading a pinned
/// Chrome for Testing build (`--download`).
fn install(args: &[String]) -> JxResult<ExitCode> {
    validate_flags(args, &["--from", "--version"], &["--download", "--help"])?;
    if flag(args, "--help") {
        print!("{INSTALL_USAGE}");
        return Ok(ExitCode::SUCCESS);
    }
    if flag(args, "--download") && option(args, "--from").is_some() {
        return Err(jx_core::JxError::invalid_argument(
            "--from and --download are mutually exclusive",
        ));
    }
    if flag(args, "--download") {
        return install_download(option(args, "--version").as_deref());
    }
    if option(args, "--version").is_some() {
        return Err(jx_core::JxError::invalid_argument(
            "--version only applies to install --download",
        ));
    }
    let Some(from) = option(args, "--from") else {
        println!("Nothing to install automatically: JX Browser does not download browsers without explicit approval.");
        println!("Download the pinned Chrome for Testing build:");
        println!("  jx-browser install --download");
        println!("or provide an existing Chromium/Chrome-For-Testing directory:");
        println!("  jx-browser install --from /path/to/chrome-linux64");
        println!(
            "or point directly at an executable with --executable <path> or JX_BROWSER_EXECUTABLE."
        );
        return Ok(ExitCode::SUCCESS);
    };
    let from = std::fs::canonicalize(&from).map_err(|e| {
        jx_core::JxError::new(
            jx_core::ErrorKind::Configuration,
            format!("cannot read --from directory {from}: {e}"),
        )
    })?;
    let exe = from.join(jx_platform::executable_name("chrome"));
    if !exe.is_file() {
        return Err(jx_core::JxError::new(
            jx_core::ErrorKind::Configuration,
            format!("no chrome executable in {}", from.display()),
        ));
    }
    // The destination is deleted before copying, so it must be provably a
    // named subdirectory of the install home — never the home itself
    // (`--from ..` / `--from /` used to make dest == home).
    let name = from.file_name().ok_or_else(|| {
        jx_core::JxError::invalid_argument(
            "--from must be a named directory like /path/to/chrome-linux64",
        )
    })?;
    let home = jx_platform::data_dir().join("browser");
    std::fs::create_dir_all(&home)?;
    let dest = home.join(name);
    if dest == home || dest.parent() != Some(home.as_path()) {
        return Err(jx_core::JxError::invalid_argument(
            "refusing to install over the browser home directory",
        ));
    }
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

/// Chrome for Testing platform slug for this host, or a clear refusal.
/// CfT publishes linux64 / mac-arm64 / mac-x64 / win64 (and win32,
/// which we do not support).
fn cft_platform() -> JxResult<&'static str> {
    match (std::env::consts::OS, std::env::consts::ARCH) {
        ("linux", "x86_64") => Ok("linux64"),
        ("macos", "aarch64") => Ok("mac-arm64"),
        ("macos", "x86_64") => Ok("mac-x64"),
        ("windows", "x86_64") => Ok("win64"),
        (os, arch) => Err(jx_core::JxError::new(
            jx_core::ErrorKind::BrowserUnavailable,
            format!(
                "install --download has no Chrome for Testing build for {os}/{arch}; \
                 provision Chromium manually with `jx-browser install --from <dir>` \
                 or set JX_BROWSER_EXECUTABLE"
            ),
        )),
    }
}

fn install_home() -> PathBuf {
    match std::env::var_os("JX_BROWSER_HOME") {
        Some(home) if !home.is_empty() => PathBuf::from(home),
        _ => jx_platform::data_dir().join("browser"),
    }
}

/// Download pinned Chrome for Testing (full + headless shell) into the
/// browser home, in the layout discovery already understands:
/// `chrome-<platform>/...` and `chrome-headless-shell-<platform>/...`
/// (macOS full Chrome ships as an .app bundle; a `Chromium.app`
/// symlink tree is added so the existing discovery paths find it).
///
/// No new dependencies: the download shells out to `curl` (or `wget`)
/// and extraction to `unzip` (or `python3 -m zipfile`, or `tar` on
/// Windows), each with a clear error when missing. Archives are
/// size-capped and checked for zip magic + a minimum size before
/// extraction; this is integrity against truncation, not a signature
/// check — the source is Google's public CfT bucket over HTTPS.
fn install_download(version: Option<&str>) -> JxResult<ExitCode> {
    let version = version.unwrap_or(DEFAULT_CFT_VERSION);
    // The version goes into a URL path and a directory name; accept
    // only the dotted-numeric shape CfT actually publishes.
    if version.is_empty()
        || !version.chars().all(|c| c.is_ascii_digit() || c == '.')
        || version.starts_with('.')
        || version.ends_with('.')
        || version.contains("..")
    {
        return Err(jx_core::JxError::invalid_argument(format!(
            "invalid Chrome for Testing version {version:?}; expected e.g. {DEFAULT_CFT_VERSION}"
        )));
    }
    let platform = cft_platform()?;
    let home = install_home();
    std::fs::create_dir_all(&home)?;
    println!(
        "downloading Chrome for Testing {version} ({platform}) into {}",
        home.display()
    );
    for kind in ["chrome", "chrome-headless-shell"] {
        let dir_name = format!("{kind}-{platform}");
        let zip_name = format!("{dir_name}.zip");
        let url = format!(
            "https://storage.googleapis.com/chrome-for-testing-public/{version}/{platform}/{zip_name}"
        );
        let zip_path = home.join(&zip_name);
        download_file(&url, &zip_path)?;
        check_zip(&zip_path)?;
        // Replace any previous copy of this build directory; the zip
        // contains exactly one top-level directory named `dir_name`.
        let dest = home.join(&dir_name);
        if dest.exists() {
            std::fs::remove_dir_all(&dest)?;
        }
        extract_zip(&zip_path, &home)?;
        let _ = std::fs::remove_file(&zip_path);
        if !dest.is_dir() {
            return Err(jx_core::JxError::new(
                jx_core::ErrorKind::BrowserUnavailable,
                format!("downloaded archive did not contain {dir_name}/"),
            ));
        }
        println!("  installed {dir_name}");
    }
    if platform.starts_with("mac-") {
        link_macos_app(&home, platform)?;
    }
    println!(
        "set JX_BROWSER_HOME={} (or rely on discovery)",
        home.display()
    );
    println!("verify with: jx-browser doctor");
    Ok(ExitCode::SUCCESS)
}

/// macOS CfT full Chrome is `chrome-mac-<arch>/Google Chrome for
/// Testing.app`; discovery looks for `Chromium.app/Contents/MacOS/
/// Chromium` under the browser home. Add that as a symlink tree
/// pointing into the bundle (relative, so the home stays movable).
#[cfg(unix)]
fn link_macos_app(home: &std::path::Path, platform: &str) -> JxResult<()> {
    let macos_dir = home.join("Chromium.app/Contents/MacOS");
    std::fs::create_dir_all(&macos_dir)?;
    let link = macos_dir.join("Chromium");
    let _ = std::fs::remove_file(&link);
    let target = format!(
        "../../../../chrome-{platform}/Google Chrome for Testing.app/Contents/MacOS/Google Chrome for Testing"
    );
    std::os::unix::fs::symlink(&target, &link)?;
    Ok(())
}

#[cfg(not(unix))]
fn link_macos_app(_home: &std::path::Path, _platform: &str) -> JxResult<()> {
    Ok(())
}

fn run_tool(program: &str, args: &[&std::ffi::OsStr]) -> Option<JxResult<()>> {
    // stdin closed: an extractor that prompts (disk full, overwrite)
    // must fail, never hang waiting on a terminal that may not exist.
    match std::process::Command::new(program)
        .args(args)
        .stdin(std::process::Stdio::null())
        .status()
    {
        Ok(status) if status.success() => Some(Ok(())),
        Ok(status) => Some(Err(jx_core::JxError::new(
            jx_core::ErrorKind::BrowserUnavailable,
            format!("{program} exited with {status}"),
        ))),
        // Not installed: let the caller try the next tool.
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => None,
        Err(e) => Some(Err(jx_core::JxError::new(
            jx_core::ErrorKind::BrowserUnavailable,
            format!("cannot run {program}: {e}"),
        ))),
    }
}

fn download_file(url: &str, dest: &std::path::Path) -> JxResult<()> {
    println!("  {url}");
    // Cap the archive size: CfT full Chrome is ~200 MB; 1 GiB is a
    // generous bound against a runaway or hostile response.
    let curl = run_tool(
        "curl",
        &[
            "-fL".as_ref(),
            "--retry".as_ref(),
            "3".as_ref(),
            "--max-filesize".as_ref(),
            "1073741824".as_ref(),
            "-o".as_ref(),
            dest.as_os_str(),
            url.as_ref(),
        ],
    );
    if let Some(result) = curl {
        return result;
    }
    let wget = run_tool("wget", &["-O".as_ref(), dest.as_os_str(), url.as_ref()]);
    if let Some(result) = wget {
        return result;
    }
    Err(jx_core::JxError::new(
        jx_core::ErrorKind::BrowserUnavailable,
        "install --download needs curl or wget on PATH; install one, or \
         provision Chromium manually with `jx-browser install --from <dir>`",
    ))
}

fn check_zip(path: &std::path::Path) -> JxResult<()> {
    use std::io::Read;
    let mut file = std::fs::File::open(path)?;
    let mut magic = [0u8; 4];
    file.read_exact(&mut magic).map_err(|e| {
        jx_core::JxError::new(
            jx_core::ErrorKind::BrowserUnavailable,
            format!("downloaded {} is truncated: {e}", path.display()),
        )
    })?;
    let size = file.metadata()?.len();
    // Real CfT archives are tens of MB; anything tiny is an error page
    // or a truncated transfer, whatever the HTTP status said.
    if &magic[..2] != b"PK" || size < 1_000_000 {
        return Err(jx_core::JxError::new(
            jx_core::ErrorKind::BrowserUnavailable,
            format!(
                "downloaded {} does not look like a Chrome for Testing archive \
                 ({size} bytes); refusing to extract",
                path.display()
            ),
        ));
    }
    Ok(())
}

fn extract_zip(zip: &std::path::Path, dest_dir: &std::path::Path) -> JxResult<()> {
    if let Some(result) = run_tool(
        "unzip",
        &[
            "-q".as_ref(),
            "-o".as_ref(),
            zip.as_os_str(),
            "-d".as_ref(),
            dest_dir.as_os_str(),
        ],
    ) {
        return result;
    }
    if let Some(result) = run_tool(
        "python3",
        &[
            "-m".as_ref(),
            "zipfile".as_ref(),
            "-e".as_ref(),
            zip.as_os_str(),
            dest_dir.as_os_str(),
        ],
    ) {
        return result;
    }
    // Windows ships bsdtar, which reads zip archives.
    if let Some(result) = run_tool(
        "tar",
        &[
            "-xf".as_ref(),
            zip.as_os_str(),
            "-C".as_ref(),
            dest_dir.as_os_str(),
        ],
    ) {
        return result;
    }
    Err(jx_core::JxError::new(
        jx_core::ErrorKind::BrowserUnavailable,
        "install --download needs unzip, python3 or tar on PATH to extract \
         the archive; install one and retry",
    ))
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
            if target.is_absolute() {
                // An absolute symlink in a browser bundle points at the
                // build machine's filesystem; recreating it verbatim can
                // aim the install at arbitrary local paths. Skip it.
                jx_core::log::warn(
                    "jx-browser",
                    &format!("skipping absolute symlink {}", src.display()),
                );
                continue;
            }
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
        transport: cfg.cdp_transport,
    };
    let mut browser = jx_session::Browser::new(handle)?;
    // Hardening state (tokens, rate limits, audit, trusted proxies)
    // bound to the config file for live reload/rotation.
    browser.set_live_auth(cfg, config_path());
    Ok(browser)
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
    validate_flags(
        args,
        &["--addr", "--token", "--executable"],
        &["--no-sandbox", "--json"],
    )?;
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
    if option(args, "--token").is_some() {
        jx_core::log::warn(
            "jx-browser",
            "--token is visible in the process list; prefer JX_API_TOKEN",
        );
    }
    let token = match token {
        Some(t) if t.trim().is_empty() => {
            return Err(jx_core::JxError::invalid_argument(
                "API credential must not be empty",
            ))
        }
        Some(t) => {
            if t.len() < 16 {
                jx_core::log::warn(
                    "jx-browser",
                    "API credential is shorter than 16 characters; use a long random value",
                );
            }
            Some(t)
        }
        None => None,
    };
    if token.is_none() && !addr.ip().is_loopback() {
        return Err(jx_core::JxError::invalid_argument(
            "refusing to serve on a non-loopback address without a token; \
             pass --token or set JX_API_TOKEN",
        ));
    }
    if cfg.cdp_endpoint_enabled {
        jx_core::log::warn(
            "jx-browser",
            "raw CDP endpoint enabled (/cdp, /json/version): CDP clients have full              control of their session and SSRF interception is off while attached;              keep the API credential secret and terminate TLS in front",
        );
    }
    install_shutdown_handlers();
    let cdp_endpoint_enabled = cfg.cdp_endpoint_enabled;
    let api_tokens = cfg.api_tokens.clone();
    let full_config = cfg.clone();
    let browser = make_browser(&cfg)?;
    jx_api::serve(
        browser,
        jx_api::ServerConfig {
            addr,
            token,
            shutdown: None,
            cdp_endpoint_enabled,
            api_tokens,
            config: Some(full_config),
            config_path: config_path(),
        },
    )
    .map(|_| ExitCode::SUCCESS)
}

fn launch(args: &[String]) -> JxResult<ExitCode> {
    validate_flags(args, &["--mode", "--executable"], &["--no-sandbox"])?;
    install_shutdown_handlers();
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
    let session = handle.lock().unwrap_or_else(|e| e.into_inner());
    let id = session.id.to_string();
    let addr = session.process.addr();
    let version = session.process.browser_version().to_string();
    drop(session);
    match addr {
        Some(addr) => println!(
            "launched: session={id} mode={} cdp=http://{addr} ({version})",
            mode.as_str()
        ),
        None => println!(
            "launched: session={id} mode={} cdp=pipe (no DevTools listener) ({version})",
            mode.as_str()
        ),
    }
    println!("press Ctrl-C to stop");
    // Wait until a shutdown signal arrives; Drop then stops Chromium.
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
        let mut session = handle.lock().unwrap_or_else(|e| e.into_inner());
        let id = session.id.clone();
        session.active()?.goto(&url)?;
        id
    };
    Ok((browser, url, id))
}

fn screenshot(args: &[String]) -> JxResult<ExitCode> {
    validate_flags(
        args,
        &["--out", "--executable"],
        &["--full-page", "--no-sandbox", "--json"],
    )?;
    let out = option(args, "--out");
    let full_page = flag(args, "--full-page");
    let (browser, url, id) = one_shot(args)?;
    let handle = browser.get(&id, "cli", jx_permission::guard::Operation::Screenshot)?;
    let mut session = handle.lock().unwrap_or_else(|e| e.into_inner());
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
    validate_flags(
        args,
        &["--executable"],
        &[
            "--text",
            "--links",
            "--interactive",
            "--no-sandbox",
            "--json",
        ],
    )?;
    let (browser, _url, id) = one_shot(args)?;
    let handle = browser.get(&id, "cli", jx_permission::guard::Operation::GetDom)?;
    let mut session = handle.lock().unwrap_or_else(|e| e.into_inner());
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
