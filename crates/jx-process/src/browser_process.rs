//! Chromium process: spawn with an isolated profile, wait for the DevTools
//! endpoint, expose its address, and shut down cleanly (or force-kill).

use jx_core::{ErrorKind, JxError, JxResult};
use jx_platform::{kill_tree, Platform};
use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

/// How to launch one Chromium instance.
#[derive(Debug, Clone)]
pub struct BrowserProcessOptions {
    /// Chromium executable.
    pub binary: PathBuf,
    /// Isolated user-data directory for this browser.
    pub user_data_dir: PathBuf,
    /// Headless (true) or headed (false).
    pub headless: bool,
    /// Fixed port; `None` picks a free one.
    pub port: Option<u16>,
    /// Disable the Chromium sandbox (hosts without user namespaces).
    pub no_sandbox: bool,
    /// Extra switches.
    pub extra_args: Vec<String>,
    /// How long to wait for the DevTools endpoint.
    pub startup_timeout: Duration,
}

impl BrowserProcessOptions {
    pub fn new(binary: impl Into<PathBuf>, user_data_dir: impl Into<PathBuf>) -> Self {
        Self {
            binary: binary.into(),
            user_data_dir: user_data_dir.into(),
            headless: true,
            port: None,
            no_sandbox: false,
            extra_args: Vec::new(),
            startup_timeout: Duration::from_secs(30),
        }
    }
}

/// A running Chromium process with an isolated profile.
#[derive(Debug)]
pub struct BrowserProcess {
    child: Option<Child>,
    pid: u32,
    addr: SocketAddr,
    user_data_dir: PathBuf,
    version: jx_cdp::http::DevToolsVersion,
    started: Instant,
}

/// Last `max` bytes of a log file, lossily decoded.
fn read_log_tail(path: &Path, max: usize) -> String {
    use std::io::{Read, Seek, SeekFrom};
    let Ok(mut f) = std::fs::File::open(path) else {
        return String::new();
    };
    let len = f.metadata().map(|m| m.len()).unwrap_or(0);
    if len > max as u64 {
        let _ = f.seek(SeekFrom::End(-(max as i64)));
    }
    let mut buf = Vec::new();
    let _ = f.read_to_end(&mut buf);
    String::from_utf8_lossy(&buf).to_string()
}

/// Read the port Chromium actually bound from its `DevToolsActivePort` file.
///
/// Chromium writes this when started with `--remote-debugging-port=0`, which
/// avoids the bind-then-close race of picking a port ourselves (two browsers
/// started at once could otherwise be handed the same port).
fn wait_for_devtools_port(
    user_data_dir: &std::path::Path,
    deadline: std::time::Instant,
) -> JxResult<u16> {
    let path = user_data_dir.join("DevToolsActivePort");
    loop {
        if let Ok(text) = std::fs::read_to_string(&path) {
            if let Some(port) = text
                .lines()
                .next()
                .and_then(|l| l.trim().parse::<u16>().ok())
            {
                return Ok(port);
            }
        }
        if std::time::Instant::now() >= deadline {
            return Err(JxError::new(
                ErrorKind::Timeout,
                "Chromium did not report a DevTools port",
            ));
        }
        std::thread::sleep(std::time::Duration::from_millis(25));
    }
}

impl BrowserProcess {
    /// Spawn Chromium and wait until its DevTools endpoint answers.
    pub fn spawn(opts: &BrowserProcessOptions) -> JxResult<Self> {
        if !opts.binary.is_file() {
            return Err(JxError::new(
                ErrorKind::BrowserUnavailable,
                format!("Chromium executable not found: {}", opts.binary.display()),
            ));
        }
        std::fs::create_dir_all(&opts.user_data_dir)?;
        // Port 0 lets Chromium pick and report its own port, race-free.
        let requested_port = opts.port;
        let port_arg = requested_port.unwrap_or(0);

        let mut cmd = Command::new(&opts.binary);
        cmd.arg(format!("--remote-debugging-port={port_arg}"))
            .arg("--remote-debugging-address=127.0.0.1")
            .arg(format!("--user-data-dir={}", opts.user_data_dir.display()))
            .arg("--no-first-run")
            .arg("--no-default-browser-check")
            .arg("--disable-background-networking")
            .arg("--disable-component-update")
            .arg("--disable-sync")
            .arg("--disable-default-apps")
            .arg("--metrics-recording-only")
            .arg("--password-store=basic")
            .arg("--use-mock-keychain");
        if opts.headless {
            // The modern headless mode is a full browser without a window.
            cmd.arg("--headless=new");
        }
        if opts.no_sandbox {
            cmd.arg("--no-sandbox");
        }
        if Platform::current() == Platform::Linux {
            cmd.arg("--disable-dev-shm-usage");
        }
        for arg in &opts.extra_args {
            cmd.arg(arg);
        }
        // Keep a blank page alive as an initial target.
        cmd.arg("about:blank");
        // Chromium is chatty on stderr. A pipe that nobody drains would fill
        // and deadlock the browser, so stderr goes to a log file in the
        // profile directory; startup failures read its tail.
        let log_path = opts.user_data_dir.join("chrome.log");
        let log = std::fs::File::create(&log_path)?;
        let log_err = log.try_clone()?;
        cmd.stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::from(log_err));
        #[cfg(unix)]
        {
            use std::os::unix::process::CommandExt;
            // Own process group, so shutdown can signal the whole tree.
            cmd.process_group(0);
        }

        let mut child = cmd.spawn().map_err(|e| {
            JxError::new(
                ErrorKind::BrowserUnavailable,
                format!("failed to spawn Chromium {}: {e}", opts.binary.display()),
            )
        })?;
        let pid = child.id();

        let deadline = Instant::now() + opts.startup_timeout;
        let port = match requested_port {
            Some(p) => p,
            None => wait_for_devtools_port(&opts.user_data_dir, deadline)?,
        };
        let addr: SocketAddr = format!("127.0.0.1:{port}")
            .parse()
            .expect("valid loopback addr");
        let version = loop {
            if let Some(status) = child.try_wait()? {
                let tail = read_log_tail(&log_path, 2048);
                return Err(JxError::new(
                    ErrorKind::BrowserUnavailable,
                    format!("Chromium exited during startup ({status}): {}", tail.trim()),
                ));
            }
            match jx_cdp::http::version(addr, Duration::from_millis(500)) {
                Ok(v) => break v,
                Err(_) if Instant::now() < deadline => {
                    std::thread::sleep(Duration::from_millis(100));
                }
                Err(e) => {
                    let _ = kill_tree(pid, true);
                    // Never wait unbounded: on Windows the tree kill can fail
                    // and wait() would then block forever.
                    let deadline = Instant::now() + Duration::from_secs(5);
                    while Instant::now() < deadline {
                        match child.try_wait() {
                            Ok(Some(_)) => break,
                            Ok(None) => std::thread::sleep(Duration::from_millis(50)),
                            Err(_) => break,
                        }
                    }
                    if matches!(child.try_wait(), Ok(None)) {
                        let _ = child.kill();
                    }
                    return Err(JxError::new(
                        ErrorKind::Timeout,
                        format!("Chromium DevTools endpoint did not come up: {e}"),
                    ));
                }
            }
        };

        Ok(Self {
            child: Some(child),
            pid,
            addr,
            user_data_dir: opts.user_data_dir.clone(),
            version,
            started: Instant::now(),
        })
    }

    /// Loopback address of the DevTools HTTP endpoint.
    pub fn addr(&self) -> SocketAddr {
        self.addr
    }

    pub fn pid(&self) -> u32 {
        self.pid
    }

    /// Browser version string reported by Chromium (e.g. "Chrome/160.0...").
    pub fn browser_version(&self) -> &str {
        &self.version.browser
    }

    pub fn user_data_dir(&self) -> &Path {
        &self.user_data_dir
    }

    pub fn uptime(&self) -> Duration {
        self.started.elapsed()
    }

    /// Whether the process is still running (does not reap).
    pub fn is_alive(&mut self) -> bool {
        match self.child.as_mut() {
            Some(child) => matches!(child.try_wait(), Ok(None)),
            None => false,
        }
    }

    /// Resource snapshot of the browser tree.
    pub fn metrics(&self) -> Option<jx_process_metrics::ProcessSnapshot> {
        jx_process_metrics::ProcessMetrics::snapshot(self.pid)
    }

    /// Graceful shutdown: SIGTERM the group, wait up to `grace`, then SIGKILL.
    pub fn shutdown(&mut self, grace: Duration) -> JxResult<()> {
        let Some(mut child) = self.child.take() else {
            return Ok(());
        };
        let _ = kill_tree(self.pid, false);
        let deadline = Instant::now() + grace;
        loop {
            match child.try_wait() {
                Ok(Some(_)) => break,
                Ok(None) if Instant::now() < deadline => {
                    std::thread::sleep(Duration::from_millis(50));
                }
                Ok(None) => {
                    let _ = kill_tree(self.pid, true);
                    let _ = child.wait();
                    break;
                }
                Err(_) => {
                    let _ = kill_tree(self.pid, true);
                    break;
                }
            }
        }
        // Renderers, zygotes and the crashpad handler may outlive the parent
        // briefly. Force-kill the group and wait until nothing is left.
        let _ = kill_tree(self.pid, true);
        if !jx_platform::process_control::wait_group_gone(self.pid, Duration::from_secs(5)) {
            return Err(JxError::new(
                ErrorKind::BrowserUnavailable,
                format!(
                    "browser process group {} did not exit after SIGKILL",
                    self.pid
                ),
            ));
        }
        Ok(())
    }
}

impl Drop for BrowserProcess {
    fn drop(&mut self) {
        let _ = self.shutdown(Duration::from_secs(2));
    }
}

// Small alias so the metrics type is reachable through this module.
mod jx_process_metrics {
    pub use crate::metrics::{ProcessMetrics, ProcessSnapshot};
}
