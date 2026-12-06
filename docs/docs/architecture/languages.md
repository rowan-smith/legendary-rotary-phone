---
title: Language capabilities
---

# Language capabilities

Every language goes through the same contract, whether built in or contributed by an extension. Nothing in the editor is specific to Rust or TypeScript.

## Identification

The `LanguageRegistry` maps exact file names and extensions to a `LanguageDefinition`:

| Field | Meaning |
|---|---|
| `id`, `name` | e.g. `rust`, "Rust" |
| `extensions`, `file_names` | e.g. `rs`; `Cargo.lock` |
| `grammar` | Built-in Tree-sitter grammar, if any |
| `server` | Language server command, if any (from the semantic provider) |
| `providers` | Provider ids by role, from the contributing manifest |
| `source` | Built-in or the contributing extension |

Detection looks only at the path, never at contents, and falls back to plain text. Registrations that would steal an existing extension or id are rejected, so an extension cannot silently take over `.rs`.

Built in: TypeScript (`ts`, `mts`, `cts`), TypeScript JSX (`tsx`), JavaScript (`js`, `mjs`, `cjs`, `jsx`) and plain text. Rust (`rs`), C# (`cs`, `csx`, plus `.sln`, `.slnx`, `.csproj`, `.props` and `.targets` as plain text) and Python (`py`, `pyi`, `pyw`) are bundled extensions, so each can be turned off on its own.

## Providers

Language-specific behaviour lives in **providers**: trusted code compiled into the IDE, named by qualified id and chosen by a language's manifest ([ADR 0015](../adr/0015-language-provider-contracts.md)). Each provider answers one role through a small UI-free interface in `ide_languages::provider`.

| Role | Interface | Bundled providers |
|---|---|---|
| Project | Bounded workspace snapshot → `ProjectDescriptor` (id, root, language, targets) | `axiom.rust/project` (Cargo workspaces, see [Rust](#rust)), `axiom.csharp/project` (solutions, see [C#](#c-and-net)), `axiom.python/project` (packages and tests, see [Python](#python)) |
| Toolchain | → `ToolchainStatus`: found (path, version) or missing (setup guidance); optionally candidates the user can choose from, validation of a choice, and language-server settings for it | `cargo` (with the `rust-toolchain` selection), `dotnet` (with the SDK `global.json` selects), `axiom.python/toolchain` (the interpreter chosen per project), without running them |
| Semantic | → `SemanticConfig` (server, capabilities) | `axiom.rust/rust-analyzer`, `axiom.csharp/csharp-ls`, `axiom.python/pyright` |
| Tasks | Project → `TaskDescriptor` (action: build, check, restore, run, test) → `TaskPlan`: typed `Invocation` (program, args, cwd, env) and an `OutputParser` ([tasks](./tasks.md)) | `axiom.rust/cargo`, `axiom.csharp/dotnet`, `axiom.python/tasks` |
| Debug | `DebugConfig` → `LaunchPlan` (adapter invocation, `adapterID`, the adapter's own launch arguments) | `axiom.rust/lldb-dap`, `axiom.csharp/netcoredbg`, `axiom.python/debugpy` ([debugging](./debugging.md)) |
| Prediction | Stop (source, paused line, typed locals, limits) → `PredictResult` (values, conditions, unreachable branches, return or failure, or where and why it stops); validates the debugger's values per adapter | `axiom.rust/predict`, `axiom.csharp/predict`, `axiom.python/predict` ([predictive debugging](./prediction.md)) |
| AI context | id reserved | none yet (tasks 008/019) |

Rules every provider follows:

- **No project code runs.** Discovery reads file names and small manifest files (`Cargo.toml`, `pyproject.toml`, at most 256 KiB). `setup.py` is recognised by name and never executed.
- **Bounded and cancellable.** The workspace snapshot defaults to 4 levels and 20,000 entries, skips build and dependency folders, lists links without following them, and reports when it was truncated. Every call takes a `CancelToken`.
- **Isolated.** An error or panic in one provider is reported for that provider; others still report.
- **Explicit absence.** A role a provider does not offer returns `Unsupported`, which callers show as "not available", not as a failure.
- **Lazy.** `Ide::request_projects` starts discovery on a background worker; opening a workspace does not. Discovery never starts a language service. Changing which languages are enabled re-runs it.

`PATH` lookups ignore relative entries, so a program inside the workspace is never picked up by accident.

Each document's language server is rooted at the deepest discovered project of its language that contains it, else at the workspace root. Documents of one project share one server ([ADR 0019](../adr/0019-rust-vertical-slice.md)).

When a file is opened from the command line, the folder to open is the nearest ancestor (at most 8 levels) with a marker from an active project provider or a generic marker (`.git`, `package.json`, `tsconfig.json`, `go.mod`).

## Rust

Rust is the first complete slice. You install the tools; Sorite finds them on `PATH` and never downloads anything.

| Feature | How | Needs |
|---|---|---|
| Projects | Static read of `Cargo.toml` files: one project per Cargo workspace, with library, binary, test and example targets per package | Nothing (works before trust) |
| Toolchain | `cargo` on `PATH`; the channel from `rust-toolchain.toml` or `rust-toolchain` is shown, and a missing one gets `rustup toolchain install <channel>` guidance | — |
| Tasks | `cargo build`, `check`, `test`, `fetch` for the workspace; build and test per package; run per binary; test per integration test. Compiler errors, artifacts and test outcomes are parsed from Cargo's JSON and libtest's output | Trust, `cargo` |
| Semantic | rust-analyzer: completion, hover, signature help, diagnostics, definition, references, rename, formatting, code actions ([LSP](./lsp.md)) | Trust, `rust-analyzer` |
| Debug | Debugging an executable a Cargo task reported building, with `lldb-dap` (LLVM 18 or newer; `lldb-vscode` before that) | Trust, `lldb-dap` ([debugging](./debugging.md)) |

Set up: install Rust with [rustup](https://rustup.rs), then `rustup component add rust-analyzer`. Through rustup, rust-analyzer follows the project's toolchain selection, so add the component to the toolchain the project pins; otherwise the server stops with rustup's message in the status bar. Cargo tasks set `RUSTUP_AUTO_INSTALL=0`, so a project that selects a toolchain you do not have fails with a message instead of starting a download.

:::info Tested versions
Cargo, rustc and rust-analyzer 1.97.0 (July 2026), on Linux. CI installs the toolchain pinned in `rust-toolchain.toml` plus rust-analyzer for the real-toolchain tests.
:::

## C# and .NET

Modern, cross-platform C# on the .NET SDK. .NET Framework, Unity, MAUI, advanced Razor and F# are out of scope.

| Feature | How | Needs |
|---|---|---|
| Syntax | Tree-sitter C# grammar (`tree-sitter-c-sharp` 0.24, MIT) | Nothing |
| Projects | Static read of `.sln` (text) and `.slnx`, `.csproj` (XML, DTDs refused): one project per folder with solutions, its C# projects as targets with kind (executable, library, test), target frameworks and project references. Project files no solution lists get their own folder's project | Nothing (works before trust) |
| Toolchain | `dotnet` on `PATH`; installed SDKs listed from the `sdk` folder beside it (what `dotnet --list-sdks` prints, without running it); the nearest `global.json` and its `rollForward` policy pick one; a project targeting a newer `netX.Y` than the picked SDK is reported | — |
| Tasks | `dotnet build`, `test`, `restore` for the solution; build per project; `run` per executable; `test` per test project; one task per target framework when a project has several. MSBuild diagnostics, built assemblies (`Name -> path`) and TRX test results are parsed | Trust, the SDK |
| Semantic | [csharp-ls](https://github.com/razzmatazz/csharp-language-server) (MIT, Roslyn-based): completion, hover, diagnostics, definition and the rest of the [LSP features](./lsp.md) | Trust, `csharp-ls` |
| Debug | Debugging an assembly a build reported, with [netcoredbg](https://github.com/Samsung/netcoredbg) (MIT) | Trust, `netcoredbg` ([debugging](./debugging.md)) |

Set up: install the [.NET SDK](https://dotnet.microsoft.com/download), then `dotnet tool install --global csharp-ls` and put `~/.dotnet/tools` on `PATH`. Opening a folder never restores packages. `build`, `run` and `test` restore implicitly, as `dotnet` does; `restore` is also its own task. Tasks turn off .NET telemetry and the banner.

MSBuild is never evaluated. A property set under a `Condition`, built from another property, or possibly changed by `Directory.Build.props` is listed as **unresolved** on its target instead of being guessed. Choose a configuration such as Release by adding `-c Release` to a task's extra arguments; adjustments survive rediscovery.

:::info Tested versions
.NET SDK 10.0.115 (Ubuntu package) and csharp-ls 0.28.0, on Linux. csharp-ls 0.29.0 could not be installed with that SDK ("DotnetToolSettings.xml was not found"). CI installs .NET 10 and csharp-ls 0.28.0 for the real-toolchain tests.
:::

## Python

Python 3 projects with `pyproject.toml`, `setup.py` or `setup.cfg`. Nothing runs when a folder opens: Sorite does not run the interpreter, create environments or install packages.

| Feature | How | Needs |
|---|---|---|
| Syntax | Tree-sitter Python grammar (`tree-sitter-python` 0.25, MIT) for `.py`, `.pyi` and `.pyw` | Nothing |
| Projects | Static read: the distribution from `[project]` (name, `requires-python`), import packages (flat or `src` layout), runnable packages (`__main__.py`) and a `tests` or `test` folder. Dynamic metadata, `setup.py` and `setup.cfg` are shown as unresolved | Nothing (works before trust) |
| Interpreter | Chosen per project in the Tasks panel (**Use:**). Offered: `.venv`, `venv` and `env` in the project and up to two parent folders, and `python3`/`python` on `PATH`. A broken environment (its base interpreter is gone) is shown and cannot be chosen. Without a choice, `PATH` is used | — |
| Tasks | `python -m <package>` per runnable package, `pytest` (results from its JUnit report) and `unittest discover` (results from its verbose output) for the tests folder, all with the chosen interpreter. Tracebacks become problems | Trust, the interpreter; pytest installed in it for the pytest task |
| Semantic | [Pyright](https://github.com/microsoft/pyright) (MIT): completion, hover, diagnostics, definition and the rest of the [LSP features](./lsp.md), with the chosen interpreter's packages | Trust, `pyright-langserver` (Node.js) |
| Debug | Debugging a `.py` file with debugpy's adapter, run by the chosen interpreter. A module inside a `src`-layout package gets `src` on `PYTHONPATH`, as tasks do, so it can import its package | Trust, `debugpy` in the environment ([debugging](./debugging.md)) |

Set up: install Python 3, create an environment yourself (`python3 -m venv .venv`, then install what the project needs), and install Pyright (`npm install --global pyright` or `pipx install pyright`). Open the Tasks panel, pick a Python task and choose the environment under **Use:**. Changing it restarts only the Python server of that project; other servers keep running.

The choice is saved in your configuration folder (`toolchains.toml`), per folder and project, never in the workspace. Tasks set `PYTHONDONTWRITEBYTECODE` and turn off pytest's cache, so running tests leaves no files in the project; the `src` folder is put on `PYTHONPATH` for the `src` layout.

Python is dynamic: Pyright cannot see attributes created at run time, and imports that depend on `sys.path` changes or editable installs it does not know about can show as unresolved.

:::info Tested versions
Python 3.13 (with `venv` and pytest 9.1.1) and Pyright 1.1.414 on Node.js 22, on Linux. CI installs Python 3.13, pytest 9.1.1 and Pyright 1.1.414 for the real-toolchain tests.
:::

## The capability contract

```rust
enum Capability { SyntaxHighlighting, Diagnostics, Completion, Hover, Definition,
                  References, Rename, Formatting, CodeActions }
enum ProviderKind { Syntax, Semantic }
```

`DocumentCapabilities` lists what a document can do right now, split by provider kind. Syntax providers are in process and fast; semantic providers are language servers, gated by trust and profile. When both offer a capability, the semantic provider wins. The status bar shows both separately.

| Capability | MVP status |
|---|---|
| Syntax highlighting | Implemented (Tree-sitter) |
| Diagnostics | Implemented (LSP) |
| Go to definition | Implemented (LSP) |
| Completion, hover, references, rename, formatting, code actions | Reported when a server advertises them; **no UI yet** |

## Syntax analysis

- Grammars are compiled into the binary. A grammar's highlight query is compiled the first time a file of that language opens, then cached.
- One background syntax worker owns every parser and tree. The UI posts a rope snapshot (a cheap, structure-sharing clone) and the coordinates of each edit; the worker applies edits only when they continue its tree's revision exactly, otherwise it parses from scratch. Results are tagged with the revision they describe.
- Highlights are queried only for the window around the lines being drawn and reduced to non-overlapping spans of theme-independent classes (`keyword`, `function`, `type`, `string`, …). Themes map classes to colours.
- Limits protect responsiveness and memory; see [lazy loading and resources](./lazy-loading.md#syntax-analysis-limits).

## Adding a language

- **Declaratively** (no code): an extension can map file extensions to a new language id and reuse a built-in grammar. See [extensions](./extensions.md).
- **With a new grammar**: add the grammar crate to `ide-languages`, a `GrammarId` variant and a registry entry. Grammars are C code; review licence and maintenance first.
- **With providers**: implement the roles in `ide_languages::provider`, register them in `bundled_providers`, and name them from a bundled manifest. A language server is a semantic provider. [Profiles](./profiles.md) can still limit which servers start.
