//! Process-tree memory measurement.
//!
//! The IDE's footprint includes every child process (language servers).
//! On Linux this reads `/proc`: RSS from `status` and, where readable, PSS
//! from `smaps_rollup` (PSS divides shared pages between processes, so the
//! sum does not double-count shared libraries). Other platforms return
//! `None`; see the performance documentation.

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProcessMemory {
    pub pid: u32,
    pub name: String,
    pub rss_kib: u64,
    pub pss_kib: Option<u64>,
}

#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct ProcessTreeMemory {
    pub processes: Vec<ProcessMemory>,
}

impl ProcessTreeMemory {
    pub fn total_rss_kib(&self) -> u64 {
        self.processes.iter().map(|p| p.rss_kib).sum()
    }

    /// Sum of PSS if every process reported it.
    pub fn total_pss_kib(&self) -> Option<u64> {
        self.processes.iter().map(|p| p.pss_kib).sum()
    }
}

/// Memory of `root_pid` and all its descendants.
pub fn process_tree_memory(root_pid: u32) -> Option<ProcessTreeMemory> {
    imp::process_tree_memory(root_pid)
}

#[cfg(target_os = "linux")]
mod imp {
    use super::{ProcessMemory, ProcessTreeMemory};
    use std::fs;

    fn status_field(status: &str, field: &str) -> Option<u64> {
        status
            .lines()
            .find_map(|l| l.strip_prefix(field))
            .and_then(|rest| rest.split_whitespace().next()?.parse().ok())
    }

    fn read_process(pid: u32) -> Option<ProcessMemory> {
        let status = fs::read_to_string(format!("/proc/{pid}/status")).ok()?;
        let name = status
            .lines()
            .find_map(|l| l.strip_prefix("Name:"))
            .map(|n| n.trim().to_owned())
            .unwrap_or_default();
        let rss_kib = status_field(&status, "VmRSS:").unwrap_or(0);
        let pss_kib = fs::read_to_string(format!("/proc/{pid}/smaps_rollup"))
            .ok()
            .and_then(|s| status_field(&s, "Pss:"));
        Some(ProcessMemory {
            pid,
            name,
            rss_kib,
            pss_kib,
        })
    }

    fn children(pid: u32) -> Vec<u32> {
        let Ok(tasks) = fs::read_dir(format!("/proc/{pid}/task")) else {
            return Vec::new();
        };
        let mut out = Vec::new();
        for task in tasks.filter_map(Result::ok) {
            if let Ok(list) = fs::read_to_string(task.path().join("children")) {
                out.extend(
                    list.split_whitespace()
                        .filter_map(|p| p.parse::<u32>().ok()),
                );
            }
        }
        out.sort_unstable();
        out.dedup();
        out
    }

    pub fn process_tree_memory(root_pid: u32) -> Option<ProcessTreeMemory> {
        let mut processes = vec![read_process(root_pid)?];
        let mut stack = children(root_pid);
        let mut seen = std::collections::HashSet::from([root_pid]);
        while let Some(pid) = stack.pop() {
            if !seen.insert(pid) || seen.len() > 4096 {
                continue;
            }
            if let Some(process) = read_process(pid) {
                processes.push(process);
            }
            stack.extend(children(pid));
        }
        Some(ProcessTreeMemory { processes })
    }
}

#[cfg(not(target_os = "linux"))]
mod imp {
    pub fn process_tree_memory(_root_pid: u32) -> Option<super::ProcessTreeMemory> {
        None
    }
}

#[cfg(all(test, target_os = "linux"))]
mod tests {
    use super::*;

    #[test]
    fn measures_self_and_children() {
        let mut child = std::process::Command::new("sleep")
            .arg("5")
            .spawn()
            .unwrap();
        // `/proc/<pid>/task/<tid>/children` is documented as not always
        // reliable; one CI run missed a just-spawned child. Read again for
        // up to a second before judging.
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(1);
        let tree = loop {
            let tree = process_tree_memory(std::process::id()).unwrap();
            if tree.processes.iter().any(|p| p.pid == child.id())
                || std::time::Instant::now() > deadline
            {
                break tree;
            }
            std::thread::sleep(std::time::Duration::from_millis(20));
        };
        child.kill().unwrap();
        child.wait().unwrap();
        assert!(tree.processes[0].rss_kib > 0);
        assert!(
            tree.processes.iter().any(|p| p.pid == child.id()),
            "{tree:?}"
        );
        assert!(tree.total_rss_kib() >= tree.processes[0].rss_kib);
    }
}
