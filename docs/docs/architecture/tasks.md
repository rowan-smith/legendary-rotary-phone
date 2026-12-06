---
title: Tasks and terminal
---

# Tasks and terminal

Sorite runs build, check, restore, run and test commands as **tasks**, and opens an interactive **terminal** on request. Both run code the workspace controls, so both need [workspace trust](./security.md#workspace-trust). Neither starts on its own: opening a folder runs nothing. Design: [ADR 0018](../adr/0018-tasks-and-terminal.md).

## Where tasks come from

| Source | Command | Output parsing |
|---|---|---|
| Language provider (Rust's Cargo, .NET's `dotnet` and Python's interpreter tasks) | Resolved by the provider when the task starts: program, arguments, folder, environment | The provider's parser: diagnostics and test results |
| Custom command (Tasks panel, **+ Command…**) | A program (a name on `PATH` or a path) and arguments, one per line | None: raw output only |

**Run Build Task** and **Run Test Task** choose the task of the innermost discovered project that contains the active file, so a folder with Rust, C# and Python projects builds the one you are editing; without an active file in a project they use the first configured task.

The user can adjust either kind: extra arguments (provider tasks), the working folder (relative to the workspace) and environment variables. Values marked **secret** are hidden in the editor and never logged, shown or shared. Task settings last for the session.

## Running a task

```mermaid
sequenceDiagram
  participant UI
  participant C as Ide (core)
  participant L as Launch thread
  participant S as Supervisor
  UI->>C: run_task(id)
  C->>C: authorize(workspace execution); queue (bounded)
  C->>C: poll: room to run? authorize again
  C->>L: start
  L->>L: provider resolves; check folder, program, environment
  L->>L: trust revoked or cancelled? stop here
  L->>S: spawn (argv, no shell)
  S-->>L: stdout and stderr pipes
  L->>L: readers fill two byte rings; parser sees each line
  S-->>L: exit report
  L-->>UI: wake: state, problems, tests
```

- **No shell.** The program and each argument are passed to the operating system as they are. `$HOME`, `;`, `|`, quotes and `*` reach the program unchanged.
- **Checks before start:**
  - the folder must exist inside the workspace;
  - a relative program path must stay inside the workspace;
  - a bare name is looked up only in the absolute entries of `PATH` (the task's own `PATH` if it sets one);
  - environment names and values are validated;
  - trust is checked when the task is queued and again just before the process starts.
- **Environment.** The inherited environment minus variables whose names look like secrets ([process supervision](./process-supervision.md)), plus the task's own variables. Build tools need their toolchain variables (`CARGO_HOME`, `DOTNET_ROOT`, …), which the language-server allowlist would drop.
- **Ownership.** Each task runs under the process supervisor, which owns its whole process tree. **Cancel** asks the tree to stop and kills it after 2 s. Revoking trust or opening another folder kills it at once. Quitting kills every task.
- **No build daemons.** Whatever a task leaves in its process group is killed when the task's program exits, so a build process that would outlive it is turned off rather than shared: .NET tasks set `DOTNET_CLI_USE_MSBUILD_SERVER=false` (the MSBuild server is on by default from SDK 11) and `MSBUILDDISABLENODEREUSE=1`. Otherwise a build in one task could connect to another task's server or worker node and fail when that task ends.
- **Results come only from output.** The exit code is shown as such. Diagnostics and test results exist only if the provider's parser read them; a line that looked like a result but could not be read is listed as unreadable. A panic in a parser loses that line's results, not the run.
- **Paths are checked.** A reported file is opened only if it resolves inside the workspace. Others are listed but not navigable.

### Limits

| Limit | Default | When exceeded |
|---|---|---|
| Tasks running at once | 2 | Others wait in the queue |
| Tasks waiting | 8 | New runs are refused with a message |
| Output kept per stream (stdout, stderr) | 1 MiB, newest | Older bytes are dropped; the view starts with "[… N earlier bytes were dropped …]" |
| Output drawn in the panel | 200 KiB | The panel shows the end |
| Line length given to the parser | 8 KiB | The rest of the line is cut |
| Diagnostics and test results per run | 2,000 | Counted as "not kept" |
| Finished runs kept | 20 | Oldest dropped |
| Environment variables per task | 64 | Refused when saving |

### Toolchain check

Before a provider task is queued, `Ide::toolchain_status` asks the language's toolchain provider whether the tool is there (using the task's own `PATH` if it sets one). When it is missing, or `global.json` asks for an SDK that is not installed, the task is refused with setup guidance and nothing runs. The Tasks panel shows the same line for the selected task.

### Build artifacts

A provider's parser can report executables the tool built (Cargo's `compiler-artifact` messages, MSBuild's `Name -> path` lines). Each run keeps up to 100, newest last. `Ide::debug_launch_plan(run, target, args)` turns one into a debugger launch plan through the language's debug provider. The path is always the tool's own report; Sorite never guesses where a build put its output.

### For AI

`Ide::task_result_snapshot` gives the AI host a read-only summary of a run: the task, its source (provider or custom command), the workspace, the result, problems, failed tests and the last 4 KiB of each stream with secret-looking text redacted. Arguments and environment values are never included. It is requested through the AI host like any other context, so the sharing permission applies.

The AI host can also ask for the project graph (`ContextRequest::Projects`): each discovered project with its targets, including test targets, and its tasks. It holds names and relative paths only, never file contents.

## Terminal

**Run → New Terminal** (Ctrl+Shift+`) opens your shell (`$SHELL`, else `/bin/sh`; `%ComSpec%` on Windows) in the workspace folder, in a real pseudo-terminal: Unix PTYs or Windows ConPTY through `portable-pty`, decoded by the `vt100` terminal emulator.

- Needs workspace trust; refused in restricted folders. At most 4 at once.
- The shell inherits your whole environment, secrets included, as in any terminal: it is a surface you authorise by opening it. Tasks, language servers and debug adapters, by contrast, get a filtered environment (see [process supervision](./process-supervision.md)). The AI cannot type into a terminal.
- Keys are sent the way xterm sends them. While the terminal has focus, plain Ctrl+letter shortcuts (Ctrl+C, Ctrl+R, Ctrl+P, …) go to the shell; shortcuts with Shift or Alt, function keys and Ctrl+digit still reach Sorite. **Ctrl+1** returns to the editor.
- Scrollback keeps 5,000 lines. One input (such as a paste) can be at most 64 KiB, and at most 64 inputs wait while the program is not reading.
- The shell leads its own session, which the terminal owns (see [terminal sessions](./process-supervision.md#terminal-sessions)). Closing a terminal, revoking trust, opening another folder or quitting kills the shell's process group at once. When the shell has exited, for any reason including `exit`, whatever is left of its session is removed before the shell is reaped.

:::warning[Background jobs]

On Linux this includes background and `nohup` jobs, even ones that ignore the hang-up. On macOS and the BSDs only the shell's own group is killed; other jobs get the hang-up and one that ignores it can outlive the terminal. On Windows the shell is placed in a kill-on-close job object. Anything that starts its own session or leaves the job (a daemon) escapes on every platform.

:::

If the system cannot provide a pseudo-terminal, the panel says so instead of opening a fake one.
