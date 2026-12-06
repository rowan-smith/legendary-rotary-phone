---
title: Process supervision
---

# Process supervision

Every external program the IDE runs for you (language servers and [tasks](./tasks.md); later debug adapters) is started by the `ide-process` supervisor. It answers one question: **how** does a process run and stop safely? Whether it may run at all is decided by [workspace trust](./security.md#permissions) before the supervisor is called.

## What the supervisor guarantees

- **Typed launch.** Program, argument list, working folder and environment are explicit. Nothing goes through a shell, so file names and arguments are never interpreted.
- **Minimal environment.** Only an allowlist reaches the child: `PATH`, home and temp folders, locale, proxy and certificate settings, and toolchain variables (`CARGO_*`, `RUSTUP_*`, `RUST*`, `DOTNET_*`, `NUGET_*`, Windows system folders). Any variable whose name looks like a secret (`TOKEN`, `SECRET`, `PASSWORD`, `API_KEY`, `AUTH`, …) is dropped even if allowlisted. Callers add what a tool needs explicitly.
- **Owned process tree.** Stopping a process stops everything it started.
- **Bounded output.** stderr is always drained: by default only the last lines are kept, each truncated, with credential-looking values redacted; a caller that wants the whole stream (the task runner) takes it as a pipe and must drain it within its own bounds. Captured stdout has a byte limit; the rest is drained and dropped, so a noisy child can neither fill memory nor block on a full pipe.
- **Nothing blocks the UI.** `kill` and `terminate` only send signals. A monitor thread per process waits, removes leftovers and reaps; a watchdog enforces deadlines and the forced kill after a graceful stop.

```mermaid
sequenceDiagram
  participant O as Owner (e.g. LSP manager)
  participant S as Supervisor
  participant M as Monitor thread
  participant P as Process tree
  O->>S: spawn(spec)
  S->>P: start in its own group / job
  O->>P: protocol shutdown (LSP shutdown/exit)
  O->>S: terminate(grace) or kill
  S->>P: SIGTERM, then SIGKILL to the group
  P-->>M: root exits
  M->>P: kill leftovers in the group
  M->>M: reap root, collect bounded output
  M-->>O: exit report (reason, status, stderr tail)
```

## Platforms

| Platform | Tree ownership | Notes |
|---|---|---|
| Linux, macOS, FreeBSD | New process group per child. The root is observed with `waitid(WNOWAIT)` and stays unreaped until the group has been killed, so its id cannot be reused and no unrelated process is ever signalled. | Graceful stop is `SIGTERM`, then `SIGKILL` after the grace period. |
| Windows | Job object with kill-on-close; closing the job kills every member. | No polite signal: protocol shutdown comes first, then the job is closed after the grace period. A bare program name installed only as a `.cmd` or `.bat` shim (npm's `pyright-langserver`) is found on the absolute `PATH` entries; an `.exe` of the same name wins. |
| OpenBSD and others | Not supported: spawning fails closed. | |

:::warning[What ownership cannot cover]

- A descendant that deliberately leaves the tree (a daemon that starts its own session on Unix, or breaks away from the job on Windows) is not tracked.
- On Windows a child that starts a grandchild in the instant before it is assigned to the job could escape. Closing this gap needs a suspended start (`CREATE_SUSPENDED` then resume, or `PROC_THREAD_ATTRIBUTE_JOB_LIST`), which needs `unsafe` Win32 calls; the repository forbids `unsafe` and no safe wrapper in use offers it. The gap is accepted and recorded.
- If waiting for the root fails, no signal is sent to its group any more: the root may already be gone and its id reused.
- Linux runs every test against the real kernel. macOS and Windows run the full test suites in the extended CI tier, and the real language tools in a manual job ([Phase 2 hardening, task 010](../roadmap/phase-2-hardening.md)); FreeBSD is type-checked only.

:::

## Terminal sessions

Terminals are spawned by `portable-pty`, whose shell leads a new session. `ide_process::session::SessionTree` owns it with the same rule as the supervisor: signals only while the leader is unreaped.

| Platform | Closing | After the shell exits |
|---|---|---|
| Linux | Kill the shell's group | Every process of the session is killed (found in `/proc`, re-checked and signalled through a pidfd), then the shell is reaped |
| macOS, FreeBSD | Kill the shell's group | The shell's group again; other job groups only get the hang-up |
| Windows | Close the kill-on-close job | Close the job |

Input still queued for a program that never reads it is discarded once the session is gone, so no writer thread stays blocked. Starting fails closed if the session cannot be owned, and a later start-up failure kills the shell before returning.

## Environment

Tasks and debug adapters inherit the environment without variables whose names look like secrets (`TOKEN`, `SECRET`, `PASSWORD`, `API_KEY`, `CREDENTIAL`, `AUTH`, `SESSION`, …); language servers get only an allowlist of toolchain and system variables. Variables set explicitly in a task's or server's configuration are passed as given. Terminals inherit everything, because they are the user's own shell.

## Language servers

The [language-service manager](./lazy-loading.md) keys services by workspace root and server id and stops them through the supervisor:

- Idle eviction, trust revocation and workspace switches send `shutdown`/`exit` and kill the tree after the shutdown timeout. A workspace switch does not wait.
- Application exit kills and reaps every remaining tree within a fixed deadline.
- Each start has a generation; events from an older process are ignored.

See [ADR 0012](../adr/0012-process-supervision.md) for the decision and alternatives.
