# 0011: Trust decisions and permission epochs

- Status: Proposed (implemented in Phase 2, task 002; refines [0007](./0007-workspace-trust.md); scope checks added by hardening task 004)
- Date: 2026-12-05

## Context

The MVP stored a list of trusted folders and trusted any folder below one. Restricting a subfolder of a trusted folder had no effect, because revoking only removed an exact entry. Upcoming tasks, debuggers and AI tools need one place to ask "may this run?" and a way to discard work that was allowed before a revocation.

## Decision

- Store explicit **grant or deny decisions per canonical folder** in a versioned file (`version = 2`) in the user config directory. For each permission the nearest explicit decision wins.
- Keep **workspace execution** and **external sharing** as separate permissions. Execution defaults to denied, sharing to allowed (with per-request preview).
- **Fail closed**: unreadable storage restricts everything and refuses grants; grants persist before taking effect; revocations apply even if they cannot be saved.
- Every permission change or workspace switch increments a **permission epoch**. `Ide::authorize` returns a token at dispatch; results are applied only if `Ide::is_authorized` still holds.

### Scope checks (hardening 004)

Authorising only the open root let a trusted parent run tools inside a child the user had explicitly restricted. Work is now also checked at its **actual scope**:

| Work | Scope checked |
|---|---|
| Language server | Its root (project or workspace) and the document's folder |
| Task | Project or configured folder when queued; the resolved working folder and an in-workspace program at launch |
| Debugger | Launch and adapter folders inside the workspace, and an in-workspace program |
| Terminal | The workspace root |
| AI sharing | Each file, open document, diagnostic, search hit, location, project and task folder; agent listing and search skip folders where sharing is off |

- The nearest explicit decision for the scope must allow it, as must the root.
- Work that **runs at a folder** is also refused when a folder below it is explicitly denied: language servers, builds and shells are not sandboxed, and a build at a parent can run a child's code. The error names the restricted folder and suggests opening or trusting it separately.
- A grant on a child does not run anything while a restricted parent is open; open the child on its own.
- `ScopeCheck` is a snapshot of the relevant decisions, so task launches check the final working folder on their own thread. Aliases are resolved before the launch-time check.
- **Consent model unchanged.** External sharing still defaults to allowed with a preview of every request; inline suggestions still need the per-folder opt-in. Changing either default needs user review; this ADR does not propose it.
- **What revocation cannot do.** Data already sent to a provider cannot be recalled. A process that left its tree (a daemon) is not stopped by revocation (see [process supervision](../architecture/process-supervision.md)).

## Alternatives considered

- **Keep the trusted list and add a deny list**: two lists with ad hoc precedence; the nearest-decision rule is simpler to explain.
- **Per-feature prompts each time**: noisy, and still needs revocation of running work.
- **Trust configuration in the repository**: a repository must never grant itself permissions.

## Consequences

- Version 1 files are read and upgraded on the next change; older builds cannot read version 2 files and fail restricted.
- Components that start work must hold and re-check an `Authorization`, checked at the work's scope with `Ide::authorize_scope` or a `ScopeCheck`.
- A trusted folder with one restricted subfolder cannot start a root-level language server, task or terminal; this is deliberate fail-closed behaviour. Per-process generations for late protocol messages arrive with task 003/004.

## Validation

Unit tests in `crates/ide-core/src/trust.rs` and session tests in `crates/ide-core/tests/session.rs`; evidence in [Phase 2 validation](../roadmap/phase-2-validation.md).
