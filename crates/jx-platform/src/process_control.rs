//! Process termination, portably.

use crate::Platform;
use std::process::{Child, Command};

/// Platform process helpers used by the process manager.
#[derive(Debug, Clone, Copy, Default)]
pub struct ProcessPlatform;

impl ProcessPlatform {
    /// Ask the process to terminate (SIGTERM on Unix, TerminateProcess on Windows).
    pub fn terminate(&self, child: &mut Child) -> std::io::Result<()> {
        child.kill()
    }
}

/// Signal the process group rooted at `pid` (Unix) or the process tree
/// (Windows).
///
/// On Unix the browser is started in its own process group, so signalling the
/// negative pid terminates Chromium and every renderer/GPU child it forked.
/// Returns `Ok(())` when the signal was delivered; an error only when the
/// target could not be signalled for a reason other than "already gone".
pub fn kill_tree(pid: u32, force: bool) -> std::io::Result<()> {
    match Platform::current() {
        Platform::Windows => {
            let mut cmd = Command::new("taskkill");
            cmd.args(["/PID", &pid.to_string(), "/T"]);
            if force {
                cmd.arg("/F");
            }
            let status = cmd.status()?;
            if status.success() {
                Ok(())
            } else {
                Err(std::io::Error::other(format!(
                    "taskkill exited with {status}"
                )))
            }
        }
        _ => {
            #[cfg(unix)]
            {
                let sig = if force { libc::SIGKILL } else { libc::SIGTERM };
                let target = -(pid as i32);
                // SAFETY: kill(2) has no memory-safety preconditions; the pid
                // is only used as a number.
                let rc = unsafe { libc::kill(target, sig) };
                if rc == 0 {
                    return Ok(());
                }
                let err = std::io::Error::last_os_error();
                if err.raw_os_error() == Some(libc::ESRCH) {
                    // The group is already gone; stopping it is satisfied.
                    return Ok(());
                }
                Err(err)
            }
            #[cfg(not(unix))]
            {
                let _ = (pid, force);
                Err(std::io::Error::other(
                    "kill_tree unsupported on this platform",
                ))
            }
        }
    }
}

/// Stop (`SIGSTOP`) or resume (`SIGCONT`) the whole process group rooted
/// at `pid`. Suspending only the leader would leave renderers running;
/// the group is the unit the browser was spawned as. Windows has no
/// equivalent here and returns an error (suspension is a no-op there).
pub fn signal_group(pid: u32, stop: bool) -> std::io::Result<()> {
    #[cfg(unix)]
    {
        let sig = if stop { libc::SIGSTOP } else { libc::SIGCONT };
        // SAFETY: kill(2) has no memory-safety preconditions.
        let rc = unsafe { libc::kill(-(pid as i32), sig) };
        if rc == 0 {
            return Ok(());
        }
        let err = std::io::Error::last_os_error();
        if err.raw_os_error() == Some(libc::ESRCH) {
            return Ok(());
        }
        Err(err)
    }
    #[cfg(not(unix))]
    {
        let _ = (pid, stop);
        Err(std::io::Error::other(
            "process suspension is not supported on this platform",
        ))
    }
}

/// Whether a single pid exists (for orphan-profile sweeping). EPERM means
/// it exists but belongs to someone else — still alive.
pub fn pid_alive(pid: u32) -> bool {
    #[cfg(unix)]
    {
        // SAFETY: kill(2) with signal 0 only probes for existence.
        let rc = unsafe { libc::kill(pid as i32, 0) };
        if rc == 0 {
            return true;
        }
        std::io::Error::last_os_error().raw_os_error() != Some(libc::ESRCH)
    }
    #[cfg(not(unix))]
    {
        let _ = pid;
        true
    }
}

/// Whether any process (including a zombie not yet reaped) remains in the
/// process group rooted at `pid`.
pub fn group_alive(pid: u32) -> bool {
    #[cfg(unix)]
    {
        // SAFETY: kill(2) with signal 0 only probes for existence.
        let rc = unsafe { libc::kill(-(pid as i32), 0) };
        if rc == 0 {
            return true;
        }
        let err = std::io::Error::last_os_error();
        // EPERM means it exists but we cannot signal it; ESRCH means gone.
        err.raw_os_error() != Some(libc::ESRCH)
    }
    #[cfg(not(unix))]
    {
        let _ = pid;
        false
    }
}

/// Wait until the process group is gone or `timeout` elapses.
/// Returns true when the group is gone.
pub fn wait_group_gone(pid: u32, timeout: std::time::Duration) -> bool {
    let start = std::time::Instant::now();
    while start.elapsed() < timeout {
        if !group_alive(pid) {
            return true;
        }
        std::thread::sleep(std::time::Duration::from_millis(25));
    }
    !group_alive(pid)
}

#[cfg(test)]
mod tests {
    // Every test here is Unix-only, so the imports are too.
    #[cfg(unix)]
    use super::*;
    #[cfg(unix)]
    use std::os::unix::process::CommandExt;

    #[cfg(unix)]
    #[test]
    fn kill_tree_terminates_process_group() {
        // Start a child in its own process group, exactly as the process
        // manager starts Chromium, then terminate the group.
        let mut child = Command::new("sleep")
            .arg("30")
            .process_group(0)
            .spawn()
            .expect("spawn sleep");
        let pid = child.id();
        kill_tree(pid, true).expect("kill_tree");
        let status = child.wait().expect("wait");
        assert!(
            !status.success(),
            "sleep was terminated by a signal: {status:?}"
        );
    }

    #[cfg(unix)]
    #[test]
    fn kill_tree_of_gone_process_is_ok() {
        let mut child = Command::new("true").spawn().expect("spawn true");
        let pid = child.id();
        let _ = child.wait();
        // The pid (and its group) no longer exist; this is not an error.
        assert!(kill_tree(pid, true).is_ok());
    }
}
