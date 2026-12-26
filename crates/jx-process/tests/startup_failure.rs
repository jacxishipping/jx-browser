//! Startup-failure handling, exercised with fake browser binaries.
//!
//! A Chromium that exits during startup (sandbox failure, missing library)
//! must fail fast with its log tail in the error, and one that hangs must be
//! terminated at the startup deadline instead of leaking. Neither needs a
//! real Chromium, so these run everywhere Unix shell scripts do.

#![cfg(unix)]

use jx_core::ErrorKind;
use jx_process::{BrowserProcess, BrowserProcessOptions};
use std::os::unix::fs::PermissionsExt;
use std::time::{Duration, Instant};

/// Write an executable fake browser and return (binary, profile dir).
/// `{PID_FILE}` in the script is replaced with a path the script can record
/// its pid in, so a test can prove the process tree was terminated.
fn fake_browser(name: &str, script: &str) -> (std::path::PathBuf, std::path::PathBuf) {
    let dir = std::env::temp_dir().join(format!("jx-startup-{name}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).expect("create temp dir");
    let binary = dir.join("fake-chrome");
    let script = script.replace(
        "{PID_FILE}",
        &dir.join("fake-chrome.pid").display().to_string(),
    );
    std::fs::write(&binary, script).expect("write fake browser");
    let mut perms = std::fs::metadata(&binary).expect("metadata").permissions();
    perms.set_mode(0o755);
    std::fs::set_permissions(&binary, perms).expect("chmod fake browser");
    (binary, dir.join("profile"))
}

#[test]
fn exiting_browser_fails_fast_with_log_tail() {
    let (binary, profile) = fake_browser(
        "exit",
        "#!/bin/sh\necho 'fake chrome: no usable sandbox' >&2\nexit 3\n",
    );
    let mut opts = BrowserProcessOptions::new(&binary, &profile);
    // Deliberately the production default: the failure must not wait it out.
    opts.startup_timeout = Duration::from_secs(30);

    let started = Instant::now();
    let err = BrowserProcess::spawn(&opts).expect_err("exiting browser must fail");
    let elapsed = started.elapsed();

    assert_eq!(err.kind, ErrorKind::BrowserUnavailable, "{err}");
    assert!(
        err.message.contains("no usable sandbox"),
        "log tail in error: {err}"
    );
    assert!(
        elapsed < Duration::from_secs(10),
        "failed fast instead of burning the 30s timeout: {elapsed:?}"
    );
}

#[test]
fn hanging_browser_is_terminated_at_deadline() {
    let (binary, profile) = fake_browser(
        "hang",
        "#!/bin/sh\necho $$ > {PID_FILE}\necho 'fake chrome: hanging' >&2\nsleep 60\n",
    );
    let pid_file = profile.with_file_name("fake-chrome.pid");

    let mut opts = BrowserProcessOptions::new(&binary, &profile);
    opts.startup_timeout = Duration::from_millis(500);

    let started = Instant::now();
    let err = BrowserProcess::spawn(&opts).expect_err("hanging browser must time out");
    let elapsed = started.elapsed();

    assert_eq!(err.kind, ErrorKind::Timeout, "{err}");
    assert!(err.message.contains("hanging"), "log tail in error: {err}");
    assert!(
        elapsed < Duration::from_secs(10),
        "deadline plus bounded reap, not the sleep: {elapsed:?}"
    );

    let pid: u32 = std::fs::read_to_string(&pid_file)
        .expect("fake browser recorded its pid")
        .trim()
        .parse()
        .expect("pid is a number");
    assert!(
        jx_platform::process_control::wait_group_gone(pid, Duration::from_secs(5)),
        "hanging browser process group {pid} was terminated, not leaked"
    );
}
