# 0010: Safe document persistence

- Status: Proposed (implemented in Phase 2, task 001; publication protocol amended by hardening task 002)
- Date: 2026-12-05

## Context

The MVP saved through a predictable temporary name with `File::create`, which follows an existing link. It canonicalised the target at save time, so a link planted later redirected the write. Reads checked metadata and then called `fs::read`, so a file could grow past the limit or be a pipe that blocks forever. Change detection used size and modification time only.

## Decision

- **One bounded reader** for open, reload and compare: open without following a final link (non-blocking on Unix), check the handle is a regular file, read at most limit + 1 bytes, and fail if metadata or the path's identity changed during the read.
- **Pin the resolved path at open.** Saves refuse a target or parent folder that has since become a link. Files opened through a link save to the pinned target.
- **Content fingerprints.** A version is identified by length and a 64-bit content hash; metadata (including Unix `ctime` and inode) only decides when to re-read.
- **Acknowledged versions.** A save may replace the last loaded or saved version, a missing file, or one exact external version the user acknowledged.
- **Atomic publish** from an exclusively created random temporary file with copied permissions (and owner/group on Unix, failing closed). Linux uses `renameat2(RENAME_EXCHANGE)` and verifies the displaced file; other platforms recheck metadata then rename. No remove-then-rename fallback.

### Publication protocol (hardening 002)

The original exchange rolled back unconditionally and its temporary-file clean-up deleted by name, so a third writer racing the rollback could lose its version. The protocol now never deletes a file it cannot prove is either its own unmodified copy or the acknowledged old version.

```mermaid
flowchart TD
  A[Open parent folder handle, no links] --> B[Content check against allowed versions]
  B --> C[Exclusive temp file, write, fsync]
  C --> D{Folder path still the opened folder?}
  D -- no --> X[Refuse, remove temp]
  D -- yes --> E[Exchange temp and target]
  E --> F{Displaced = allowed version?}
  F -- yes --> G[Remove displaced if same inode. Saved]
  F -- no --> H{Target still our inode?}
  H -- no --> K[Keep displaced copy, report its location]
  H -- yes --> I[Exchange back]
  I --> J{Temp is our inode with our bytes?}
  J -- yes --> L[Remove it. Conflict]
  J -- no --> K
```

- **Anchored (Unix).** The parent folder is opened without following links; creating, linking, exchanging and removing are relative to that handle, so a parent swapped for a link cannot redirect them. The folder path is re-verified before publishing.
- **Exchange where supported.** Linux `renameat2(RENAME_EXCHANGE)` and macOS `renameatx_np(RENAME_SWAP)`; other Unix and filesystems without exchange re-verify the target's content and then rename.
- **New files** are published with `linkat` (fails if the name exists), so a file created since the check is never clobbered.
- **Windows** uses path operations (no handle-relative API in `std`, and `unsafe` is forbidden): the folder and the target's content are re-checked immediately before a replacing rename. A writer racing that rename can lose its change; file identity is not compared (no stable file ID in stable `std`).
- **Errors.** A kept file is reported with its location as a save error; the document stays dirty. A failed folder flush after publishing is logged, not reported, because the content is already in place; durability then depends on the filesystem.

## Alternatives considered

- **Write in place**: keeps hard links and ACLs but is not atomic; a crash leaves a truncated file.
- **Keep writing through links at save time**: convenient, but lets anyone who can write the folder redirect a save.
- **File locks**: advisory on Unix and ignored by most editors and tools.
- **Cryptographic hash**: unnecessary for detecting accidental changes; adds a dependency.

## Consequences

- Saves split hard links and do not copy ACLs or extended attributes; these limits are documented.
- On Windows, other Unix and filesystems without exchange, a writer racing the final rename can still lose its change.
- A conflict found during the exchange can leave a hidden `.<name>.<random>.sorite-save` file next to the target; the error names it.
- Each save re-reads the target once (bounded by the document limit).

## Validation

Unit tests in `crates/ide-core/src/fsio.rs` and session tests in `crates/ide-core/tests/session.rs`; evidence in [Phase 2 validation](../roadmap/phase-2-validation.md).
