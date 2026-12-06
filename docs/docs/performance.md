---
title: Performance baseline
---

# Performance baseline

These are the first measured numbers for the MVP. They are a baseline for regressions, not a benchmark against other editors. Methods are in [benchmarking](./development/benchmarking.md).

:::warning[Read the environment before the numbers]

All measurements ran on a 4-vCPU cloud VM with **no GPU**: the window was rendered by Mesa's software rasterizer (llvmpipe) under Xvfb. Software rendering adds memory and CPU that a GPU driver would not, and frame *presentation* latency was not measured. Results on desktop hardware will differ and still need to be collected.

:::

## Environment

| | |
|---|---|
| Date | 2026-12-05, commit on branch `claude/lucid-mendel-mgi96w` |
| CPU / RAM | Intel Xeon @ 2.30 GHz, 4 vCPUs / 16 GiB |
| OS | Ubuntu 24.04, Linux 6.18 (VM) |
| Display | Xvfb 1440×900×24, Mesa llvmpipe (OpenGL, software) |
| Build | `--release` (thin LTO, `codegen-units = 1`), Rust 1.97.0 |
| Language servers | none unless stated; rust-analyzer 1.97.0 where stated |

## Targets and status

| Provisional target | Measured | Status |
|---|---|---|
| Warm startup to a usable window < 1 s | 99 ms median to first presented frame (n = 10); 198 ms on the first run after dropping the page cache | Met in this environment |
| Idle memory before language servers < 150–200 MiB | 123 MiB RSS / 117 MiB PSS, one process, one file open | Met here (includes software renderer) |
| Typing within a 60 Hz frame (16.7 ms) | Frame CPU p95 ≤ 10.3 ms, max ≤ 13.3 ms on files up to 900 KB | Met for CPU time; presentation not measured |
| No language servers at launch | 0 server processes after opening a folder and files in an untrusted folder | Met (also covered by tests) |
| No unbounded background work | No indexing exists; parsing is incremental on one worker with bounded mailboxes; file work uses a bounded pool; idle window draws 0 frames | Met |

## Desktop application

**Startup** (`--perf-startup`, `demo/src/main.rs`, restricted folder, n = 10):

| Metric | First run (cold cache) | Warm median | Warm min |
|---|---|---|---|
| UI built | 159 ms | 71 ms | 67 ms |
| First frame presented | 198 ms | 99 ms | 93 ms |

**Idle**: after startup animations finish (~0.4 s) the window draws **no frames** until something happens, so idle CPU is zero (verified with `AXIOM_DEBUG_REPAINT`).

**Memory** (`--perf-idle-memory`, one Rust file open):

| Scenario | Processes | RSS | PSS |
|---|---|---|---|
| Restricted folder, 5 s idle | axiom | 123 MiB | 117 MiB |
| Trusted folder, 30 s idle | axiom | 123 MiB | 117 MiB |
| | rust-analyzer | 577 MiB | 566 MiB |
| | rust-analyzer proc-macro server | 26 MiB | 15 MiB |
| | **total** | **726 MiB** | **699 MiB** |

rust-analyzer dominates as soon as semantic features are on, even for a ten-line crate (it loads the standard library). This is why servers start lazily, only in trusted folders, and stop after an idle grace period, and why the status bar shows the whole process tree.

**Typing** (`--perf-typing 300`, one keystroke per frame at the start of the file, i.e. while the code is invalid; three runs each):

| File | Frame CPU median | p95 | max |
|---|---|---|---|
| 100 KB Rust (4 118 lines) | 1.8–2.2 ms | 8.3–8.7 ms | 9.2–11.2 ms |
| 900 KB Rust (36 709 lines) | 5.3–7.4 ms | 8.9–10.3 ms | 10.7–13.3 ms |
| 100 KB Rust, *before* the 6 ms keystroke parse budget | 2.9–3.1 ms | 21.8–24.6 ms | 28.9–42.1 ms |

The last row is why the [keystroke parse budget](./architecture/lazy-loading.md#syntax-analysis-limits) exists: Tree-sitter error recovery occasionally took over 20 ms.

## Core (`axiom-perf`, n = 30)

| Scenario | Median | p95 | Max |
|---|---|---|---|
| Create session + open workspace (500-file sample) | 0.17 ms | 0.44 ms | 0.60 ms |
| Open 2 KB Rust file | 0.28 ms | 0.37 ms | 0.47 ms |
| Open 100 KB Rust / TypeScript file | 13.6 / 12.0 ms | 14.8 / 12.5 ms | 19.0 / 12.6 ms |
| Open 900 KB Rust file (full parse) | 113 ms | 146 ms | 151 ms |
| Open 2 MB file (over syntax limit, plain) | 2.6 ms | 2.7 ms | 7.8 ms |
| Open 1 MB plain text | 1.3 ms | 1.3 ms | 1.5 ms |
| Keystroke in 100 KB Rust (n = 500) | 0.21 ms | 0.23 ms | 0.54 ms |
| Keystroke in 900 KB Rust (n = 500) | 3.5 ms | 3.7 ms | 6.7 ms |
| Keystroke in 2 MB file (no syntax) | 0.002 ms | 0.002 ms | 0.05 ms |
| Spans + decorations for 60 visible lines, alternating documents (n = 210) | 0.20 ms | 0.30 ms | 0.34 ms |
| Fake language server: open document → running (n = 10) | 1.7 ms | 2.1 ms | 2.1 ms |
| rust-analyzer: open document → initialised (n = 1) | 35 ms | — | — |

Almost all of the keystroke cost is the incremental Tree-sitter reparse (0.19 of 0.21 ms at 100 KB; 3.3 of 3.5 ms at 900 KB).

**Memory of the benchmark process** (no UI, no renderer):

| Point | RSS | PSS |
|---|---|---|
| Before creating a session | 5.6 MiB | 4.2 MiB |
| Workspace open, no documents | 7.0 MiB | 5.7 MiB |
| + small/medium files and 1 MB text (fresh) | 19.3 MiB | 18.0 MiB |
| + one 900 KB Rust file with syntax tree | 56.1 MiB | 54.7 MiB |
| + one 2 MB file without syntax | 62.0 MiB | 60.7 MiB |
| after closing them | 56.2 MiB | 54.8 MiB |

A syntax tree costs roughly 40 bytes per source byte, which set the 1 MiB syntax limit. Closing documents frees memory to the allocator, but glibc keeps the pages, so RSS does not fall.

## Polyglot (Phase 2)

Measured on 2026-12-06 with `axiom-perf --polyglot fixtures/polyglot --iterations 20` (release build) on the same kind of VM as above, plus the desktop hooks under Xvfb. These numbers are advisory: nothing in CI or release compares against them.

**Workload and scope.** The committed polyglot fixture: a two-crate Cargo workspace, a three-project .NET solution, a src-layout Python package. Each language is measured alone in a fresh copy (open one file, wait for its server, type during activation, let it settle for 15 s, let it stop after a 2 s idle grace, reopen), then all three together. Memory is the whole process tree (Sorite plus every server it owns), RSS and PSS from `/proc`. Activation is "open file to server running", which is the handshake, not indexing finished. Single-sample rows were measured once per run; two full runs agreed within the spread noted.

**Tools.** rust-analyzer 1.97.0, csharp-ls 0.28.0 on .NET SDK 10.0.115, Pyright 1.1.414 on Python 3.13, lldb-dap 18.1.3, debugpy 1.8.22. netcoredbg could not be installed, so the C# debugger is not measured.

| Scenario | n | Median | p95 / max |
|---|---|---|---|
| Open the folder and discover all projects | 5 | 2.6 ms | 3.2 ms |
| Rust: open to server running | 1 | 1.6 s | — |
| C#: open to server running | 1 | 2.2 s (5.8 s in the first run, cold NuGet and SDK caches) | — |
| Python: open to server running | 1 | 0.24 s | — |
| Keystroke handled while a server starts (Rust / C# / Python) | 99 / 134 / 15 | 0.028 / 0.033 / 0.026 ms | 0.38 / 0.18 / 0.04 ms max |
| Idle shutdown after the 2 s grace (each language) | 1 | 2.03–2.14 s | — |
| Reactivation, open to running (Rust / C# / Python) | 1 | 41 ms / 0.76 s / 0.22 s | — |
| Debugger step over, stop to stop (lldb-dap / debugpy) | 6 | 5.7 ms / 179 ms | 8.9 / 183 ms |
| Prediction, stop to shown (lldb-dap / debugpy) | 7 | 8.0 ms / 223 ms | 30 / 228 ms |
| AI: prepare selection context | 20 | 0.075 ms | 0.10 ms |
| AI: send to first chunk, loopback server | 20 | 1.3 ms | 1.4 ms |
| AI: 200-chunk answer, send to done, loopback | 20 | 4.9 ms | 6.1 ms |
| Keystroke handled while an answer streams | 103 | 0.043 ms | 0.081 ms max |
| AI cancel to terminal event | 10 | 0.082 ms | 0.089 ms |

The debugger rows are mostly the adapters' own time: debugpy answers a step in about 180 ms, and the prediction waits for the stop's stack and variables before Sorite's interpreter runs (well under 1 ms of the total). AI rows use a local server that answers at once, so they are Sorite's overhead only, without network or inference.

**Memory (process tree, settled):**

| State | Processes | RSS | PSS |
|---|---|---|---|
| Folder open, projects discovered, no server | 1 | 8.2 MiB | 6.6 MiB |
| Rust file open, rust-analyzer settled | 3 | 617 MiB | 594 MiB |
| C# file open, csharp-ls settled | 2 | 266 MiB | 258 MiB |
| Python file open, Pyright settled | 3 | 125 MiB | 119 MiB |
| After idle shutdown (Rust / C# / Python) | 1 | 12 / 21 / 14 MiB | 10 / 19 / 12 MiB |
| All three open | 6 | 1001 MiB | 966 MiB |
| All three, AI used, then idle | 6 | 1003 MiB | 968 MiB |

Language servers are 97 % of the mixed footprint; the AI service adds under 2 MiB. Nothing starts before a file of that language is opened in a trusted folder, and an idle server's memory is returned when it stops.

**Desktop startup and idle against the Phase 2 baseline** (`--perf-startup` and `--perf-idle-memory 10` on `rust/calc/src/lib.rs` of an untrusted copy of the fixture, fresh settings folder, Xvfb with llvmpipe; one cold run after dropping the page cache, then 10 warm runs; both release builds made in the same session):

| Build | Cold: UI built / first frame | Warm median: UI built / first frame (max) | Warm PSS | Idle after 10 s (PSS) |
|---|---|---|---|---|
| Baseline `b9d76b89` | 219 / 298 ms | 91 / 124 ms (133 ms) | 118 MiB | 118 MiB, 1 process |
| Phase 2 (this branch) | 334 / 420 ms | 66 / 103 ms (120 ms) | 121 MiB | 121 MiB, 1 process |

Warm startup is about 20 ms faster than the baseline and uses about 3 MiB more. The cold run is a single sample and slower (the binary grew from 94 MiB to 125 MiB); it should be repeated on real hardware before reading anything into it. Neither build starts a server or adapter in an untrusted folder.

## Findings turned into tickets

- Opening a file near the syntax limit blocked the UI for about 0.1 s (initial parse on the UI thread). Phase 2 task 005 moved reading and parsing to the background and syntax workers; re-measured in the [hardening spot check](#hardening-spot-check-2026-12-06) (2.3 ms on the UI thread to open 900 KB).
- Files over 1 MiB lose highlighting; background or viewport-limited parsing would lift the limit.
- Memory freed after closing documents is not returned to the OS.
- No measurements yet on macOS, Windows or real GPUs.

See the [backlog](./roadmap/backlog.md).

## Release assessments

Performance budgets are engineering targets, not automated acceptance thresholds. Prepare a human-reviewed assessment before release. Benchmark results and benchmark job status must not block merges, CI, deployments or releases. See the [testing and CI strategy](./testing/ci-strategy.md).

## Hardening spot check (2026-12-06)

Re-measured after the Phase 2 hardening changes (task 009) in the same kind of container, release build, Xvfb with llvmpipe. Advisory only; nothing in CI or release compares against these numbers. macOS and Windows were not measured.

| Measurement | n | Result |
|---|---|---|
| Desktop first frame presented, first run / warm runs | 1 / 5 | 463.5 ms / 89.5–114.3 ms |
| Desktop UI built, warm runs | 5 | 58–80 ms |
| Desktop idle with one file open, RSS | 4 | 122–127 MiB; frames stop after start-up (same count after 2 s and 8 s idle) |
| `axiom-perf`: agent `list_files` / no-match `search_text` (median) | 30 | 0.96 ms / 22.6 ms |
| `axiom-perf`: open 900 KB Rust file, keystroke reparse (median) | 30 | 2.3 ms / 5.7 ms |
| `axiom-perf`: fake language server, open to running (median) | 30 | 3.7 ms |
| Core RSS: sample files open / after agent listing and search | 1 | 22.8 MiB / about 70 MiB (one-time, not growing over 3–90 iterations) |
| Release binaries: `axiom` / `axiom-perf` | — | 131.5 MB / 60.9 MB (with debug info) |

The 900 KB open is now measured to the document being usable; its full parse runs on the syntax worker, so it is not comparable with the 113 ms row above. The first-run startup was not preceded by dropping the page cache, so it is a first run in this container, not a controlled cold start.

