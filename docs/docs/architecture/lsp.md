---
title: LSP integration
---

# LSP integration

Language servers run as child processes speaking JSON-RPC over stdio. Message types come from `lsp-types`, framing from `lsp-server` (both maintained by the rust-analyzer project). The client itself is small and lives in `ide-languages::lsp`. Every message it sends carries `"jsonrpc": "2.0"`; strict servers such as csharp-ls refuse messages without it, and the test server refuses them too.

```mermaid
sequenceDiagram
  participant UI as UI thread (Ide)
  participant M as LanguageServiceManager
  participant T as transport threads
  participant S as server process
  UI->>M: open_document(rust file)
  M->>S: spawn, initialize
  S-->>T: initialize result
  T-->>M: event (waker requests repaint)
  UI->>M: poll()
  M->>S: initialized
  M-->>UI: Ready
  UI->>M: send_open(text)
  M->>S: didOpen
  S-->>T: publishDiagnostics
  UI->>M: poll()
  M-->>UI: Diagnostics(version)
```

## Threads and blocking

The server process is started on the connection thread, which then becomes the writer, so a slow start never blocks the UI; a missing binary is reported as a failed state through `poll` and not retried. Each server is started by the [process supervisor](./process-supervision.md), which owns its process tree, passes only a minimal environment and keeps the last 40 stderr lines (redacted) for crash reports. The client adds a writer thread (owns stdin) and a reader thread (owns stdout). Requests return immediately; responses and notifications are queued and delivered when the UI calls `poll`. The only blocking call is the bounded shutdown on exit.

Requests the server sends to the client are answered by the reader thread so the server never waits on the UI: `workspace/configuration` is answered from the settings the language's semantic provider gives for the project, by dotted section (Pyright reads `python` for the chosen interpreter), and with `null` when there are none, registration and progress requests are acknowledged, unknown methods get `MethodNotFound`.

## Protocol details

| Topic | Behaviour |
|---|---|
| Position encoding | Only UTF-16 is offered; a server that answers with another encoding is refused. Incoming positions are converted strictly and invalid ones dropped. |
| Document sync | Incremental when the server supports it, otherwise full text; `didSave` is sent so rust-analyzer runs `cargo check`. |
| Versions | Derived from the document revision; diagnostics for an older version are dropped; unversioned diagnostics are cleared on the next edit; near `i32::MAX` the document is reopened at 0. |
| Semantic results | Carry the service generation; applied only if the [request ticket](./lifecycle.md#background-work-and-stale-results) still matches. A newer request of the same kind cancels the older one with `$/cancelRequest`. |
| File URIs | Sent with an uppercase Windows drive letter. A URI a server sends back is given one spelling before it is compared (rust-analyzer lowercases the drive letter; some servers encode its colon as `%3A`). |
| Locations | `Location`, `Location[]` and `LocationLink[]` are accepted; one result opens directly, several open a picker. |
| Server-initiated edits | `workspace/applyEdit` is not advertised and is answered with `MethodNotFound`. |
| Timeouts | Initialisation 60 s, requests 10 s; an expired request is completed once and `$/cancelRequest` is sent. |
| Unknown responses | Responses with an unknown or already-expired ID are ignored. |
| Crashes | Reported with the first stderr line; restarted with backoff while documents need the server, up to 3 times unless it had run stably for 2 minutes. |
| Missing server | Reported once per workspace; syntax features keep working. |

## Protocol and resource limits

Every queue between a server and the UI is bounded, so a misbehaving server can slow only itself. Framing is done by `ide_process::framing` (shared with future debug adapters), which checks limits **before** allocating. Defaults live in `TransportLimits` and `ResourcePolicy`; tests use smaller values.

| Limit | Default | When exceeded |
|---|---|---|
| Header block | 4 KiB, 8 headers | Connection closed with a framing error |
| Message body | 32 MiB, one valid `Content-Length` | Connection closed with a framing error |
| Malformed frame (bad, duplicate or negative length, truncated body, invalid JSON) | n/a | Connection closed; crash handling restarts the server |
| Outbound queue | 1024 messages, 64 MiB | Document sync marked lost; server restarted and documents reopened from the current snapshot |
| Pending requests | 64 | New request refused with `Overloaded` |
| Events waiting for the UI | 1024 per server | Reader pauses (back-pressure on that server only) |
| Inbound bytes in flight | 128 MiB per server, 256 MiB shared by all servers | Reader pauses before reading the body; a single message larger than either budget closes the connection |
| Events handled per frame | 256, cooperative 4 ms budget | Remainder handled next frame; a repaint is requested. The budget is checked between events, so it is not a hard frame-time guarantee |
| stderr tail | 40 lines, bounded bytes per line | Older lines dropped |

```mermaid
flowchart LR
  S[Server stdout] -->|framing limits| R[Reader thread]
  R -->|reserve bytes, decode, publish then wake| Q[(Per-server inbox)]
  B[(Shared byte budget)] -.- Q
  X[Supervisor exit / reader error] -->|terminal slot, out of band| Q
  Q -->|round-robin, count and time budget| P[poll on UI thread]
  UI -->|bounded outbound queue| W[Writer thread] --> SI[Server stdin]
```

The manager polls servers round-robin, so a flooding server cannot starve another. Process control (stop, kill, exit status) goes through the [process supervisor](./process-supervision.md), not through these queues, so it still works when a queue is full. Closure, start failure and protocol errors go into a separate **terminal slot** on the inbox, so they are seen even while the event queue is full.

Each queued event carries a byte **reservation**, taken from the server's budget and the shared budget before the body is read. The reservation counts three times the body plus a fixed overhead to cover the decoded value. It is released when the event is handled, or when the inbox is cancelled because the server was restarted, stopped, retired or dropped. Semantic answers and diagnostics are decoded on the reader thread, so `poll` only moves typed values.

The reader publishes an event before it calls the waker, so a wakeup is never lost. A reader blocked on a full queue also wakes on cancellation. `next_deadline` includes the deadlines of pending requests, so a request times out at the scheduled wakeup without the UI polling continuously.

:::info[Exactly-once completion]

Every accepted semantic request completes once: with a result, or with an error for timeout, cancellation, server exit, restart, stop or shutdown. Completions that happen outside `poll` are held until the next `poll`. A refused request (`Overloaded`) never completes. Each server generation has its own inbox, so a late answer from a replaced server is never delivered.

:::

:::warning[No silent edit loss]

If an edit cannot be queued, the client never skips it. It marks synchronisation lost, and the manager restarts that server with a new generation and reopens each document from its current text. Events from the old generation are discarded.

:::

These are functional safety bounds, not performance targets.

## Semantic features

Each feature is sent only if the server advertises it (an explicit `false` counts as no). Otherwise the command stays in the menu and reports that the server does not offer it. Design: [ADR 0017](../adr/0017-semantic-editor-features.md).

| Feature | Request | Shown as | Edits applied |
|---|---|---|---|
| Completion | `completion`, `completionItem/resolve` | Popup at the caret, filtered while typing | Directly, one undo step |
| Hover | `hover` | Tooltip on pointer rest, or at the caret (Ctrl+K) | None |
| Signature help | `signatureHelp` | Popup above the call, active parameter underlined | None |
| Definition | `definition` | Opens the target, or a picker for several | None |
| References | `references` | References panel | None |
| Formatting | `formatting` | Notice when already formatted | Directly, one undo step |
| Rename | `prepareRename`, `rename` | Name dialog, then review | After review |
| Quick fix | `codeAction`, `codeAction/resolve` | Picker, preferred first | After review |
| Diagnostics | `publishDiagnostics` | Squiggles, problems panel grouped by file | None |

Where Sorite differs from what servers may offer:

| Server offers | Sorite does |
|---|---|
| Commands (`command` on code actions, `workspace/executeCommand`) | Never runs them; command-only actions are listed as unavailable. |
| Resource operations in a `WorkspaceEdit` (create, rename, delete files) | Refuses the whole edit. |
| Snippets | Advertises plain text. If a snippet arrives anyway, a subset is expanded: tabstops, placeholders, choices (first value), variables (their default) and escapes. The caret goes to the first tabstop; there is no tabstop navigation. Anything else falls back to the label. |
| Insert/replace completion edits | Uses the insert range only (insert mode). |
| Position encodings other than UTF-16 | Refuses the server. |
| Trigger characters | Uses single-character triggers, at most 32. |

Completion lists are capped at 2,000 items (marked incomplete), locations at 5,000, code actions at 200 and formatting edits at 50,000. Diagnostics for files that are not open are kept per server, for at most 1,000 files with 1,000 diagnostics each; the panel counts what was dropped.

```mermaid
sequenceDiagram
  participant E as Editor
  participant C as Ide (core)
  participant S as Server
  E->>C: type "hel"
  C->>C: debounce (150 ms)
  C->>S: completion (ticket: doc, revision, caret)
  S-->>C: items
  C->>E: popup, filtered as typing continues
  E->>C: Enter
  C->>S: completionItem/resolve (if supported)
  S-->>C: item with additional edits
  C->>C: re-check ranges against current text
  C->>E: one undo step, or a notice if stale
```

## Testing without a real server

`ide-fake-lsp` is a deterministic server used by CI. It reports an error for every `ERROR` in a document (in UTF-16 columns, so multibyte text is exercised), resolves definitions of `fn name`/`function name`, exits on `CRASH_NOW`, can advertise full sync (`--full-sync`), start a child process (`--spawn-child`) and ignore shutdown (`--ignore-shutdown`) for process-tree tests. With `--semantic` it answers completion (with resolve-only imports, snippets, insert/replace edits and deliberately malformed or overlapping edits), hover, signature help, references, formatting, rename and code actions, and `--delay <method>=<ms>` delays one method. For protocol tests it can misbehave after initialisation (`--after-init oversized|bad-json|bad-header|truncated|unknown|stop-reading|flood:N`), never answer definitions, and record what it receives (`--record`). A real rust-analyzer test exists but is opt-in.
