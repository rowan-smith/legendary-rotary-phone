---
title: Next milestones
---

# Next milestones

Each milestone is a set of [backlog](./backlog.md) tickets; none is a single large change.

:::info[Phase 2 status]

Phase 2 (Rust, C# and Python with tasks, debugging, predictions and AI) is implemented on the development branch and verified on Linux; see the [Phase 2 validation](./phase-2-validation.md) record for what is verified, partial or open. Much of M2–M4 below is covered by it; the remaining items are in the backlog. A [hardening pass](./phase-2-hardening.md) then fixed what a source review and the first macOS and Windows real-tool runs found.

:::

## M1: Stabilise the MVP

Prove the build and app on every platform, close data-safety gaps and remove UI-thread stalls. Tickets: P0 items (CI on all platforms, file watcher, background parsing, editor accessibility node, UI test harness).

## M2: Daily-driver editing

Find/replace, go to line, file operations in the explorer, native dialogs, grapheme-aware movement, completion and hover, a diagnostics list per workspace.

## M3: Platform infrastructure

These are shared services that language modules and extensions build on:

| Stream | Relationship to the architecture |
|---|---|
| Workspace search and indexing | A bounded, cancellable background service in the core; results as decorations and a panel. |
| Git | Read-only status and diff decorations first, through the decoration layers; commands later. |
| Tasks and terminals | Trust-gated execution service in the core; terminals as a UI panel over a PTY. |
| Debugging (DAP) | A sibling of the LSP manager: same lazy lifecycle, trust gating and process accounting. |
| Code-executing extensions | Out-of-process runtime with a versioned protocol, permissions and supervision ([ADR 0005](../adr/0005-extension-execution-model.md)). |

## M4: Intelligence and ecosystem

Additional language modules (TypeScript server, Python, .NET) through the same capability contract, refactoring with previews, AI workflows with reviewable diffs, extension distribution.
