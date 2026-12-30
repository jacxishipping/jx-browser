//! Chromium process: spawn with an isolated profile, wait for the DevTools
//! endpoint, expose its address, and shut down cleanly (or force-kill).

use jx_core::{CdpTransport, ErrorKind, JxError, JxResult};
use jx_platform::process_control::wait_group_gone;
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
    /// CDP transport. `Pipe` spawns Chromium with
    /// `--remote-debugging-pipe` (fds 3/4, no TCP listener; Unix
    /// only). `Tcp` is the default loopback DevTools port.
    pub transport: CdpTransport,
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
            transport: CdpTransport::Tcp,
        }
    }
}

/// A running Chromium process with an isolated profile.
#[derive(Debug)]
pub struct BrowserProcess {
    child: Option<Child>,
    pid: u32,
    /// DevTools TCP address; `None` in pipe mode (no listener).
    addr: Option<SocketAddr>,
    /// Pipe multiplexer; `Some` only in pipe mode.
    pipe: Option<std::sync::Arc<jx_cdp::PipeHub>>,
    user_data_dir: PathBuf,
    version: jx_cdp::http::DevToolsVersion,
    started: Instant,
}

/// Drain Chromium stderr into a bounded rotating log file. Lines are
/// flushed as they arrive so startup-failure tails are current; at
/// `MAX_LOG_BYTES` the file rotates to `chrome.log.1` (one generation).
fn spawn_log_drain(stderr: std::process::ChildStderr, log_path: PathBuf) {
    const MAX_LOG_BYTES: u64 = 8 * 1024 * 1024;
    std::thread::spawn(move || {
        use std::io::{BufRead, BufReader, Write};
        let mut reader = BufReader::new(stderr);
        let mut file = std::fs::File::create(&log_path).ok();
        let mut written: u64 = 0;
        let mut line = Vec::new();
        loop {
            line.clear();
            match reader.read_until(b'\n', &mut line) {
                Ok(0) | Err(_) => break,
                Ok(n) => {
                    if written + n as u64 > MAX_LOG_BYTES {
                        if let Some(f) = file.take() {
                            drop(f);
                            let _ = std::fs::rename(&log_path, log_path.with_extension("log.1"));
                        }
                        file = std::fs::File::create(&log_path).ok();
                        written = 0;
                    }
                    if let Some(f) = file.as_mut() {
                        let _ = f.write_all(&line);
                        let _ = f.flush();
                        written += n as u64;
                    }
                }
            }
        }
    });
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

/// Force-kill a browser that failed to start and reap it, bounded.
///
/// Dropping a `Child` does not terminate it, so every startup-failure path
/// must go through here or the browser (and its renderers) leak. Never wait
/// unbounded: on Windows the tree kill can fail and `wait()` would then block
/// forever, so each reap attempt polls against a deadline.
fn terminate_startup_child(child: &mut Child, pid: u32) {
    let _ = kill_tree(pid, true);
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        match child.try_wait() {
            Ok(Some(_)) | Err(_) => {
                // Leader reaped; give the rest of the group a bounded
                // moment to disappear (killed children reparented to init
                // can linger as zombies briefly on some hosts).
                let _ = wait_group_gone(pid, Duration::from_secs(2));
                return;
            }
            Ok(None) if Instant::now() < deadline => {
                std::thread::sleep(Duration::from_millis(50));
            }
            Ok(None) => break,
        }
    }
    // The tree kill did not take; kill the leader directly and reap it,
    // again bounded so a pathological process cannot hang startup forever.
    let _ = child.kill();
    let deadline = Instant::now() + Duration::from_secs(5);
    while Instant::now() < deadline {
        match child.try_wait() {
            Ok(Some(_)) | Err(_) => return,
            Ok(None) => std::thread::sleep(Duration::from_millis(50)),
        }
    }
}

/// Error for a browser that exited before its DevTools endpoint came up,
/// carrying the tail of its log so the cause is visible to the caller.
fn startup_exit_error(status: std::process::ExitStatus, log_path: &Path) -> JxError {
    // The stderr drain thread may not have flushed the child's last
    // lines yet when try_wait reports the exit (observed as a flake
    // under parallel load: empty tail, cause lost). The pipe is at
    // EOF once the child is gone, so the drain finishes promptly;
    // wait bounded for a non-empty, size-stable tail.
    let deadline = Instant::now() + Duration::from_millis(500);
    let mut tail = read_log_tail(log_path, 2048);
    while tail.trim().is_empty() && Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(10));
        tail = read_log_tail(log_path, 2048);
    }
    let tail = tail.trim();
    if tail.is_empty() {
        JxError::new(
            ErrorKind::BrowserUnavailable,
            format!("Chromium exited during startup ({status})"),
        )
    } else {
        JxError::new(
            ErrorKind::BrowserUnavailable,
            format!("Chromium exited during startup ({status}): {tail}"),
        )
    }
}

/// Read the port Chromium actually bound from its `DevToolsActivePort` file.
///
/// Chromium writes this when started with `--remote-debugging-port=0`, which
/// avoids the bind-then-close race of picking a port ourselves (two browsers
/// started at once could otherwise be handed the same port).
///
/// Fails fast when Chromium exits before writing the file (a sandbox or
/// library failure exits in milliseconds; waiting out the full startup
/// timeout only delays the same error), and terminates the browser on
/// timeout so a hung startup does not leak the process tree.
fn wait_for_devtools_port(
    child: &mut Child,
    pid: u32,
    user_data_dir: &Path,
    log_path: &Path,
    deadline: Instant,
) -> JxResult<u16> {
    let path = user_data_dir.join("DevToolsActivePort");
    // Poll tightly at first (the file usually appears within tens of ms, and
    // a fixed 25 ms sleep adds up to half that to every session spawn), then
    // back off so a hung browser is not busy-waited for 30 s.
    let started = Instant::now();
    loop {
        match child.try_wait() {
            Ok(Some(status)) => {
                // The leader is gone, but renderers it forked may not be.
                let _ = kill_tree(pid, true);
                return Err(startup_exit_error(status, log_path));
            }
            Ok(None) => {}
            Err(e) => {
                terminate_startup_child(child, pid);
                return Err(JxError::new(
                    ErrorKind::BrowserUnavailable,
                    format!("failed to poll Chromium during startup: {e}"),
                ));
            }
        }
        if let Ok(text) = std::fs::read_to_string(&path) {
            if let Some(port) = text
                .lines()
                .next()
                .and_then(|l| l.trim().parse::<u16>().ok())
                .filter(|port| *port != 0)
            {
                return Ok(port);
            }
        }
        if Instant::now() >= deadline {
            terminate_startup_child(child, pid);
            let tail = read_log_tail(log_path, 2048);
            let tail = tail.trim();
            return Err(JxError::new(
                ErrorKind::Timeout,
                if tail.is_empty() {
                    "Chromium did not report a DevTools port".to_string()
                } else {
                    format!("Chromium did not report a DevTools port: {tail}")
                },
            ));
        }
        let poll = if started.elapsed() < Duration::from_millis(250) {
            Duration::from_millis(2)
        } else {
            Duration::from_millis(25)
        };
        std::thread::sleep(poll);
    }
}

/// `Browser.getVersion` over the pipe, bounded by the startup
/// deadline. Maps the result onto the `/json/version` shape so the
/// rest of the runtime does not care which transport answered.
fn pipe_version(
    hub: &std::sync::Arc<jx_cdp::PipeHub>,
    deadline: Instant,
) -> JxResult<jx_cdp::http::DevToolsVersion> {
    let mut conn = jx_cdp::CdpConnection::from_pipe(hub.endpoint()?);
    // The call loop's own deadline is 60 s; the endpoint read timeout
    // is what bounds each wait, so set it to the startup budget.
    conn.set_read_timeout(deadline.saturating_duration_since(Instant::now()))?;
    let result = conn.call("Browser.getVersion", serde_json::json!({}))?;
    let get = |k: &str| {
        result
            .get(k)
            .and_then(serde_json::Value::as_str)
            .unwrap_or_default()
            .to_string()
    };
    Ok(jx_cdp::http::DevToolsVersion {
        browser: get("product"),
        protocol_version: get("protocolVersion"),
        user_agent: get("userAgent"),
        v8_version: get("jsVersion"),
        webkit_version: String::new(),
        web_socket_debugger_url: None,
    })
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
        // A reused profile still holds the previous browser's
        // DevToolsActivePort; remove it so startup cannot read a stale port
        // before this Chromium has bound its own.
        let _ = std::fs::remove_file(opts.user_data_dir.join("DevToolsActivePort"));
        // Port 0 lets Chromium pick and report its own port, race-free.
        let requested_port = opts.port;
        let port_arg = requested_port.unwrap_or(0);

        // Pipe transport: two os pipes whose child ends become fds
        // 3 (commands in) and 4 (messages out) via pre_exec dup2.
        // All ends are CLOEXEC; dup2 clears it on 3/4 in the child,
        // and the parent closes its copies of the child ends after
        // spawn so EOF means Chromium really exited.
        #[cfg(unix)]
        let pipe_fds: Option<(i32, i32, i32, i32)> = if opts.transport == CdpTransport::Pipe {
            // (parent_write, child_read, parent_read, child_write)
            let mut cmd_pipe = [0i32; 2];
            let mut msg_pipe = [0i32; 2];
            // pipe2(O_CLOEXEC) is Linux/*BSD; macOS libc has no
            // pipe2, so create plain pipes there and set FD_CLOEXEC
            // per end before spawn.
            #[cfg(any(target_os = "linux", target_os = "android"))]
            let ok = unsafe {
                libc::pipe2(cmd_pipe.as_mut_ptr(), libc::O_CLOEXEC) == 0
                    && libc::pipe2(msg_pipe.as_mut_ptr(), libc::O_CLOEXEC) == 0
            };
            #[cfg(not(any(target_os = "linux", target_os = "android")))]
            let ok = unsafe {
                let cloexec = |fd: i32| {
                    let flags = libc::fcntl(fd, libc::F_GETFD);
                    flags >= 0 && libc::fcntl(fd, libc::F_SETFD, flags | libc::FD_CLOEXEC) == 0
                };
                libc::pipe(cmd_pipe.as_mut_ptr()) == 0
                    && libc::pipe(msg_pipe.as_mut_ptr()) == 0
                    && cmd_pipe.iter().all(|&fd| cloexec(fd))
                    && msg_pipe.iter().all(|&fd| cloexec(fd))
            };
            if !ok {
                return Err(JxError::new(
                    ErrorKind::BrowserUnavailable,
                    format!(
                        "failed to create CDP pipe: {}",
                        std::io::Error::last_os_error()
                    ),
                ));
            }
            Some((cmd_pipe[1], cmd_pipe[0], msg_pipe[0], msg_pipe[1]))
        } else {
            None
        };
        #[cfg(not(unix))]
        if opts.transport == CdpTransport::Pipe {
            return Err(JxError::new(
                ErrorKind::BrowserUnavailable,
                "cdp_transport=pipe is only supported on Unix (inherited fds 3/4); use tcp on this platform",
            ));
        }

        let mut cmd = Command::new(&opts.binary);
        if opts.transport == CdpTransport::Pipe {
            cmd.arg("--remote-debugging-pipe");
        } else {
            cmd.arg(format!("--remote-debugging-port={port_arg}"))
                .arg("--remote-debugging-address=127.0.0.1");
        }
        cmd
            .arg(format!("--user-data-dir={}", opts.user_data_dir.display()))
            .arg("--no-first-run")
            .arg("--no-default-browser-check")
            .arg("--disable-background-networking")
            .arg("--disable-component-update")
            .arg("--disable-sync")
            .arg("--disable-default-apps")
            .arg("--metrics-recording-only")
            .arg("--password-store=basic")
            .arg("--use-mock-keychain")
            .arg("--disable-extensions")
            .arg("--disable-background-timer-throttling")
            .arg("--disable-renderer-backgrounding")
            .arg("--disable-backgrounding-occluded-windows")
            .arg("--disable-features=Translate,OptimizationHints,MediaRouter,InterestFeedContentSuggestions")
            .arg("--no-pings");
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
        // Chromium is chatty on stderr. It goes through a pipe drained by
        // a thread into a bounded, rotating log file in the profile
        // directory (chrome.log, one .1 generation, 8 MiB each): a direct
        // file would grow without bound for a long-lived session, and an
        // undrained pipe would deadlock the browser. Startup failures
        // read the log tail.
        let log_path = opts.user_data_dir.join("chrome.log");
        let _ = std::fs::File::create(&log_path);
        cmd.stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::piped());
        #[cfg(unix)]
        {
            use std::os::unix::process::CommandExt;
            // Own process group, so shutdown can signal the whole tree.
            cmd.process_group(0);
            if let Some((parent_write, child_read, parent_read, child_write)) = pipe_fds {
                // SAFETY: pre_exec runs in the forked child before
                // exec; only async-signal-safe libc calls here.
                unsafe {
                    cmd.pre_exec(move || {
                        if libc::dup2(child_read, 3) < 0 || libc::dup2(child_write, 4) < 0 {
                            return Err(std::io::Error::last_os_error());
                        }
                        // dup2 onto itself is a no-op that keeps
                        // FD_CLOEXEC: when the pipes landed on fds
                        // 3/4 already, exec would close them and
                        // Chromium would see EOF and exit. Clear
                        // CLOEXEC explicitly on both.
                        for fd in [3, 4] {
                            let flags = libc::fcntl(fd, libc::F_GETFD);
                            if flags < 0
                                || libc::fcntl(fd, libc::F_SETFD, flags & !libc::FD_CLOEXEC) < 0
                            {
                                return Err(std::io::Error::last_os_error());
                            }
                        }
                        // Close the originals (unless they already
                        // were 3/4) and the parent ends, so the child
                        // holds exactly fds 3 and 4 for the pipe.
                        for fd in [child_read, child_write, parent_write, parent_read] {
                            if fd > 4 {
                                libc::close(fd);
                            }
                        }
                        Ok(())
                    });
                }
            }
        }

        let mut child = cmd.spawn().map_err(|e| {
            JxError::new(
                ErrorKind::BrowserUnavailable,
                format!("failed to spawn Chromium {}: {e}", opts.binary.display()),
            )
        })?;
        let pid = child.id();
        if let Some(stderr) = child.stderr.take() {
            spawn_log_drain(stderr, log_path.clone());
        }

        let deadline = Instant::now() + opts.startup_timeout;
        #[cfg(unix)]
        let pipe = match pipe_fds {
            Some((parent_write, child_read, parent_read, child_write)) => {
                use std::os::unix::io::FromRawFd;
                // Parent closes the child ends: EOF on our read end
                // then means Chromium (and only Chromium) is gone.
                unsafe {
                    libc::close(child_read);
                    libc::close(child_write);
                    Some(jx_cdp::PipeHub::new(
                        std::fs::File::from_raw_fd(parent_read),
                        std::fs::File::from_raw_fd(parent_write),
                    ))
                }
            }
            None => None,
        };
        #[cfg(not(unix))]
        let pipe: Option<std::sync::Arc<jx_cdp::PipeHub>> = None;
        if let Some(hub) = &pipe {
            // Readiness + version over the pipe itself: there is no
            // /json/version to poll. Browser.getVersion answers at
            // browser level once DevTools is up; a dead child closes
            // the pipe and the call fails fast.
            let version = match pipe_version(hub, deadline) {
                Ok(v) => v,
                Err(e) => {
                    terminate_startup_child(&mut child, pid);
                    let tail = read_log_tail(&log_path, 2048);
                    let tail = tail.trim();
                    return Err(JxError::new(
                        e.kind,
                        if tail.is_empty() {
                            format!("Chromium CDP pipe did not come up: {}", e.message)
                        } else {
                            format!("Chromium CDP pipe did not come up: {}: {tail}", e.message)
                        },
                    ));
                }
            };
            return Ok(Self {
                child: Some(child),
                pid,
                addr: None,
                pipe: Some(std::sync::Arc::clone(hub)),
                user_data_dir: opts.user_data_dir.clone(),
                version,
                started: Instant::now(),
            });
        }
        let port = match requested_port {
            Some(p) => p,
            None => {
                wait_for_devtools_port(&mut child, pid, &opts.user_data_dir, &log_path, deadline)?
            }
        };
        let addr: SocketAddr = format!("127.0.0.1:{port}")
            .parse()
            .expect("valid loopback addr");
        let mut version_poll = Duration::from_millis(2);
        let version = loop {
            match child.try_wait() {
                Ok(Some(status)) => {
                    // The leader is gone, but renderers it forked may not be.
                    let _ = kill_tree(pid, true);
                    return Err(startup_exit_error(status, &log_path));
                }
                Ok(None) => {}
                Err(e) => {
                    terminate_startup_child(&mut child, pid);
                    return Err(JxError::new(
                        ErrorKind::BrowserUnavailable,
                        format!("failed to poll Chromium during startup: {e}"),
                    ));
                }
            }
            match jx_cdp::http::version(addr, Duration::from_millis(500)) {
                Ok(v) => break v,
                Err(_) if Instant::now() < deadline => {
                    std::thread::sleep(version_poll);
                    version_poll = (version_poll * 2).min(Duration::from_millis(50));
                }
                Err(e) => {
                    terminate_startup_child(&mut child, pid);
                    let tail = read_log_tail(&log_path, 2048);
                    let tail = tail.trim();
                    return Err(JxError::new(
                        ErrorKind::Timeout,
                        if tail.is_empty() {
                            format!("Chromium DevTools endpoint did not come up: {e}")
                        } else {
                            format!("Chromium DevTools endpoint did not come up: {e}: {tail}")
                        },
                    ));
                }
            }
        };

        Ok(Self {
            child: Some(child),
            pid,
            addr: Some(addr),
            pipe: None,
            user_data_dir: opts.user_data_dir.clone(),
            version,
            started: Instant::now(),
        })
    }

    /// Loopback address of the DevTools HTTP endpoint; `None` in
    /// pipe mode, where no DevTools socket exists.
    pub fn addr(&self) -> Option<SocketAddr> {
        self.addr
    }

    /// CDP transport this process was spawned with.
    pub fn transport(&self) -> CdpTransport {
        if self.pipe.is_some() {
            CdpTransport::Pipe
        } else {
            CdpTransport::Tcp
        }
    }

    /// Pipe multiplexer for minting CDP endpoints; `None` in TCP mode.
    pub fn pipe_hub(&self) -> Option<std::sync::Arc<jx_cdp::PipeHub>> {
        self.pipe.clone()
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
