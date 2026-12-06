---
title: Application, workspace and document lifecycle
---

# Application, workspace and document lifecycle

## Application

1. `main` parses arguments and creates the window.
2. `Ide::new` loads settings, profiles, trust and extensions from the user config directory. It starts no processes and makes no network requests; invalid configuration becomes a notice and safe defaults.
3. If a path was given, the folder is opened (only its top level is read).
4. Each frame the UI drains core events (`Ide::poll`), applies input, and paints. Background work (files, syntax, language servers) wakes the UI when a result is ready, and language-service timers schedule a repaint at their deadline, so an idle app draws nothing.
5. On quit with unsaved changes the app asks first. On exit, language servers get `shutdown`/`exit`; whatever is left of each process tree is killed after 2 s and reaped within a fixed deadline, so no server or child of one is left behind.

## Workspace

A workspace is identified by its canonical root path. Opening one:

- reads only the root directory; subdirectories are read in the background when expanded (shown as *loading…*) and never re-read implicitly (use **Refresh Explorer**);
- hides `.git`, `.hg`, `.svn`, `node_modules`, `__pycache__`, `.venv` plus profile additions such as `target`;
- lists directory symlinks but does not follow one that resolves to its own ancestor;
- records unreadable directories as errors on their node;
- sets the [trust state](./security.md) from the user's trust store and starts a new permission epoch, so work authorised for the previous folder is dropped;
- refuses to replace the current workspace while documents have unsaved changes.

## Documents

```mermaid
stateDiagram-v2
  [*] --> Clean: open
  Clean --> Dirty: edit
  Dirty --> Clean: save, or undo to saved text
  Dirty --> Conflict: changed, deleted, replaced or unreadable on disk
  Conflict --> Clean: reload (after confirmation) or Save As
  Conflict --> Dirty: keep mine (acknowledges that version)
  Clean --> [*]: close
  Dirty --> [*]: close after confirmation
```

A clean document that changes on disk simply reloads and stays clean.

- **Opening** and **reloading** use one bounded reader. It opens the path without following a final symbolic link, refuses folders, pipes, devices and sockets without blocking, reads at most the limit plus one byte, and fails if the file grows, shrinks or is replaced during the read. Binary (NUL byte in the first 8 KiB), non-UTF-8 and files over 64 MiB are rejected with a clear message. A failed reload leaves the buffer, its undo history and its dirty state untouched. An already-open file opens only once.
- **Editing** applies a transaction to the rope, then updates the syntax tree incrementally, shifts diagnostics, and forwards the change to the language server (incremental sync when supported). A successful reload is sent to the server as an ordinary change.
- **Saving** re-reads the file and compares its content (length and a 64-bit hash) with the last loaded or saved version, even without a watcher. If it differs, the save is refused with a conflict that carries the version found. See [safe saving](#safe-saving).
- **External changes** are checked when the window regains focus. Metadata (size, modification time, Unix status-change time and inode) decides whether to re-read; content decides whether it changed. The states are *modified*, *deleted*, *replaced* (now a link, folder or special file) and *inaccessible*. Clean documents reload; dirty ones show a banner with **Compare**, **Reload from disk…** (asks before discarding), **Keep mine** and **Save As…**, and are never changed silently.
- **Closing** a dirty document asks Save / Discard / Cancel. Closing unregisters it from its language service, which may then become idle.

## Background work and stale results

The UI thread owns the documents. Everything slow runs elsewhere and comes back through `Ide::poll`:

| Work | Where | Applied only if |
|---|---|---|
| Open, reload, save, external-change check, directory listing | file pool (2 threads, 64 jobs in flight, 256 MiB of queued save and recovery text, 512 MiB reserved by reads whose result is not yet taken) | the workspace is the same, and for a reload the buffer was not edited meanwhile |
| Parsing and highlighting | syntax worker | it is the latest result; older ones are shifted through later edits |
| Language-server start | connection thread | the service generation still matches |
| Go to definition | language server | the request ticket still matches |

A **request ticket** records the request id, workspace/permission epoch, document id, revision, service generation, kind and caret. It is checked again when the answer arrives; an edit, caret move, close, workspace or trust change, or server restart makes the answer stale, and the request is also cancelled on the server. Document ids are never reused, so an answer for a closed file cannot land on a new document at the same path.

```mermaid
sequenceDiagram
  participant UI
  participant W as Worker
  UI->>W: job + ticket (doc, revision)
  UI->>UI: user keeps typing (revision + 1)
  W-->>UI: result for old revision
  UI->>UI: ticket stale: drop, keep edits
```

- **Saving** captures a snapshot and seals the undo group. Text typed while the write is in flight stays dirty; the stored fingerprint is that of the bytes written, so the next check does not report a false conflict. Saving again during a save queues one more. Closing and quitting still save synchronously, because they must know the outcome.
- **Reloading** is dropped if the buffer changed while the file was read; an automatic reload then reports the conflict instead.
- **Diagnostics** must match the LSP version when the server sends one. Without a version they are shown as received, never shifted onto newer text, and cleared on the next edit. Positions are converted strictly from UTF-16; a position outside the document is dropped, not clamped.
- **LSP versions** are derived from the revision. Before one would exceed `i32::MAX`, the document is closed and reopened on the server at version 0.

Two fixed pools do the work. The **file pool** (two workers) opens, reloads, saves, probes and lists folders. The **scan pool** (one worker) runs long scans: Find in Files, quick-open listing, project discovery and agent `list_files` / `search_text`. A slow scan therefore never holds an open or a save. Both pools share one cap on jobs in flight; a full queue refuses new work with "try again shortly". Memory is bounded by bytes, not only job counts: saves and recovery writes count the text they hold, and opens, reloads and change checks reserve their read limit (a check, the size it expects) until the result is taken, so documents waiting in the result queue cannot grow without bound. A single job larger than a budget still runs when nothing else holds it. Cancellation is checked between folder entries, reads and every few hundred lines; a single slow kernel call (a stalled network share) is not interrupted, so a cancelled scan can hold its worker until that call returns.

Headless callers (tests, the benchmark tool) keep synchronous `open_file`, `save`, `reload` and `check_external_changes`, plus `wait_for_syntax` and `wait_for_background`.

## Safe saving

```mermaid
flowchart LR
  A[Check folder still resolves to itself] --> B[Re-read target, compare content]
  B -->|not an allowed version| C[Conflict]
  B -->|allowed| D[Exclusive random temp file, 0600]
  D --> E[Write, copy permissions and owner, fsync]
  E --> F[Atomic publish]
  F -->|Linux: displaced file differs| G[Swap back, conflict]
```

- The document's path is resolved once, at open. A file opened through a symbolic link is saved to that pinned target; if the target or one of its folders later becomes a link, the save is refused and **Save As** is offered.
- **Overwrite** and **Keep mine** acknowledge one exact external version. If the file changes again before the save, that is a new conflict.
- The temporary file is created exclusively with a random name, so a planted file or link is never followed or reused. It is removed on every failure.
- Publishing is an atomic rename; there is no remove-then-rename fallback. On Linux it is an atomic exchange: the displaced file is checked and, if a writer slipped in, swapped back. Creating a missing file never replaces one that appeared meanwhile.
- A document is marked saved only when the write succeeded for the revision that was written.

:::warning[What saving cannot guarantee]

- On macOS, Windows and other systems a portable rename is not a compare-and-swap. A program that writes between the final check and the rename can lose its change. On Linux filesystems without exchange support the same fallback applies.
- Replacing a file breaks hard links (other names keep the old content) and does not copy ACLs, extended attributes or creation time. Permissions are copied; on Unix owner and group are kept, and the save fails rather than silently changing ownership.
- The content hash detects accidental changes, not deliberate collisions. Durability depends on the filesystem honouring `fsync`; the folder is flushed on Unix only.

:::

## Creating, renaming and deleting files

The explorer's context menu and header offer **New File…**, **New Folder…**, **Rename…** and **Delete…**; **File → New File** (Ctrl+N) creates an *untitled* buffer that is saved with **Save As**.

- Names must be plain (no separators, `.` or `..`), and the parent must resolve inside the open folder. Nothing outside the folder can be created, renamed or deleted.
- **Create** never replaces: it fails if the name exists, including as a dangling link. A created file opens.
- **Rename** never replaces. On Linux it uses `renameat2(RENAME_NOREPLACE)`. Elsewhere it checks then renames, which a process writing at the same moment can race. Open documents under the old path move to the new one with their unsaved text and undo history. Their language registration follows the new name.
- **Delete** asks first, and asks again if open documents have unsaved changes. A symbolic link is removed as a link; its target is never followed. Open documents under the deleted path are closed.
- All of these run on the file pool and refresh the tree when done.

## Unsaved-change recovery

While a document has unsaved changes, a copy is written to the user config directory (`recovery/`), at most every 2 s per document, off the UI thread.

- Each copy is **one record** (`<key>.rec`): a header with the workspace, path (or *untitled*), the content fingerprint of the disk version it was based on, the time, and the text's length and hash, followed by the text. It is published by one atomic rename, so metadata and text always agree; a record whose text does not match its hash is refused as damaged. Records from the previous two-file format are still recovered.
- The directory is private (`0700`, refused if it is a link) and each record a private file (`0600`).
- **Ordered per record.** A write or removal starts only after the previous job for that record finished, so a slow worker can never bring back a copy that was discarded later. A failed write is reported once and retried; the copy on disk stays until a newer one is written.
- Saving, discarding on close, or undoing back to the saved text removes the record. A crash leaves it.
- Opening the folder again offers **Recover** or **Discard** for its records. Recovering never writes to disk. If the file still has the version the copy was based on, it opens with the recovered text as unsaved changes. If the file changed since, the copy opens as a new untitled buffer with a warning, so both versions can be compared.
- **Bounded.** 64 records, 16 MiB each, 256 MiB in total and 14 days for earlier sessions' records, pruned at startup (oldest first). When this session's own copies would exceed the total, newer copies are not written and a warning says so; existing copies are kept. Listing reads at most 64 KiB of each record and 4 096 directory entries; recovering one reads at most its size limit.

### Several windows

Each running instance owns its records (keyed by its session) and holds `recovery/<session>.lock` while it runs. Another instance never offers, prunes or removes a running instance's records; when that instance exits or crashes the operating system releases the lock and its records become recoverable. Two windows editing the same file therefore keep separate copies, and the user chooses which to recover.

Trust decisions are re-read under a lock (`trust.lock`) and merged before every change, and re-read when a folder opens, so one window never silently restores a permission another revoked. A denial made in a running window stays in effect there until that folder is explicitly allowed again in that window, even if another window allows it; revocation does not reach a window that is already open on that folder until its next trust change or folder open. Settings and AI history are last-writer-wins between windows.

### Saves in flight

While a background save of a document is running, saving it again synchronously (Save, Save As, Overwrite) and renaming or deleting it or a folder containing it are refused with "still being saved"; a further background save is queued after it. This keeps a running save from publishing out of order or recreating a file at its old path.

## Workspace search and replace

- **Find in Files** walks the open folder on the scan pool. It uses the explorer's exclusions, never follows symbolic links, skips binary and non-UTF-8 files, and is bounded: 50 000 files, 200 000 entries of any kind, 2 MiB per file, 512 MiB read in total, 5 000 matches and a depth of 32. Folders waiting to be visited hold no open handle, so open handles stay within the depth. A truncated search says why.
- Starting another search, opening another folder or pressing **Stop** cancels it. Results of an older search are dropped.
- Search reads files from disk, so unsaved text in open documents is not searched.
- **Replace All…** builds a [transaction](../adr/0016-shared-edit-transactions.md) proposal whose edits expect the text that was found. The review dialog lets you accept or reject files and single edits. Accepted edits go into buffers as one undo step per file, and nothing is saved. An edit whose text changed since the search (on disk or in an unsaved buffer) is refused rather than applied in the wrong place.
- Quick open (**Ctrl+P**) fuzzy-matches the folder's file list, which is collected once in the background and refreshed after file operations.
