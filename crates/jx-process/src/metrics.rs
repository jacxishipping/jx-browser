//! Per-process resource accounting from `/proc` (Linux) with a portable
//! fallback.

/// Memory and CPU snapshot of one process tree.
#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub struct ProcessSnapshot {
    /// Resident set size in KiB summed over the process tree.
    pub rss_kib: u64,
    /// Number of live processes in the tree.
    pub processes: u32,
    /// CPU time (user+system) in clock ticks summed over the tree.
    pub cpu_ticks: u64,
}

impl ProcessSnapshot {
    pub fn rss_mb(&self) -> f64 {
        self.rss_kib as f64 / 1024.0
    }
}

/// Reads resource usage for a process tree rooted at `root_pid`.
pub struct ProcessMetrics;

impl ProcessMetrics {
    /// Snapshot the tree rooted at `root_pid`.
    ///
    /// Linux: reads `/proc/<pid>/statm` and walks children via
    /// `/proc/<pid>/task/*/children`. Other platforms return an empty
    /// snapshot (reported as unavailable, never as zero utilization).
    pub fn snapshot(root_pid: u32) -> Option<ProcessSnapshot> {
        #[cfg(target_os = "linux")]
        {
            Some(linux::snapshot(root_pid))
        }
        #[cfg(not(target_os = "linux"))]
        {
            let _ = root_pid;
            None
        }
    }
}

#[cfg(target_os = "linux")]
mod linux {
    use super::ProcessSnapshot;

    fn read_statm(pid: u32) -> Option<(u64, u64)> {
        let text = std::fs::read_to_string(format!("/proc/{pid}/statm")).ok()?;
        let mut it = text.split_whitespace();
        let _size: u64 = it.next()?.parse().ok()?;
        let resident: u64 = it.next()?.parse().ok()?;
        // statm reports pages.
        Some((resident, 4)) // 4 KiB pages is the norm on supported targets
    }

    fn read_cpu_ticks(pid: u32) -> Option<u64> {
        let text = std::fs::read_to_string(format!("/proc/{pid}/stat")).ok()?;
        // Fields after the comm field "(name)".
        let after = text.rsplit_once(')')?.1;
        let fields: Vec<&str> = after.split_whitespace().collect();
        // utime is field 14 overall, stime 15; after comm they are indices 11 and 12.
        let utime: u64 = fields.get(11)?.parse().ok()?;
        let stime: u64 = fields.get(12)?.parse().ok()?;
        Some(utime + stime)
    }

    fn children(pid: u32) -> Vec<u32> {
        let mut out = Vec::new();
        let Ok(tasks) = std::fs::read_dir(format!("/proc/{pid}/task")) else {
            return out;
        };
        for task in tasks.flatten() {
            let path = task.path().join("children");
            if let Ok(text) = std::fs::read_to_string(path) {
                for tok in text.split_whitespace() {
                    if let Ok(p) = tok.parse::<u32>() {
                        out.push(p);
                    }
                }
            }
        }
        out
    }

    pub fn snapshot(root: u32) -> ProcessSnapshot {
        let mut stack = vec![root];
        let mut seen = std::collections::BTreeSet::new();
        let mut snap = ProcessSnapshot::default();
        while let Some(pid) = stack.pop() {
            if !seen.insert(pid) {
                continue;
            }
            if let Some((resident_pages, page_kib)) = read_statm(pid) {
                snap.rss_kib += resident_pages * page_kib;
                snap.processes += 1;
            }
            if let Some(ticks) = read_cpu_ticks(pid) {
                snap.cpu_ticks += ticks;
            }
            stack.extend(children(pid));
        }
        snap
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn snapshot_of_self_is_nonzero() {
        if let Some(s) = ProcessMetrics::snapshot(std::process::id()) {
            assert!(s.rss_kib > 0);
            assert!(s.processes >= 1);
            assert!(s.rss_mb() > 0.0);
        }
    }

    #[test]
    fn snapshot_of_missing_pid_is_empty() {
        if let Some(s) = ProcessMetrics::snapshot(4_000_000) {
            assert_eq!(s.processes, 0);
        }
    }
}
