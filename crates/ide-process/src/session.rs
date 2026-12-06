//! Ownership of a process tree started by someone else: a pseudo-terminal
//! session, whose leader `portable-pty` spawns in a new session.
//!
//! The caller keeps the leader unreaped while it uses [`SessionTree`]: it
//! waits with [`SessionTree::wait_exited`] (which leaves the leader a
//! zombie), signals or sweeps, and only then reaps. While the leader is
//! unreaped its pid, and therefore the session and group ids, cannot be
//! given to another process, so nothing unrelated is ever signalled.
//!
//! What is covered, per platform:
//! - **Unix**: the leader's own process group. On **Linux** also every
//!   process of the session (job-control jobs, background and `nohup`
//!   jobs), found through `/proc` and signalled through a pidfd after the
//!   process was re-checked, so a pid reused in between is never hit.
//!   Processes that start a new session (`setsid`, daemons) leave the tree.
//!   On macOS and the BSDs other job groups of the session are not found:
//!   closing the pseudo-terminal hangs them up, and a job that ignores the
//!   hang-up survives.
//! - **Windows**: the leader is placed in a job object that kills every
//!   member when closed. A grandchild started before the assignment, or
//!   one that breaks away from the job, escapes.

use std::io;
use std::sync::{Mutex, MutexGuard, PoisonError};

fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(PoisonError::into_inner)
}

/// Rounds of the Linux session sweep (processes may fork while it runs).
#[cfg(target_os = "linux")]
const SWEEP_ROUNDS: usize = 16;

/// Whether the leader was reaped: once it is, nothing may be signalled.
/// Callers hold this lock around [`SessionTree::kill_leader`].
#[derive(Debug, Default)]
pub struct Reaped(Mutex<bool>);

impl Reaped {
    /// Run `f` (a signal) only while the leader is unreaped.
    pub fn while_unreaped(&self, f: impl FnOnce()) -> bool {
        let reaped = lock(&self.0);
        if *reaped {
            return false;
        }
        f();
        true
    }

    pub fn is_reaped(&self) -> bool {
        *lock(&self.0)
    }
}

#[derive(Debug)]
pub struct SessionTree {
    leader: u32,
    #[cfg(windows)]
    job: std::sync::Mutex<Option<win32job::Job>>,
}

#[cfg(unix)]
impl SessionTree {
    /// Own the session led by `leader`, which must be the caller's own,
    /// unreaped child.
    pub fn adopt(leader: u32) -> io::Result<Self> {
        if cfg!(target_os = "openbsd") {
            return Err(io::Error::other(
                "process-tree ownership is not supported on this platform",
            ));
        }
        Ok(Self { leader })
    }

    /// Block until the leader has exited, leaving it unreaped. `Ok` means
    /// the session may still be signalled; an error means it may not
    /// (the leader is gone or was reaped elsewhere).
    pub fn wait_exited(&self) -> io::Result<()> {
        #[cfg(not(target_os = "openbsd"))]
        {
            use rustix::process::{WaitId, WaitIdOptions};
            let pid = pid(self.leader)?;
            loop {
                match rustix::process::waitid(
                    WaitId::Pid(pid),
                    WaitIdOptions::EXITED | WaitIdOptions::NOWAIT,
                ) {
                    Ok(_) => return Ok(()),
                    Err(rustix::io::Errno::INTR) => continue,
                    Err(err) => return Err(err.into()),
                }
            }
        }
        #[cfg(target_os = "openbsd")]
        Err(io::Error::other("unsupported"))
    }

    /// Kill the leader's process group. Callers hold their reap lock and
    /// have checked the leader is unreaped.
    pub fn kill_leader(&self) {
        if let Ok(pid) = pid(self.leader) {
            let _ = rustix::process::kill_process_group(pid, rustix::process::Signal::KILL);
        }
    }

    /// Kill the leader's group and, on Linux, every process of the
    /// session. Returns how many session members (other than the group)
    /// were signalled. Same precondition as [`kill_leader`](Self::kill_leader).
    pub fn kill_all(&self) -> usize {
        self.kill_leader();
        #[cfg(target_os = "linux")]
        {
            sweep(self.leader)
        }
        #[cfg(not(target_os = "linux"))]
        {
            0
        }
    }
}

#[cfg(unix)]
fn pid(raw: u32) -> io::Result<rustix::process::Pid> {
    i32::try_from(raw)
        .ok()
        .and_then(rustix::process::Pid::from_raw)
        .ok_or_else(|| io::Error::other("invalid process id"))
}

/// Session id, state and start time of a process, from `/proc/<pid>/stat`.
#[cfg(target_os = "linux")]
fn stat(pid: i32) -> Option<(u32, char, u64)> {
    let text = std::fs::read_to_string(format!("/proc/{pid}/stat")).ok()?;
    // The command name may contain spaces and parentheses: fields start
    // after the last `)`.
    let rest = &text[text.rfind(')')? + 1..];
    let fields: Vec<&str> = rest.split_whitespace().collect();
    let state = fields.first()?.chars().next()?;
    let session = fields.get(3)?.parse().ok()?;
    let start = fields.get(19)?.parse().ok()?;
    Some((session, state, start))
}

/// Kill every live process whose session is `session`, except the leader.
#[cfg(target_os = "linux")]
fn sweep(session: u32) -> usize {
    use rustix::process::{Pid, PidfdFlags, Signal, pidfd_open, pidfd_send_signal};
    let mut signalled = 0;
    for _ in 0..SWEEP_ROUNDS {
        let Ok(entries) = std::fs::read_dir("/proc") else {
            return signalled;
        };
        let mut found = 0;
        for entry in entries.flatten() {
            let Some(raw) = entry
                .file_name()
                .to_str()
                .and_then(|s| s.parse::<i32>().ok())
            else {
                continue;
            };
            if u32::try_from(raw).ok() == Some(session) {
                continue;
            }
            let Some((sid, state, start)) = stat(raw) else {
                continue;
            };
            if sid != session || state == 'Z' || state == 'X' {
                continue;
            }
            let Some(pid) = Pid::from_raw(raw) else {
                continue;
            };
            let Ok(fd) = pidfd_open(pid, PidfdFlags::empty()) else {
                continue;
            };
            // The pidfd names whichever process held the pid when it was
            // opened. If the same process is still there, it is that one;
            // otherwise skip it (a new holder in this session is found in
            // the next round).
            match stat(raw) {
                Some((s, st, t)) if s == sid && t == start && st != 'Z' => {}
                _ => continue,
            }
            if pidfd_send_signal(&fd, Signal::KILL).is_ok() {
                found += 1;
            }
        }
        signalled += found;
        if found == 0 {
            break;
        }
    }
    signalled
}

#[cfg(windows)]
impl SessionTree {
    /// Own the process tree of `leader` (its handle) through a job object
    /// that kills every member when closed.
    pub fn adopt(leader: u32, handle: std::os::windows::io::RawHandle) -> io::Result<Self> {
        let mut info = win32job::ExtendedLimitInfo::new();
        info.limit_kill_on_job_close();
        let job = win32job::Job::create_with_limit_info(&info).map_err(io::Error::other)?;
        job.assign_process(handle as isize)
            .map_err(io::Error::other)?;
        Ok(Self {
            leader,
            job: std::sync::Mutex::new(Some(job)),
        })
    }

    /// Nothing to wait for here: the caller's handle keeps the pid.
    pub fn wait_exited(&self) -> io::Result<()> {
        Ok(())
    }

    pub fn kill_leader(&self) {
        self.kill_all();
    }

    pub fn kill_all(&self) -> usize {
        let _ = self.leader;
        drop(
            self.job
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .take(),
        );
        0
    }
}

#[cfg(not(any(unix, windows)))]
impl SessionTree {
    /// Fail closed: without a way to own the tree, nothing runs.
    pub fn adopt(_leader: u32) -> io::Result<Self> {
        Err(io::Error::other(
            "process-tree ownership is not supported on this platform",
        ))
    }
    pub fn wait_exited(&self) -> io::Result<()> {
        Err(io::Error::other("unsupported"))
    }
    pub fn kill_leader(&self) {}
    pub fn kill_all(&self) -> usize {
        0
    }
}

impl SessionTree {
    /// For the caller's wait thread: wait for the leader to exit, remove
    /// whatever is left of its tree, then reap it with `reap` (the
    /// caller's blocking wait on its child handle) and mark it reaped.
    /// Signals are sent only while the leader is known to be unreaped.
    pub fn wait_and_reap<T>(&self, reaped: &Reaped, reap: impl FnOnce() -> T) -> T {
        if cfg!(windows) {
            // The caller's process handle keeps the pid; closing the job
            // afterwards removes the descendants.
            let status = reap();
            let mut done = lock(&reaped.0);
            self.kill_all();
            *done = true;
            return status;
        }
        match self.wait_exited() {
            Ok(()) => {
                // A zombie: its ids are still ours, and reaping is instant.
                let mut done = lock(&reaped.0);
                self.kill_all();
                let status = reap();
                *done = true;
                status
            }
            Err(err) => {
                log::warn!("waiting for {} failed: {err}", self.leader);
                // The leader may already be gone: stop signalling, then
                // wait without holding the lock.
                *lock(&reaped.0) = true;
                reap()
            }
        }
    }
}
