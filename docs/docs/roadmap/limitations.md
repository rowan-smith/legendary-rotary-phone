---
title: Known limitations
---

# Known limitations

## Platform

- Only Linux (X11 under Xvfb, Mesa software rendering) has been run as a window. The real Rust, C# and Python tools are verified on Linux x86_64 only (C# debugging in CI only). macOS and Windows pass the unit and headless UI tests in CI, but the window and the real language tools have not been run there. Wayland is enabled but untested.
- No installers or releases; build from source.

## Editing

- One caret and one selection; no multi-cursor, line operations or bracket-match highlighting. Find highlights only the current match (as the selection), not every match.
- Auto-indent is one level after `(`, `[` or `{`; there is no language-aware indentation or reformatting.
- Columns count Unicode scalar values; caret movement and deletion use grapheme clusters. Right-to-left text, ligatures and complex script shaping are not handled by the egui text layout.
- IME commit events are inserted; the composition preview is not drawn inline.
- The bundled fonts cover Latin, Greek and Cyrillic. CJK characters and emoji are kept and saved correctly but drawn as boxes.
- Tab characters are not expanded to a configurable width; **Tab** inserts four spaces.
- Only UTF-8. Mixed line endings are normalised on save.
- Files over 64 MiB do not open; files over 1 MiB open without syntax highlighting.
- The editor area has an accessible name (`Editor: <file>`) but does not expose its text, so screen readers cannot read it.

## Workspace and files

- No file watcher: external changes are detected when the window regains focus or on save. Saves compare content, so same-size edits are caught at save time.
- Saving replaces the file: hard links are split and ACLs or extended attributes are not copied. See [safe saving](../architecture/lifecycle.md#safe-saving).
- **Save As** never replaces an existing file.
- Renaming is no-clobber only on Linux; elsewhere it checks then renames. No move by drag and drop, no copy, and no trash: **Delete** removes for good after confirmation.
- Find in Files searches files on disk, not unsaved text in open editors. Literal and regular-expression search only; no search index.
- A multi-file change is atomic in memory; saving it is per file and can partly fail (the failures are listed).
- One folder per window; no multi-root workspaces.
- Opening a file from the command line opens its nearest project folder: for a Cargo workspace member that is the member's folder, not the workspace root. Open the workspace folder itself to get workspace-wide tasks.
- The native file picker on Linux needs an XDG desktop portal; without one, type the path.

## Languages

- Semantic features are verified against real rust-analyzer, csharp-ls and Pyright (Linux) and the fake server. Server commands are never run, so code actions that need one are unavailable, and edits that create, rename or delete files are refused.
- Completion uses insert mode only and has no snippet tabstop navigation; range formatting, format on save, code lenses, inlay hints and semantic tokens are not implemented.
- TypeScript has syntax highlighting but no server.
- Parsing runs on the syntax worker (opening a 900 KB file takes about 2 ms on the UI thread; [measured](../performance.md#hardening-spot-check-2026-12-06)) and predictions on their own worker. One parse remains on the UI thread: the AI's symbol context parses documents up to 256 KiB afresh (larger ones share the lines around the caret instead). Its time is not measured separately.

## Tasks and terminal

- Rust, .NET and Python provide tasks. Custom commands get raw output only.
- Rust discovery is static: targets that only `cargo metadata` knows (from build scripts) are missed, and `members` globs other than `*` are not matched. `cargo metadata` is never run.
- Debugging needs a user-installed `lldb-dap`, `netcoredbg` or debugpy. One session at a time; no attach, conditional breakpoints, logpoints or exception filter choice ([debugging](../architecture/debugging.md)). netcoredbg is verified in CI only.
- Predictive debugging covers a small subset per language and stops at the first call, loop or unmodelled operation. Build settings are not read, so Rust overflow and C# overflow outside `checked`/`unchecked` are unknown. For Python and C#, open **Locals** first ([predictive debugging](../architecture/prediction.md)).
- Python interpreters are offered from conventional environment folders and `PATH` only; conda, pyenv and Poetry environments elsewhere are not listed. Project metadata from `setup.py` or a build backend is not read. pytest results need its JUnit report; unittest results come from its verbose output.
- .NET discovery never evaluates MSBuild: conditional or computed properties are shown as unresolved, `global.json` `paths` (SDK 10) is not read, and csharp-ls picks the solution in its root folder itself (several solutions in one folder are not chosen between). `dotnet test` results need the VSTest TRX logger; projects that switch to Microsoft.Testing.Platform get problems and raw output only.
- Task settings last for the session; they are not saved.
- The terminal draws plain text (no colours yet), has no mouse selection, and on macOS and other non-Linux Unix systems background jobs that leave the shell's process group and ignore the hang-up can outlive it ([terminal sessions](../architecture/process-supervision.md#terminal-sessions)).

## Extensions, profiles, AI

- Extensions are declarative only; no code-executing runtime, signing or marketplace.
- Changing profile requires a restart; profiles do not configure keybindings or layout.
- AI: adapters (OpenAI, Anthropic, compatible, local) and the desktop chat, edit proposals and inline suggestions are tested against local HTTP fixtures that follow the providers' documentation, not against the hosted services. Keys come from environment variables only. The model is chosen per purpose in `settings.toml` routes; the panel shows the route but has no model picker. The inline opt-in lasts for the session only. Chat links cover workspace files, not symbols. Edit proposals cannot create folders, rename or delete files.
- AI context: language-server definitions and references are not context sources yet (the enclosing definition comes from the syntax tree; for top-level code, such as a script, the ten lines either side are shared instead); Git changes are unavailable; secret redaction is a heuristic; the agent's tools are built in; language providers contribute no tools yet, and definitions and references work only for files open in the editor. The agent runs one tool at a time and its limits are fixed defaults, not settings. Gemini is not a supported provider kind.

## Engineering

- Headless UI tests (`egui_kittest`) cover the editing, search, review and recovery workflows; rendering is not compared with screenshots.
- Performance numbers come from one cloud VM without a GPU.
- Freed memory is not returned to the OS by glibc after closing large documents.
- The CLA is a draft; no signing workflow exists.
