---
title: Security and workspace trust
---

# Security and workspace trust

## Workspace trust

Opening a folder must never run its code. Many developer tools do: rust-analyzer runs `build.rs` scripts and procedural macros, other servers run project plugins.

| | Restricted (default) | Trusted |
|---|---|---|
| Browse, open, edit, save | Yes | Yes |
| Syntax highlighting, bundled/user extensions | Yes | Yes |
| Language servers | **No** | Yes, per profile |
| [Tasks and terminals](./tasks.md) | **No** | Yes, on request |
| Workspace extensions | Not implemented | Not implemented |

### Permissions

Each folder has two independent permissions:

| Permission | Covers | Default |
|---|---|---|
| **Workspace execution** (trust) | Language servers, tasks and terminals, and later debug adapters | Denied |
| **External sharing** | Sending folder content to AI providers; every request is still previewed | Allowed |

- Decisions are made by the user (banner, **Workspace** menu or palette) and stored in `<config>/trust.toml`, never in the folder. Trusting shows a warning that trusted tools run with your permissions.
- For each permission, the **nearest folder with an explicit decision wins**. A restricted child overrides a trusted parent; siblings are unaffected; a child under a restricted parent is trusted only by trusting that child. The status bar shows whether the state is explicit, inherited or the default.
- Decisions are checked at the **actual scope** of the work (a server's root, a task's working folder, a debug program, each shared file). Anything that runs at a folder is refused if a folder below it is restricted, because tools are not sandboxed. A child's grant does not apply while a restricted parent is open. See [ADR 0011](../adr/0011-trust-decisions-and-permission-epochs.md#scope-checks-hardening-004).
- Folders are identified by their canonical path. Opening a folder through a link uses the real folder's decision; if the path cannot be resolved the folder does not open.
- A grant is saved before it takes effect: if saving fails, nothing is trusted. A revocation takes effect at once even if saving fails, and the error says it will not survive a restart.
- An unreadable, corrupt or newer-format trust file means every folder is restricted and sharing is off. Grants are refused and the file is left untouched for the user to inspect. Version 1 files (`trusted = [...]`) are read and upgraded on the next change.

### Authorisation and revocation

Work that needs a permission asks the core for an authorisation when it starts and checks it again before applying results. Any permission change or workspace switch increases a *permission epoch*, which invalidates every earlier authorisation.

```mermaid
sequenceDiagram
  participant U as User
  participant C as Core
  participant S as Language server / AI job
  C->>C: authorize(permission) at dispatch
  C->>S: start work
  U->>C: restrict folder
  C->>C: epoch + 1, stop services, cancel requests
  S-->>C: late result
  C->>C: dropped (stale epoch or detached service)
```

- Revoking execution stops the folder's language services, clears their diagnostics and drops outstanding requests and late results. It also fails queued tasks, kills running task trees and closes terminals.
- Turning sharing off, switching folder, or changing trust cancels a running AI request and makes an open preview stale. See [AI grants](./ai.md#permissions-and-grants).

:::note[Process clean-up]

Revocation stops services immediately, but full process-tree termination and per-process generations come with process supervision (Phase 2 task 003).

:::

- Files outside the open folder never start language servers.

## Threat model

| Threat | Mitigation in the MVP | Residual risk |
|---|---|---|
| Malicious repository runs code on open | Restricted by default; servers, tasks and terminals only after explicit trust, and tasks only when the user runs them; trust re-checked when a task starts. | A trusted repository can run arbitrary code through its tooling, as in any IDE. |
| Repository changes IDE settings or extensions | Settings, profiles, trust and extensions come only from the user config directory. | Anyone who can write the user config directory controls the IDE. |
| Malicious extension | Format 1 is declarative; regexes are linear time and size-limited; themes cannot restyle chrome. | Misleading command titles; no signing or marketplace review yet. |
| Child processes leaking secrets or outliving the IDE | Minimal allowlisted environment with secret-named variables dropped; whole process trees owned and reaped ([process supervision](./process-supervision.md)); redacted stderr. | Daemons that leave their tree; allowlisted proxy URLs may embed credentials. |
| Untrusted language-server output | Positions clamped, stale versions dropped, unknown server requests rejected, bounded stderr capture. | Servers run with full user privileges; they are not sandboxed. |
| Data loss | Content-checked atomic saves anchored to the parent folder; overwrite only of an acknowledged external version; a version that cannot be identified is kept, never deleted ([ADR 0010](../adr/0010-safe-document-persistence.md)); confirmation before reload, close or quit discards work. | Outside Linux and macOS (or without filesystem exchange support), a writer racing the final rename can lose its change. |
| Leaking code or secrets to AI providers | User-initiated requests, exact preview sealed to the approval, single-use scoped grants, one outbound path policy (nested sharing decisions, built-in ignored and secret files, `[ai] exclude`), redaction of context and agent tool results. HTTPS for remote endpoints, no redirects, keys redacted. | Redaction is a heuristic and `.gitignore` is not read until Phase 3; the user decides. |
| Credential exposure | Keys only via environment variables; redacted from debug output; no logging of request bodies. | Environment variables are visible to other processes of the same user. |
| Command injection through task settings | Tasks are argv, never shell strings; programs come from absolute `PATH` entries or paths inside the workspace; folders must be inside the workspace. | A trusted project's own build scripts can do anything. |
| Path tricks | Paths resolved and pinned at open; saves refuse targets or folders that became links; exclusive random temp files; reads refuse links, pipes and devices; symlink cycles not followed. Shared and searched content goes through the [workspace-anchored reader](#workspace-anchored-reads). | Hard links are split by a save. A hard link inside the folder to an outside file is read like any file. Outside Unix, a parent folder swapped and restored between two checks is not detected. |
| Dependencies | `cargo deny` checks advisories, licences and sources in CI. | Advisory databases lag new issues. |

## Workspace-anchored reads

Content that leaves the editor or is gathered in bulk is read through one shared reader (`ide-core` `workspace_fs`): AI file attachments, agent `read_range`, `list_files` and `search_text`, files planned by an AI edit, Find in Files and the quick-open list. Opening a file the user picked is not restricted this way; the user may edit any file they can read.

- **Lexical resolution.** A path is taken relative to the workspace root. `..`, absolute paths elsewhere and drive prefixes are refused. An absolute path that spells the root differently (macOS `/var` for `/private/var`, a Windows short name such as `RUNNER~1`) is matched by canonicalising its ancestors, shortest first, until one is the root; everything below that stays lexical.
- **No links anywhere.** No component is followed through a symbolic link or reparse point, including parent folders and links that point back inside the folder.
- **Regular files only, bounded.** Special files are refused before they are opened; a file is opened non-blocking in case it was swapped for a pipe. At most the configured number of bytes is read, whatever the metadata claims, and a file that changes during the read is refused.
- **Bounded traversal.** Listings count every entry they look at (folders and skipped entries too), limit depth and entries kept per folder, and check cancellation or the deadline for every entry.
- **Open documents** are shared as edited only under the exact path they were opened with, and only while that path is still reachable without links.

| Platform | How parent folders are protected |
|---|---|
| Linux, macOS, other Unix | Each component is opened relative to its already open parent (`openat` with `O_NOFOLLOW`). A parent swapped for a link after it was opened has no effect. |
| Windows and others | Each component is checked for links and junctions before the open and again after the read. A swap that is undone between the two checks is not detected. |

Provider discovery (manifests, SDK and virtual-environment probes), debugger source hashing and prediction read local files for local use only; they are not shared. Debugger hashing and prediction use the bounded, no-link single-file reader.

:::warning[Process isolation is not sandboxing]

Language servers run as separate processes for fault isolation. They have the same privileges as the IDE. The same will be true of the planned out-of-process extensions until OS sandboxing is added.

:::

Report vulnerabilities as described in [`SECURITY.md`](https://github.com/rowan-smith/legendary-rotary-phone/blob/main/SECURITY.md).
