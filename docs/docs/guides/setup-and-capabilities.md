---
title: Language setup and capabilities
---

# Language setup and capabilities

Sorite edits any text file. For Rust, C# and Python it also talks to tools **you install**: a language server, the build tool and a debug adapter. Sorite never downloads or installs them, and starts them only in a [trusted folder](../architecture/security.md) when a file of that language is open.

## What to install

These are the versions Sorite is tested with. Newer versions usually work but are not verified.

| Language | Language server | Build and test | Debug adapter |
|---|---|---|---|
| Rust | rust-analyzer (`rustup component add rust-analyzer`; tested with 1.97.0) | Cargo (Rust 1.97.0) | `lldb-dap` from LLVM 18 or later (`lldb-dap-18` is found too) |
| C# | csharp-ls 0.28.0 (`dotnet tool install -g csharp-ls --version 0.28.0`) | .NET SDK 10 (`dotnet`) | netcoredbg 3.1.3 |
| Python | Pyright 1.1.414 (`pyright-langserver` on `PATH`) | Python 3.13 with pytest 9.1.1, or `unittest` | debugpy 1.8.22, installed in the interpreter you run |

All of these are free software under permissive licences (MIT, Apache-2.0, or Apache-2.0 with LLVM exception for LLDB). They run as separate processes; none is linked into Sorite.

:::tip

If something is missing, the Tasks panel shows **Toolchain missing** with the install command, and the status bar shows why the language server did not start. Nothing else changes: editing keeps working.

:::

## What works

| Capability | Rust | C# | Python | Other text |
|---|---|---|---|---|
| Syntax highlighting (Tree-sitter) | ✓ | ✓ | ✓ | JavaScript, TypeScript; other files as plain text |
| Diagnostics, hover, completion, definition, references, rename, formatting, quick fixes | ✓ rust-analyzer | ✓ csharp-ls | ✓ Pyright | – |
| Project discovery (no project code is run) | Cargo workspaces | `.sln`, `.slnx`, `.csproj` | `pyproject.toml`, `setup.cfg`, `setup.py` | – |
| Build, test, run tasks with problems and test results | ✓ | ✓ | test and run (no build step) | your own commands |
| Interpreter / SDK selection | rustup toolchain on `PATH` | `global.json` honoured | `.venv`, `venv`, `env` folders or `PATH`, chosen in the Tasks panel | – |
| Debugging: breakpoints, step, variables, watch, console | ✓ lldb-dap | ✓ netcoredbg | ✓ debugpy | – |
| [Predictions while paused](./debugging.md#predictions) | ✓ | ✓ | ✓ | – |
| [AI](./ai.md) chat, commands, edit proposals, agent | ✓ | ✓ | ✓ | ✓ (no language context) |

Unsupported features are not shown as available: a missing server means no squiggles and an explanation in the status bar, a missing adapter means **Start Debugging** reports why, and AI commands without a configured provider explain how to set one up. See the [known limitations](../roadmap/limitations.md) for what each language does not do yet.

## Verified platforms

The three languages are tested end to end through the desktop application on **Linux x86_64** (local and CI). C# debugging is verified in CI only. macOS and Windows build and pass the unit and UI tests in CI, but the real language tools have not been run there.

## A mixed folder

One folder can hold all three languages. Each project gets its own server, started with its first open file and stopped about 30 seconds after its last file closes (the [profile](../architecture/profiles.md) sets this). **Run Build Task** (Ctrl+Shift+B) and **Run Test Task** (Run menu or command palette) run the task of the project that contains the active file. Disabling a language's extension in **View → Manage Extensions** stops only its server.
