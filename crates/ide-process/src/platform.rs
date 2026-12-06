//! Process-tree ownership per platform.
//!
//! Unix: the child starts a new process group whose id is its pid. The
//! monitor waits for the root with `waitid(WNOWAIT)`, which leaves it as a
//! zombie: its pid, and therefore the group id, cannot be reused until it is
//! reaped. Signals go to the group only while the root is unreaped, and
//! reaping happens under the same lock, so an unrelated process can never
//! be signalled. Descendants that create their own session or group
//! (daemons) leave the tree and are not tracked.
//!
//! Windows: the child is assigned to a job object configured to kill every
//! member when the job is closed. Closing the job kills the tree. A child
//! that starts a grandchild in the instant before assignment could escape.

use std::process::{Child, Command, ExitStatus};

use crate::Shared;

#[cfg(unix)]
mod imp {
    use super::*;
    use rustix::process::{Pid, Signal, WaitId, WaitIdOptions, kill_process_group};

    #[derive(Debug)]
    pub(crate) struct Tree {
        group: Pid,
    }

    pub(crate) fn prepare(command: &mut Command) {
        use std::os::unix::process::CommandExt;
        command.process_group(0);
    }

    impl Tree {
        pub(crate) fn adopt(child: &Child) -> std::io::Result<Self> {
            if cfg!(target_os = "openbsd") {
                // No `waitid(WNOWAIT)`: the group cannot be signalled safely.
                return Err(std::io::Error::other(
                    "process-tree ownership is not supported on this platform",
                ));
            }
            let group = Pid::from_child(child);
            Ok(Self { group })
        }

        /// Callers hold the state lock and have checked `!reaped`.
        pub(crate) fn kill(&self) {
            let _ = kill_process_group(self.group, Signal::KILL);
        }

        pub(crate) fn terminate(&self) {
            let _ = kill_process_group(self.group, Signal::TERM);
        }
    }

    pub(crate) fn wait_then_reap(child: &mut Child, shared: &Shared) -> Option<ExitStatus> {
        let pid = Pid::from_child(child);
        // Whether the root is known to be an unreaped zombie, so its group
        // id cannot have been reused.
        let mut zombie = false;
        #[cfg(not(target_os = "openbsd"))]
        loop {
            match rustix::process::waitid(
                WaitId::Pid(pid),
                WaitIdOptions::EXITED | WaitIdOptions::NOWAIT,
            ) {
                Ok(_) => {
                    zombie = true;
                    break;
                }
                Err(rustix::io::Errno::INTR) => continue,
                Err(err) => {
                    log::warn!("waitid failed for {}: {err}", shared.pid);
                    break;
                }
            }
        }
        // The root is a zombie: the group id is still ours. Remove any
        // descendants left in the group, then reap. If waiting failed the
        // root may already be gone and its id reused: no signal is sent,
        // and later kills are refused because the state says reaped.
        let mut state = crate::lock(&shared.state);
        if !zombie {
            // Stop signalling first, then wait without holding the lock:
            // the root may still be running, and a caller's kill must not
            // block on this thread.
            state.reaped = true;
            drop(state);
            let status = child.wait().ok();
            shared.changed.notify_all();
            return status;
        }
        let _ = kill_process_group(pid, Signal::KILL);
        // A zombie: reaping does not block.
        let status = child.wait().ok();
        state.reaped = true;
        shared.changed.notify_all();
        status
    }

    pub(crate) fn describe(status: &ExitStatus) -> String {
        use std::os::unix::process::ExitStatusExt;
        match (status.code(), status.signal()) {
            (Some(code), _) => format!("exit code {code}"),
            (None, Some(signal)) => format!("signal {signal}"),
            _ => status.to_string(),
        }
    }
}

#[cfg(windows)]
mod imp {
    use super::*;
    use std::os::windows::io::AsRawHandle;
    use std::sync::Mutex;
    use win32job::{ExtendedLimitInfo, Job};

    #[derive(Debug)]
    pub(crate) struct Tree {
        /// Closing the job kills every process in it.
        job: Mutex<Option<Job>>,
    }

    pub(crate) fn prepare(_command: &mut Command) {}

    impl Tree {
        pub(crate) fn adopt(child: &Child) -> std::io::Result<Self> {
            let mut info = ExtendedLimitInfo::new();
            info.limit_kill_on_job_close();
            let job = Job::create_with_limit_info(&info).map_err(std::io::Error::other)?;
            job.assign_process(child.as_raw_handle() as isize)
                .map_err(std::io::Error::other)?;
            Ok(Self {
                job: Mutex::new(Some(job)),
            })
        }

        pub(crate) fn kill(&self) {
            drop(crate::lock(&self.job).take());
        }

        /// No polite signal exists; the watchdog kills after the grace.
        pub(crate) fn terminate(&self) {}
    }

    pub(crate) fn wait_then_reap(child: &mut Child, shared: &Shared) -> Option<ExitStatus> {
        // The handle held by `child` keeps the pid from being reused.
        let status = child.wait().ok();
        let mut state = crate::lock(&shared.state);
        shared.tree.kill(); // descendants still in the job
        state.reaped = true;
        shared.changed.notify_all();
        status
    }

    pub(crate) fn describe(status: &ExitStatus) -> String {
        match status.code() {
            Some(code) => format!("exit code {code}"),
            None => status.to_string(),
        }
    }
}

#[cfg(not(any(unix, windows)))]
mod imp {
    use super::*;

    #[derive(Debug)]
    pub(crate) struct Tree;

    pub(crate) fn prepare(_command: &mut Command) {}

    impl Tree {
        /// Fail closed: without a way to own the tree, nothing runs.
        pub(crate) fn adopt(_child: &Child) -> std::io::Result<Self> {
            Err(std::io::Error::other(
                "process-tree ownership is not supported on this platform",
            ))
        }
        pub(crate) fn kill(&self) {}
        pub(crate) fn terminate(&self) {}
    }

    pub(crate) fn wait_then_reap(child: &mut Child, shared: &Shared) -> Option<ExitStatus> {
        let status = child.wait().ok();
        crate::lock(&shared.state).reaped = true;
        status
    }

    pub(crate) fn describe(status: &ExitStatus) -> String {
        status.to_string()
    }
}

pub(crate) use imp::{Tree, describe, prepare, wait_then_reap};
