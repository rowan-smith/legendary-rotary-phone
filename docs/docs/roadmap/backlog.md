---
title: Proposed backlog
---

# Proposed backlog

Prioritised, independently mergeable tickets derived from the MVP's [limitations](./limitations.md) and [measurements](../performance.md). They have **not** been filed as GitHub issues yet; each section is written so it can be copied into the matching issue template.

| Priority | Meaning |
|---|---|
| P0 | Stabilises the MVP or protects data |
| P1 | Core development for daily use |
| P2 | Platform capabilities |
| P3 | Advanced intelligence and ecosystem |

## P0

### P0-1 Verify CI on Linux, macOS and Windows

- **Outcome:** every pull request proves the workspace builds, lints and tests on all three platforms.
- **Scope:** fix any platform-specific failures from the first CI runs; add a smoke launch (`--perf-startup` under Xvfb) on Linux.
- **Acceptance:** all jobs green on `main`; failures block merges.
- **Components:** `.github/workflows`, all crates. **Depends on:** none.
- **Tests:** existing suites. **Excludes:** packaging, signing.

### P0-2 File watcher for open documents and the explorer

- **Outcome:** external changes are noticed immediately, and same-size edits are not missed.
- **Scope:** watch open files and expanded directories (e.g. the `notify` crate) behind a bounded, debounced channel; keep focus-based checking as fallback; add a content hash for clean files under 1 MiB.
- **Acceptance:** an external write shows the reload or conflict state within 1 s without user action; explorer updates new or deleted files in expanded directories.
- **Components:** `ide-core` documents and workspace, desktop. **Depends on:** none.
- **Tests:** temp-dir tests for modify, delete, rename and same-size write. **Perf/Security:** bound watched paths; never follow symlinks out of the workspace. **Excludes:** watching the whole tree recursively.

### P0-3 Background syntax parsing

- **Outcome:** opening and editing files near the syntax limit never blocks the UI, and the 1 MiB limit can be raised.
- **Scope:** move initial parses and over-budget reparses to a worker with snapshot (rope clone) + revision; apply results only if the revision still matches; cancel stale work.
- **Acceptance:** opening a 900 KB Rust file draws its first frame in < 50 ms; typing p95 unchanged or better; memory per document unchanged.
- **Components:** `ide-languages::syntax`, `ide-core` session. **Depends on:** none.
- **Tests:** stale-result rejection, cancellation; benchmark before and after. **Excludes:** viewport-only parsing (separate ticket).

### P0-4 Accessible editor surface

- **Outcome:** screen readers can read and navigate the editor text.
- **Scope:** expose the visible text, caret and selection through AccessKit from the custom editor widget.
- **Acceptance:** Orca (Linux) and NVDA/VoiceOver read the current line and announce caret moves.
- **Components:** `apps/desktop/src/editor.rs`. **Tests:** manual protocol documented. **Excludes:** full accessibility audit.

### P0-5 UI test harness

- **Outcome:** regressions in tabs, dialogs and the editor widget are caught automatically.
- **Scope:** drive the app with `egui_kittest` (or equivalent) for open, edit, save, close-with-unsaved and theme switch.
- **Acceptance:** tests run headless in CI in under a minute.
- **Components:** `apps/desktop`. **Excludes:** pixel-perfect screenshot comparison.

## P1

### P1-1 Find and replace in the current document

- **Outcome:** Ctrl+F/Ctrl+H with case, whole-word and regex options; matches as a decoration layer.
- **Acceptance:** works on a 64 MiB file without freezing (search off the UI thread beyond 1 MiB); replace-all is one undo step.
- **Components:** `ide-text` (search), `ide-core` (decoration layer), desktop. **Security:** linear-time regex only.

### P1-2 Completion and hover from language servers

- **Outcome:** completion popup and hover tooltip in trusted folders.
- **Scope:** request on trigger characters and explicit shortcut; cancel outdated requests; render markdown as plain text first.
- **Acceptance:** fake-server tests for cancellation and stale results; manual check with rust-analyzer.
- **Components:** `ide-languages::lsp`, `ide-core`, desktop. **Excludes:** snippets, resolve, signature help.

### P1-3 Explorer file operations and native dialogs

- **Outcome:** create, rename and delete files and folders; native folder picker.
- **Scope:** operations through the core with confirmation for delete; `rfd` (or portal) for dialogs with the typed-path dialog as fallback.
- **Acceptance:** open documents follow renames; deleting a file with unsaved edits asks first.
- **Security:** never act outside the workspace root without confirmation.

### P1-4 Grapheme-aware caret movement and deletion

- **Outcome:** one keypress moves over an emoji, flag or combining sequence.
- **Scope:** grapheme segmentation in `ide-text` movement and backspace; columns stay scalar-based in LSP conversions.
- **Tests:** ZWJ sequences, flags, combining marks.

### P1-5 Workspace diagnostics panel and status

- **Outcome:** problems from all files the server reports, not only open ones; next/previous problem navigation.
- **Components:** `ide-core` diagnostic store, desktop. **Perf:** bounded store per workspace.

### P1-6 TypeScript language server

- **Outcome:** diagnostics and go-to-definition for TypeScript via a configurable server (e.g. typescript-language-server).
- **Scope:** registry entry, profile defaults, documentation; no new client code expected.
- **Acceptance:** works when installed; clear message when not.

## P2

### P2-1 Out-of-process extension runtime (design and prototype)

- **Outcome:** an RFC and prototype for code-executing extensions per [ADR 0005](../adr/0005-extension-execution-model.md): versioned JSON-RPC protocol, permissions in the manifest, user approval, supervision, resource limits.
- **Acceptance:** one example extension providing a command and a decoration provider runs out of process; killing it does not affect the IDE.
- **Security:** documented as not sandboxed until OS sandboxing lands.

### P2-2 Workspace search

- **Outcome:** search across files with include/exclude globs, streamed results, cancellation.
- **Perf:** bounded threads and memory; respects exclusions and `.gitignore`.

### P2-3 Read-only Git status

- **Outcome:** explorer and gutter markers for modified, added and deleted lines.
- **Scope:** decoration layer fed by a background Git reader (`gix` or the `git` CLI after a trust check).

### P2-4 Packaging and third-party notices

- **Outcome:** downloadable builds for Linux, macOS and Windows including licence notices (fonts: OFL/UFL).
- **Excludes:** auto-update.

## P3

### P3-1 Agentic AI changes with reviewable diffs

- **Outcome:** AI proposes edits shown as a diff and applied as an undoable transaction only after approval.
- **Depends on:** P1-2 patterns for cancellation; trust and permission model for workspace context.

### P3-2 Additional language modules (.NET, Python)

- **Outcome:** grammars and servers added through the same capability contract and profiles.

## After Phase 2

Phase 2 delivered P1-2, P1-5, P2-2, P3-1 and P3-2 on the development branch (see [Phase 2 validation](./phase-2-validation.md)). Follow-ups it found:

### P1-7 Real language tools on macOS and Windows

- **Outcome:** the polyglot acceptance tests (`cargo test -p axiom-desktop acceptance -- --ignored`) run in CI on macOS and Windows runners with the real servers, build tools and adapters.
- **Status:** the core real-tool tests pass on macOS and Windows in a manual CI job ([hardening task 010](./phase-2-hardening.md#010--real-platform-and-net-sdk-validation)); the desktop acceptance tests still run on Linux only.

### P1-8 Fonts for CJK and emoji

- **Outcome:** CJK and emoji are drawn instead of boxes, with a bundled or system fallback font whose licence fits AGPL and commercial relicensing.

### P1-9 Open a Cargo workspace member at the workspace root

- **Outcome:** opening `member/src/main.rs` from the command line opens the Cargo workspace root when the member belongs to one.

### P2-5 Language-server context for AI

- **Outcome:** Explain Symbol and the agent share the symbol's definition from the language server, not only the enclosing syntax node or nearby lines.

## After the hardening pass

Follow-ups recorded by the [Phase 2 hardening](./phase-2-hardening.md) pass:

### P1-10 Asynchronous AI host reads and review preview

- **Outcome:** AI context preparation, the agent's `read_range`, the transaction preview of closed files and the recovery listing run on background workers, with the same bounds.
- **Why:** they are bounded but still block the UI thread on a slow disk or network share.

### P1-11 Desktop validation on real macOS and Windows machines

- **Outcome:** native launch, editing, IME, fonts and screen readers checked on real hardware; a software-rendering fallback where OpenGL 2 is missing (Windows CI runners have none).

### P1-12 Terminal sessions on macOS and live revocation across windows

- **Outcome:** terminal background jobs that leave the shell's group are removed on macOS; revoking trust in one window stops services in other windows on the same folder at once.

### P2-6 Migrate internal identifiers to Sorite

- **Outcome:** config directory, environment variables and ids renamed with the migration in [Names and identifiers](../development/naming.md), if and when the name is final.

