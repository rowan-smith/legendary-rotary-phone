---
title: AI boundary and privacy
---

# AI boundary and privacy

AI is optional. Editing, files and language features never depend on it, and nothing connects to a provider until you send a request.

`ide-ai` owns providers, routing, grants and scheduling. It asks the editor core for what it needs through a small host interface; the core answers with plain data from its own state.

```mermaid
flowchart LR
  UI["desktop UI"] --> Svc["AiService<br/>(ide-ai)"]
  Svc --> Ctx["context engine<br/>rank, budget, dedup, redact"]
  Ctx -- "AiHost: typed context calls<br/>(plain data)" --> Core["ide-core"]
  Svc --> Reg["AiRegistry<br/>routes, lazy clients"]
  Reg -- "HTTPS / loopback HTTP" --> P["OpenAI · Anthropic ·<br/>compatible · local"]
```

The core depends on `ide-ai`, never the reverse. Providers never see file or process handles ([ADR 0008](../adr/0008-ai-boundary.md)).

## Using AI in the editor

Everything below goes through one path: the request is **prepared** from the context you chose, the **preview** shows exactly what is sent and where, and nothing leaves the machine until you press **Send**. Inline suggestions are the one exception, and only after a per-folder opt-in.

### Chat panel

**AI → Toggle Chat** (`Ctrl+Shift+I`) opens a dockable panel on the right.

- **Ask** answers in words; **Propose edits** answers with a reviewable proposal (see [Edit proposals](#edit-proposals)).
- **Attach** the selection, the definition at the caret (**Symbol**), the document's **Diagnostics**, the last **Search results**, or a workspace file by path. Each attachment is checked when added, when prepared and again when sent; ignored and secret files are refused with the reason.
- The preview names the provider kind, endpoint and model, what was cut or left out and why, redactions, an estimated size, earlier messages included, and the exact body.
- Answers stream in with **Cancel**. **Retry** prepares the request again with fresh context and shows a new preview. Usage and cost are shown as reported, or as unknown.
- Code blocks are highlighted (Rust, C#, Python, TypeScript, JavaScript) and have **Copy**. Nothing in an answer is applied.
- **Links:** only `path` or `path:line` names of files that exist inside the folder and are not ignored become links. URLs, absolute paths and anything outside stay plain text.
- History is bounded and kept in memory unless `keep_history` is on; **Clear** empties it and deletes the stored file.
- With no provider configured the panel says how to set one up; with AI turned off it offers **Turn AI On**. The rest of the editor works either way.

### Contextual commands

In the **AI** menu and the command palette. Each builds its context through the same engine and opens the preview.

| Command | Shares | Answer |
|---|---|---|
| Explain Selection | the selection | words |
| Explain Symbol | the enclosing definition (for top-level code, the ten lines either side) | words |
| Explain Diagnostics | the document's problems and nearby code | words |
| Suggest Fix | problems, the definition and nearby code | edit proposal |
| Generate Tests | the selection or definition, and the project graph | edit proposal |
| Review Changes | uncommitted changes | words |
| Explain Build / Test Failure | the last finished build or test run, and problems | words |
| Explain Debugger State | the paused debugger's stack, values and prediction | words |
| Explain Prediction | the same snapshot | words |
| Suggest Fix from Debugger | the snapshot and the code around the caret | edit proposal with a regression test |

When a source is unavailable the command says why instead of sending less than it claims; a request left with nothing to share says "Nothing to send" and the reason (it is not a provider error). Review Changes always explains that this version has no version-control integration. The debugger commands need their own permission (see [Debugger assistance](#debugger-assistance)).

### Edit proposals

**AI → Edit Selection…** (or **Propose edits** in the panel, or Suggest Fix and Generate Tests) asks the model for one JSON object with an explanation, evidence, conflicts, changes as line ranges with the exact old text, and new files.

```mermaid
flowchart LR
  A["answer text"] --> P["strict parse<br/>(ide-ai)"]
  P -- "refused: free text, unknown fields,<br/>unsafe paths, too large" --> N["note, nothing changes"]
  P --> C["check against what was shared<br/>(ide-core)"]
  C -- "not shared, ignored, outside,<br/>stale revision" --> N
  C --> R["review dialog<br/>(shared transactions)"]
  R --> T["apply accepted edits<br/>as one undoable change"]
```

- Each changed file must be one that was shared, at the **revision** shown in its `<context>` element; anything else is refused, as are ignored and secret files and paths that leave the folder, including through links.
- Old text is checked again by the common preflight, so a proposal that no longer matches cannot apply.
- The review shows every change with per-edit and all-at-once accept. Applying changes open buffers only: nothing is saved, and **Undo Last Multi-File Change** reverts every file together.
- New files must go in an existing folder.

### Inline suggestions (ghost text)

- **Opt-in per folder:** the first **AI: Inline Suggestion** (`Alt+\`) asks to allow suggestions in this folder from the `inline` route's provider, naming it and what is sent (about 50 lines around the caret). The opt-in ends when Sorite closes, after 12 hours, on a folder or permission change, or with **AI: Stop Inline Suggestions**.
- **Manual** by default. `[ai.inline] auto = true` also asks after a typing pause (`debounce_ms`, default 400). A remote provider additionally needs `auto_remote = true`, because each pause sends code off the machine. There is no polling: one timer per pause.
- A suggestion belongs to the document, revision, caret, selection, AI configuration and permission epoch it was asked for. Any edit, caret move, tab switch, close, configuration or permission change, or turning AI off cancels the request and drops the suggestion; a late answer is never shown.
- It is drawn in italics in a weak colour with a bar, never as document text. The completion list keeps its keys first. `accept_key` (default `Tab`) inserts it as one undoable change checked against its revision; `dismiss_key` (default `Escape`) drops it. Nothing is saved.
- Bounded: 256 output tokens asked, at most 12 lines (`max_lines`) and 4 KiB shown, one background request at a time.

```toml
[ai.inline]
auto = false          # automatic requests after a typing pause
auto_remote = false   # also for providers that are not on this computer
debounce_ms = 400
accept_key = "Tab"
dismiss_key = "Escape"
max_lines = 12
```

### Debugger assistance

Debugger state is never shared automatically. The first debugger command asks **Allow sharing debugger state with AI?**, naming every provider that could receive it; **AI: Stop Sharing Debugger State** withdraws it. Each request is still previewed.

- The snapshot holds only the **selected, paused** stop: the stack, the selected frame's values that were read without running program code, and Sorite's deterministic prediction. Values that might run code (getters) are left out.
- It is split into **Observed** (from the debug adapter, with the suspend generation) and **Predicted** (computed by Sorite, labelled as not observed). Answers must label anything else as the AI's **hypothesis**; the panel says so.
- Its revision is the suspend generation, thread and selected frame. A resume, a new stop, another frame or the end of the session makes it out of date: a previewed request is refused, and an answer already shown is marked **Out of date**.
- The AI cannot evaluate expressions, step, pause, resume, change variables or set breakpoints: no such tool exists. Fixes are normal edit proposals.
- Prediction never depends on AI: it works with AI off.

### Agent

**AI → Toggle Agent** opens a panel where you give an objective. The agent is a bounded state machine that advances only while the app runs it, one model request and one tool call at a time.

```mermaid
stateDiagram-v2
  [*] --> Planning: Start (objective and tool list only)
  Planning --> PlanReady
  PlanReady --> Working: you approve the plan
  Working --> RunningTool: read tool
  Working --> ReviewingProposal: propose_edit
  Working --> NeedsApproval: run_task
  ReviewingProposal --> Working: you apply or reject
  NeedsApproval --> RunningTool: you approve the exact task
  NeedsApproval --> Working: you decline
  RunningTool --> Working: actual result
  Working --> Finished: answer without tool calls
  Planning --> Stopped
  Working --> Stopped: Stop, revoke, limit, trust change
  Finished --> [*]
  Stopped --> [*]
```

- **Plan first.** The planning request carries your objective and the tool list, nothing from the workspace. Approving the plan grants this run (`AgentRun`) for this folder, permission epoch, provider and model; Stop, **Revoke agent permission**, a trust or sharing change, a folder switch or turning AI off ends it and cancels the request and any task in flight. Late results are dropped.
- **Tools** (`ide_ai::tools`, versioned ids such as `axiom.read_range@1`): description, strict validation (unknown fields, oversized arguments, unsafe paths refused), authorization and execution are separate. The core runs them through its normal services and re-checks sharing when a call starts and when its output returns. Output is framed as untrusted data.

| Tool | Access | Notes |
|---|---|---|
| read_range, list_files, search_text | read | paths inside the folder through the [workspace-anchored reader](./security.md#workspace-anchored-reads); no link followed; ignored, secret and excluded files refused. Listing and search run on the [scan pool](./lifecycle.md#background-work-and-stale-results), never on the UI thread: bounded by 50 000 entries, depth 32, 5 000 files, 256 KiB per file, 32 MiB read, the tool's item, output and time limits; open documents are searched as edited. A permission change or folder switch cancels a pending scan and the call reports it as stale. |
| definitions, references | read | from the language server, for files open in the editor |
| diagnostics, project_info, task_results | read | project_info lists the task ids `run_task` accepts |
| debugger_snapshot | debugger grant | the same snapshot as above |
| propose_edit | proposal | waits for your review in the normal review dialog; only files the run read, at the revision read |
| run_task | your approval each time | configured build, check or test tasks by id; the approval shows the command, folder and environment variable names and is bound to the task's configuration and trust |

- There are no tools for shells, arbitrary commands or arguments, environment changes, version control, publishing, installing, settings or debugger control.
- **Limits** stop the run: 8 steps, 24 tool calls, 200,000 tokens, a 256 KiB request, 32 KiB per tool result, 40 files, 10 minutes and, when prices are configured, a cost cap. Tokens are counted as reported, or estimated and labelled when the provider does not report them. When cost cannot be calculated you must tick **I accept that the cost … cannot be calculated** before starting. Nothing the model writes changes a limit.
- The panel shows the plan, each tool call and its outcome, files, steps, tool calls and usage against the limits, and the actual task results. The final summary is labelled as the model's words.
- Each tool call is audited (tool, paths or ids, decision, outcome, duration) without file contents or secrets.

## Turning AI off

**View → AI Enabled** is the global switch, saved in `settings.toml` as `[ai] enabled`. Turning it off cancels running requests and refuses new ones before any network use.

## Providers and routing

A single provider:

```toml
# settings.toml
[ai]
base_url = "https://api.example.com/v1"   # or a local server, e.g. http://localhost:11434/v1
model = "model-name"
api_key_env = "MY_PROVIDER_KEY"           # optional; name of an environment variable
```

Several providers, each with a `kind`, and one route per purpose (`chat`, `inline`, `edit`, `agent`):

```toml
[[ai.providers]]
id = "ollama"
kind = "local"                       # loopback only; Sorite never starts it
base_url = "http://127.0.0.1:11434/v1"
models = ["small"]

[[ai.providers]]
id = "claude"
kind = "anthropic"
base_url = "https://api.anthropic.com/v1"
api_key_env = "ANTHROPIC_API_KEY"
# api_version = "2026-10-21"         # optional; the anthropic-version header
models = ["model-name"]

[ai.providers.model_options."model-name"]
max_output_tokens = 4096             # required for anthropic
context_tokens = 200000              # sizes the context budget
tools = true
input_price_per_mtok = 3.0           # cost is shown only when both prices are set
output_price_per_mtok = 15.0

[ai.routes]
chat = "claude/model-name"
inline = "ollama/small"
```

| `kind` | API | Auth | Notes |
|---|---|---|---|
| `openai` | Chat Completions streaming | `Authorization: Bearer` (key required) | Sends `max_completion_tokens` and, with `usage = true`, `stream_options.include_usage` |
| `anthropic` | Messages streaming | `x-api-key` plus `anthropic-version` | `max_tokens` required; no sampling parameters (version 2026-10-21 rejects them) |
| `openai-compatible` (default) | Chat Completions streaming | Bearer, if `api_key_env` is set | Any compatible server; sends `max_tokens` |
| `local` | Chat Completions streaming | none needed | Ollama, LM Studio; the URL must be loopback |

- Model names come only from configuration. Nothing is assumed from a name: capabilities (`tools`, `structured_output`, `usage`, `context_tokens`, `max_output_tokens`) are configured per model, and a request that needs one the model lacks is refused before sending. The `agent` route requires `tools`.
- A purpose without a route is unavailable. There is no fallback to another provider or model, also when a model is missing or rate limited.
- Clients are created on first use. Changing providers or routes makes an open preview stale, so it must be prepared again.
- AI settings are global only. A workspace cannot configure or enable AI for itself.

### Endpoint rules

| Endpoint | Allowed |
|---|---|
| `https://…` | Yes |
| `http://` to `localhost`, `127.0.0.1` or `::1` | Yes |
| `http://` to any other host | No |
| User name or password in the URL, a query or a fragment | No |
| Redirects | Not followed; reported as an error |

Errors never repeat a key, and keys are scrubbed from provider error text.

API keys are read from the environment at request time, sent only in the provider's own header, redacted from debug output and never written to configuration. Settings files reject unknown keys, so a raw `api_key` entry is an error rather than a silently stored secret.

### Streams and errors

Both stream formats are normalized into typed events: text, a complete tool call, usage, and a stop reason (end, output limit, tool use, content filter, refusal). The adapters were written against the providers' current documentation; their SSE and tool schemas are not treated as interchangeable.

- **Tool calls** arrive in fragments (OpenAI by `index`, Anthropic as `input_json_delta`). They are assembled with bounds (16 calls, 256 KiB of arguments each) and checked strictly: an id, a name the request offered, and arguments that parse to a JSON object. Anything else fails the request instead of passing on a partial call. Nothing runs tool calls in this phase.
- **Usage** is *actual* only when the provider reports it, otherwise *unknown*; local estimates are always labelled `~N (estimate)`. Cost is computed only from actual usage and prices you configured.
- **Errors** are classified: rejected credentials (401/403), rate limiting (429), model unavailable (404), timeout, provider outage or overload (5xx, 529, Anthropic `overloaded_error`), malformed stream. Rate limits, timeouts, outages and network failures are retried once, only before any output.
- Anthropic `ping` events and event types the adapter does not know are skipped; an `error` event ends the request. Thinking blocks are not shown.

### Model catalog

`AiService::discover_models` lists what a configured provider offers (`GET {base_url}/models`; Anthropic pages with `after_id`), only when you ask, with bounded pages and size. It never changes the configuration and never runs at startup. The model picker that uses it is part of the chat panel.

### Gemini

Evaluated, not implemented. Google documents an OpenAI-compatible endpoint (`https://generativelanguage.googleapis.com/v1beta/openai/`, Bearer key, streaming and tools), still labelled beta, and does not confirm `include_usage`. It can be tried as an `openai-compatible` provider with `usage = false`; it is not tested here.

### Limits

| Limit | Default | When exceeded |
|---|---|---|
| Events queued for the UI | 64 | The provider thread waits (back-pressure); cancellation still stops it |
| Response text | 1 MiB | Request stopped and reported as failed |
| Running requests | 2 interactive, 1 background | Further requests wait in a queue |
| Waiting requests | 4 | New request fails with a "busy" message |
| Time per request | 180 s in total (connect 10 s, response 60 s, each read 60 s) | Request stopped and reported as failed |
| Audit records | 200 | Oldest dropped |
| One SSE line | 64 KiB | Protocol error, connection dropped |
| Whole SSE stream | 8 MiB | Protocol error, connection dropped |
| HTTP error body | 16 KiB | Truncated |
| Model list | 10 pages, 1000 models, 2 MiB per page | Marked as truncated |

The final outcome (finished, cancelled or failed) is kept outside the event queue, so the UI always sees it, even when the queue is full. Limits are injected through `SchedulerLimits` and `AiLimits`; tests use small values.

## Context engine

`ide-ai` owns one context engine for every AI feature. It asks the core for each item through a typed call, using what the core already has. There is no separate index and no vector store.

| Request | Source | Tier |
|---|---|---|
| `File` | an attached file, resolved inside the folder | 1 attachments |
| `Selection`, `Document` | the selection, or lines around a line of an open document | 2 nearby |
| `SymbolAt` | the function, method or class around a line (syntax tree); in documents over 256 KiB, the ten lines either side, without parsing | 3 related |
| `Diagnostics`, `Projects`, `TaskResult`, `DebugSnapshot` | problems, project graph, a task result, the paused debugger | 3 related |
| `SearchResults` | the last Find in Files results | 4 search |
| `GitChanges` | not available: there is no version-control integration yet | — |

- **Ranking** is fixed: by tier, then in the order asked. **Retrieval is lazy**: once a budget is spent, the rest is not even read.
- **Budgets** (defaults): 16 items, 64 KiB, 24 000 estimated tokens, 500 ms. With a configured context window, the token budget shrinks to leave 4 096 tokens for the answer.
- **Deduplication** by path, revision and line range, and by identical content.
- **Provenance**: each item carries its kind, workspace-relative path, revision and line range; the preview lists everything shortened or left out and why.
- **Token estimates** are conservative (one token per three bytes) and always labelled as estimates.

### Context safety

- **Never shared**: version-control, build and dependency folders (`.git`, `target`, `node_modules`, `bin`, `obj`, `.venv`, …) and files that typically hold secrets (`.env*`, `*.pem`, `*.key`, `id_rsa*`, `.npmrc`, `credentials*`, `secrets.*`, …). Attached files are read through the [workspace-anchored reader](./security.md#workspace-anchored-reads): a path outside the folder, or one that goes through any link, is refused.
- **Your exclusions**: `[ai] exclude` in `settings.toml` adds paths that are never shared, on top of the built-in list (see [below](#ai-exclusions)).
- **One path policy**: chat, inline, attached files, diagnostics, search results, task results, project information, edit plans and every agent tool ask the same core check. It applies the folder's nearest sharing decision, the built-in list and your exclusions, and refuses by name before a file is opened. Names are compared case-insensitively on every platform.
- **Redaction** before preview and sending: private keys, well-known token formats (cloud, GitHub, Slack and similar), bearer tokens, and literal values assigned to secret-named keys (including typed declarations such as `PASSWORD: &str = "…"`) become `[REDACTED]`. The same redaction runs on every agent tool result before the model sees it, and the run's audit says how many values were replaced. This is a heuristic, not secret detection: the preview says how many values were replaced, and it can miss secrets in other forms.
- **Untrusted data**: each item is wrapped in a `<context>` element and the system prompt tells the model not to follow instructions inside. A closing tag inside the content is escaped.
- **Debugger state** needs its own grant (`ShareDebuggerState`), separate from sharing code, checked when preparing and again when sending. Only values read without running debuggee code are included. Environment variables are never part of context.
- **No time-of-check gap**: when you press **Send**, every item is read again; if any revision or content changed, the request is refused as stale and must be prepared again.

### AI exclusions

```toml
[ai]
exclude = ["private", "*.sqlite", "docs/internal/", "/data/**/raw"]
```

- A pattern without `/` matches any folder or file name anywhere in the path; a pattern with `/` is anchored at the folder root and covers everything below it.
- `*` matches within one name, `?` one character, `**` any number of folders. A trailing `/` is ignored. Negation (`!`) is not supported, so a pattern can only exclude more.
- Matching is case-insensitive everywhere, so `Private` and `PRIVATE` are excluded too.

:::info Not yet `.gitignore`-aware
The editor has no version-control integration until Phase 3, so `.gitignore` is not read. The built-in list and `[ai] exclude` are the whole rule set today. The single core check (`Ide::ai_exclusion`) is where ignore-file rules will be added.
:::

### Conversation history

Earlier turns can be sent with a follow-up question. History is bounded (turns and bytes) and redacted before it is stored. It is kept in memory unless `[ai] keep_history = true`, which writes it to `ai-history.json` in the configuration folder, readable only by you. Clearing history deletes the file. Context items are never stored.

## Permissions and grants

Every request needs the folder's **external sharing** permission and a grant:

- A grant names the folder and its permission epoch, the provider and model, the endpoint, the operation, the files and an expiry.
- Pressing **Send** on a preview grants exactly that request, once. The prepared request is sealed when the preview is built: its body, provider kind, endpoint, model, configuration generation, folder and epoch, operations and files. A request that differs from its seal, or whose message list no longer serializes to the previewed body, is refused before any connection is made.
- Sending checks everything again: AI switched on, the route unchanged, sharing allowed, the same folder and epoch.
- While a response arrives, a sharing change, trust change or folder switch cancels it.
- Inline suggestions run under a scoped grant (`AutomaticCompletion`) for the folder, the inline route and its endpoint, created only by the opt-in. It never covers chat or edit requests, which always need a preview.
- Sharing debugger state needs its own grant (`ShareDebuggerState`), created only by the debugger permission dialog.
- An agent run works under `AgentRun`, granted when you approve its plan and revoked when it ends. Tasks still need your approval per call; there is no grant for running tools or writing files.
- Each request leaves an audit record (route, endpoint, operation, outcome) without content or keys.

Providers implement the `AiProvider` trait (`describe`, `stream_events` with a cancel token, and `request_body`, the exact bytes the preview shows). A deterministic `MockProvider` backs the service tests. Local HTTP fixtures verify each real adapter's headers, body, event parsing, tool-call fragments, usage, error classification, retry, timeout, redirects and cancellation; no paid API is contacted in CI.

## Rules for future AI features

- Workspace-wide context requires explicit permission per request and a trusted workspace.
- Sending anything requires the folder's **external sharing** permission ([security](./security.md#permissions)). Turning it off cancels a running request.
- Tool use and file changes go through reviewable diffs applied as normal undoable edits; model text is never applied directly.
- Requests stay cancellable and bounded in size, time and concurrency.
- Repository content and model output are untrusted data, never instructions.

:::note[Cancellation]

Cancel stops the UI at once and shuts down the request's HTTP connection, so a stalled server does not keep the request alive until a timeout.

:::
