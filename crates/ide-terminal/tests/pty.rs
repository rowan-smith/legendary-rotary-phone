//! Smoke tests against a real shell in a real pseudo-terminal.

use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use ide_terminal::{Terminal, TerminalError, TerminalLimits, TerminalSpec};

/// The tests run one at a time, so one of them can count threads.
static SERIAL: Mutex<()> = Mutex::new(());

fn spec(limits: TerminalLimits) -> TerminalSpec {
    let mut spec = TerminalSpec::shell(std::env::temp_dir());
    #[cfg(unix)]
    {
        spec.program = Some(PathBuf::from("/bin/sh"));
        // A predictable prompt, no user start-up files.
        spec.env.push(("PS1".into(), "$ ".into()));
        spec.env.push(("ENV".into(), String::new()));
    }
    #[cfg(windows)]
    {
        spec.program = Some(PathBuf::from("cmd.exe"));
    }
    spec.limits = limits;
    spec
}

fn start(limits: TerminalLimits) -> Terminal {
    Terminal::spawn(spec(limits), Arc::new(|| {})).expect("a pseudo-terminal")
}

fn wait(what: &str, mut done: impl FnMut() -> bool) {
    let deadline = Instant::now() + Duration::from_secs(15);
    while !done() {
        assert!(Instant::now() < deadline, "timed out waiting for {what}");
        std::thread::sleep(Duration::from_millis(10));
    }
}

#[test]
fn runs_commands_and_reports_the_exit_code() {
    let _serial = SERIAL.lock().unwrap_or_else(|p| p.into_inner());
    let term = start(TerminalLimits::default());
    // Quotes keep the echoed command line from matching the output.
    #[cfg(unix)]
    term.write(b"echo axiom''-ok\r").unwrap();
    #[cfg(windows)]
    term.write(b"echo axiom^-ok\r\n").unwrap();
    wait("the output", || term.contents().contains("axiom-ok"));
    #[cfg(unix)]
    term.write(b"exit 3\r").unwrap();
    #[cfg(windows)]
    term.write(b"exit 3\r\n").unwrap();
    wait("the exit", || term.exit().is_some());
    let exit = term.exit().unwrap();
    assert_eq!((exit.code, exit.success, exit.killed), (3, false, false));
    assert!(matches!(term.write(b"x"), Err(TerminalError::Exited)));
}

#[cfg(unix)]
#[test]
fn resizing_reaches_the_program() {
    let _serial = SERIAL.lock().unwrap_or_else(|p| p.into_inner());
    let term = start(TerminalLimits::default());
    term.resize(30, 100);
    assert_eq!(term.snapshot().size, (30, 100));
    term.write(b"stty size\r").unwrap();
    wait("stty", || term.contents().contains("30 100"));
}

#[cfg(unix)]
#[test]
fn scrollback_and_input_are_bounded() {
    let _serial = SERIAL.lock().unwrap_or_else(|p| p.into_inner());
    let term = start(TerminalLimits {
        scrollback: 50,
        max_input: 1024,
        input_queue: 4,
    });
    term.write(b"i=0; while [ $i -lt 500 ]; do echo line$i; i=$((i+1)); done; echo do''ne\r")
        .unwrap();
    wait("the loop", || {
        term.snapshot().rows.iter().any(|r| r == "done")
    });
    term.scroll(1_000_000);
    let snapshot = term.snapshot();
    assert_eq!(snapshot.scrolled_back, 50, "scrollback is capped");
    assert!(!snapshot.cursor_visible, "no cursor while scrolled back");
    term.scroll(-1_000_000);
    assert_eq!(term.snapshot().scrolled_back, 0);
    assert!(matches!(
        term.write(&vec![b'x'; 2048]),
        Err(TerminalError::InputTooLarge(2048))
    ));
}

#[cfg(unix)]
#[test]
fn closing_kills_the_shell_and_its_foreground_job() {
    let _serial = SERIAL.lock().unwrap_or_else(|p| p.into_inner());
    let mut term = start(TerminalLimits::default());
    // A foreground job: `sh -c` prints its pid, then becomes `sleep`.
    term.write(b"sh -c 'echo p\"\"id=$$; exec sleep 1000'\r")
        .unwrap();
    wait("the job", || term.contents().contains("pid="));
    let contents = term.contents();
    let job: u32 = contents
        .split("pid=")
        .nth(1)
        .unwrap()
        .lines()
        .next()
        .unwrap()
        .trim()
        .parse()
        .unwrap();
    term.kill();
    wait("the exit", || term.exit().is_some());
    assert!(term.exit().unwrap().killed);
    drop(term);
    // Closing the pseudo-terminal hangs up the session; the job goes too.
    #[cfg(target_os = "linux")]
    wait("the job to end", || {
        std::fs::read_to_string(format!("/proc/{job}/stat"))
            .map_or(true, |s| s.split_whitespace().nth(2) == Some("Z"))
    });
    let _ = job;
}

#[cfg(unix)]
#[test]
fn bracketed_paste_is_honoured() {
    let _serial = SERIAL.lock().unwrap_or_else(|p| p.into_inner());
    let term = start(TerminalLimits::default());
    // Ask for bracketed paste the way readline does, then paste.
    term.write(b"printf '\\033[?2004h'; cat -v\r").unwrap();
    wait("bracketed mode", || term.snapshot().bracketed_paste);
    term.paste("one\ntwo").unwrap();
    term.write(b"\r").unwrap();
    wait("the paste", || term.contents().contains("^[[200~one"));
}

#[cfg(unix)]
#[test]
fn cursor_position_queries_are_answered() {
    let _serial = SERIAL.lock().unwrap_or_else(|p| p.into_inner());
    let term = start(TerminalLimits::default());
    // Ask where the cursor is (as Windows ConPTY does at start-up) and
    // print the reply without its escape byte.
    term.write(
        b"clear; stty -icanon -echo; printf '\\033[6n'; r=$(dd bs=1 count=6 2>/dev/null | tr -d '\\033'); stty sane; echo got$r\r",
    )
    .unwrap();
    wait("the reply", || term.contents().contains("got[1;1R"));
}

/// Linux: whether `pid` is a live (non-zombie) process.
#[cfg(target_os = "linux")]
fn alive(pid: u32) -> bool {
    std::fs::read_to_string(format!("/proc/{pid}/stat"))
        .ok()
        .and_then(|s| {
            let rest = &s[s.rfind(')')? + 1..];
            rest.split_whitespace().next().map(|state| state != "Z")
        })
        .unwrap_or(false)
}

#[cfg(target_os = "linux")]
fn threads() -> usize {
    std::fs::read_dir("/proc/self/task").unwrap().count()
}

/// Pids printed by the shell as `<tag>=<pid>`.
#[cfg(target_os = "linux")]
fn printed_pid(term: &Terminal, tag: &str) -> u32 {
    let marker = format!("{tag}=");
    wait(tag, || {
        term.contents()
            .split(marker.as_str())
            .nth(1)
            .and_then(|rest| rest.lines().next())
            .is_some_and(|l| l.trim().parse::<u32>().is_ok())
    });
    term.contents()
        .split(marker.as_str())
        .nth(1)
        .unwrap()
        .lines()
        .next()
        .unwrap()
        .trim()
        .parse()
        .unwrap()
}

/// Closing removes background jobs that ignore the hang-up, with their
/// children, and leaves an unrelated process alone.
#[cfg(target_os = "linux")]
#[test]
fn closing_removes_background_jobs_that_ignore_the_hangup() {
    let _serial = SERIAL.lock().unwrap_or_else(|p| p.into_inner());
    let mut unrelated = std::process::Command::new("sleep")
        .arg("1000")
        .spawn()
        .unwrap();
    let mut term = start(TerminalLimits::default());
    // A background job (its own process group under job control) that
    // ignores SIGHUP and has a child of its own.
    term.write(b"(trap '' HUP; sleep 1000 & echo gr''and=$!; wait) & echo b''g=$!\r")
        .unwrap();
    let job = printed_pid(&term, "bg");
    let grandchild = printed_pid(&term, "grand");
    assert!(alive(job) && alive(grandchild));
    term.kill();
    wait("the exit", || term.exit().is_some());
    assert!(term.exit().unwrap().killed);
    wait("the job to end", || !alive(job) && !alive(grandchild));
    assert!(alive(unrelated.id()), "an unrelated process is untouched");
    unrelated.kill().unwrap();
    unrelated.wait().unwrap();
}

/// When the shell exits by itself, what it left running in its session
/// is removed too (nothing outlives the terminal, nothing holds its
/// pseudo-terminal open).
#[cfg(target_os = "linux")]
#[test]
fn a_normal_exit_removes_leftover_jobs() {
    let _serial = SERIAL.lock().unwrap_or_else(|p| p.into_inner());
    let term = start(TerminalLimits::default());
    term.write(b"nohup sleep 1000 >/dev/null 2>&1 & echo l''eft=$!\r")
        .unwrap();
    let left = printed_pid(&term, "left");
    term.write(b"exit 0\r").unwrap();
    wait("the exit", || term.exit().is_some());
    let exit = term.exit().unwrap();
    assert!(exit.success && !exit.killed, "{exit:?}");
    wait("the leftover to end", || !alive(left));
}

/// A noisy program, a program that never reads its input (the writer
/// blocked) and repeated open/close: every terminal ends promptly and its
/// threads finish.
#[cfg(target_os = "linux")]
#[test]
fn noisy_or_blocked_terminals_close_and_leave_no_threads() {
    let _serial = SERIAL.lock().unwrap_or_else(|p| p.into_inner());
    // Warm up anything lazily started once per process.
    drop(start(TerminalLimits::default()));
    std::thread::sleep(Duration::from_millis(200));
    let before = threads();
    for round in 0..10 {
        let mut term = start(TerminalLimits {
            input_queue: 2,
            ..TerminalLimits::default()
        });
        if round % 2 == 0 {
            term.write(b"yes\r").unwrap();
            wait("output", || {
                term.contents().contains("y\ny") || term.contents().matches('y').count() > 20
            });
        } else {
            // Foreground job that never reads; fill the input queue.
            term.write(b"sleep 1000\r").unwrap();
            let chunk = vec![b'x'; 60 * 1024];
            let full = Instant::now() + Duration::from_secs(10);
            while term.write(&chunk).is_ok() {
                assert!(Instant::now() < full, "input was never refused");
            }
        }
        term.kill();
        wait("the exit", || term.exit().is_some());
        drop(term);
    }
    let deadline = Instant::now() + Duration::from_secs(15);
    while threads() > before + 1 && Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(20));
    }
    let names: Vec<String> = std::fs::read_dir("/proc/self/task")
        .unwrap()
        .flatten()
        .filter_map(|t| std::fs::read_to_string(t.path().join("comm")).ok())
        .collect();
    assert!(threads() <= before + 1, "{before} before, now {names:?}");
}
