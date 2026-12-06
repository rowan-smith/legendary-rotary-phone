---
title: Testing and CI strategy
---

# Testing and CI strategy

Fast feedback on pushes, confidence before merge, and deeper verification when needed. Run only the tests justified by the change and its dependencies.

:::note[Accepted policy]

Performance assessment is advisory. No benchmark result, numerical threshold or benchmark job status may block CI, merges or releases. Functional correctness, security and build checks still apply.

:::

## Validation tiers

| Check | Branch push / draft PR | Ready PR | Main | Scheduled / requested |
|---|---|---|---|---|
| Format, lint, build, unit | Fast | Required as applicable | Smoke / affected | As needed |
| Integration | Fast subset | Affected full suites | Affected | Extended |
| End-to-end | — | Critical smoke flows | Smoke as needed | Comprehensive |
| Property-based | Bounded | Relevant | As needed | Extended |
| Fuzz / concurrency stress | — | Risk-based | — | Extended |
| Visual / accessibility | Targeted where practical | Relevant UI changes | As needed | Broader |
| Supported platforms | Primary | Affected platforms | Packaging checks if applicable | Broader |
| Security / dependency checks | Fast as available | Applicable required checks | As needed | Extended |
| Performance measurements | Optional advisory | Optional advisory | Optional advisory | Advisory |
| Documentation | Affected build | Build and relevant browser checks | Publish | As needed |

A dash means not routinely scheduled, not that a developer cannot run the check. Draft PRs normally receive fast validation only. Required checks must reflect the reviewed commit and applicable merge result; deduplicate only when equivalent evidence is available.

```mermaid
flowchart TD
  A[Branch push] --> B[Fast validation]
  B --> C[Ready pull request]
  C --> D[Integration and E2E smoke checks]
  D --> E{Required functional checks pass?}
  E -->|No| F[Fix and retest]
  F --> B
  E -->|Yes| G[Review and merge]
  G --> H[Main verification and publishing]
  I[Scheduled or requested] --> J[Extended verification]
  K[Pre-release performance assessment] --> L[Advisory findings for maintainer]
```

The performance assessment has no automated dependency on the publishing path.

## Select tests by impact

- Text and editor core: editing invariants, Unicode, undo, concurrency and cancellation.
- Language services: protocol contracts, stale responses, lifecycle and polyglot workspaces.
- UI and themes: rendering, keyboard access, contrast and responsive layout.
- Extensions and AI: permissions, isolation, invalid input and failure recovery.
- Documentation and website: production build, links, diagrams and affected browser interactions.
- Shared contracts, dependencies or toolchains: expand to all affected dependants. If impact is unclear, run broader checks.

## CI efficiency

Cancel superseded validation runs, deduplicate equivalent push and PR checks, bound job execution time, cache dependencies safely, and reuse compatible artifacts. Choose runner sizes based on actual workload. Keep untrusted PR builds isolated from deployment permissions.

:::warning[Required check selection]

A path-filtered workflow can be absent entirely. Do not configure it as an unconditional required status check. Required checks should always report a meaningful pass, fail or explicitly not-applicable result.

:::

## Release assessment

Before a release, prepare a concise assessment of representative startup, input latency, indexing, idle CPU and total process-tree memory where implemented. Record the baseline, environment, workload, results, limitations and material regressions. The maintainer reviews findings and decides whether to improve, defer or accept them. Benchmark failures and thresholds do not stop publishing automatically.

## CI tiers in this repository

`.github/workflows/ci.yml` runs on every trigger. Its first job, **Plan**, runs `tools/ci/selection.py`, which picks a tier from the event and the affected packages from the changed files. The last job, **CI result**, always runs and fails if any selected job failed or was cancelled. Make **CI result** the only required check. Skipped jobs mean not applicable, and the plan is shown in the run summary.

```mermaid
flowchart LR
  E[Event + changed files] --> P[Plan: selection.py]
  P --> L[Rust Linux]
  P --> O[macOS / Windows]
  P --> R[Real toolchains]
  P --> N[.NET SDK 10 / 11]
  P --> D[Licences and advisories]
  P --> W[Docs build]
  L & O & R & N & D & W --> C{CI result}
```

| Event | Tier | What runs |
|---|---|---|
| Push to a branch | fast | Format; Clippy on affected packages; unit tests and fast integration targets; docs build if docs changed; dependency audit if manifests changed |
| Draft PR from this repository | none | Nothing extra: branch pushes already validate the head commit. CI result passes as not applicable |
| Draft PR from a fork | fast | As a branch push |
| Ready PR (opened, synchronize, reopened, ready for review) and merge queue | deep | Every test target of the affected packages, on the merge result; desktop smoke launch; macOS and Windows build of all targets; dependency audit |
| Push to `main` | main | Fast tests on affected packages, desktop smoke launch. The docs workflow publishes the site |
| Weekly schedule, or manual run with `tier=extended` | extended | Everything: all packages, timing-sensitive suites repeated four times, full test suites on macOS and Windows, opt-in tests against real tools on Linux (rust-analyzer, csharp-ls, Pyright, lldb-dap, debugpy, netcoredbg), `dotnet_real` once per pinned .NET SDK (10 and 11), dependency audit, docs build |

A manual run can pick `fast`, `deep` or `extended`. It always covers every package.

### Real tools on macOS and Windows (manual)

The **Real tools (macOS / Windows, manual)** jobs run only in a manual run of `ci.yml` with `real_tools_other_os` ticked. It installs the same pinned tool versions where the platform has a package, runs the opt-in real-tool tests one step at a time, and launches the desktop app on the runner's own display. It is not part of **CI result** and uses no secrets: a failure is evidence to record, not a gate. Debug adapters without a package for the platform are not attempted (netcoredbg on arm64 macOS, lldb-dap on Windows), and the job says so in its steps.

### Hosted AI providers

CI never calls a hosted model. Adapter tests use local fixture servers. To smoke-test a real provider, configure it in Sorite with your own key on your own machine and use the AI panel; do not add keys to the repository or to CI.

### How packages are selected

- A changed file belongs to the workspace member whose folder contains it. That package and everything that depends on it, through normal, dev, build or target-specific dependencies, are tested.
- Root `Cargo.toml`, `Cargo.lock`, `rust-toolchain.toml`, `deny.toml`, workflows, `tools/ci/`, `extensions/` and any path the script does not recognise select **every** package.
- `docs/` selects the docs build only. Root README, legal and contributor files, `next-impl/` and `.skills/` select nothing.
- If the changed files are unknown, for example on a new branch or after a force-push, every package is selected.

### Fast and deep tests

Tests are classified by **target**, not by name. Unit tests (`--lib --bins`) are always fast. Each integration test file (`tests/*.rs`) is listed as fast or deep in `tools/ci/test-tiers.toml`. Planning **fails** if a test file is missing from that list, so a new test cannot silently drop out of CI.

| Tier | Command per affected package |
|---|---|
| fast, main | `cargo test --locked -p <pkg> --lib --bins --test <each fast target>` |
| deep | `cargo test --locked -p <pkg> ...` (all targets, including doc tests) |
| extended | deep for every package, then each deep target 4 more times |

Deep targets today are `lsp_lifecycle` and `async_core`, which start many processes and depend on timing. `session` and `supervisor` are fast.

:::note[Equivalent evidence]

A branch push tests the head commit and a ready PR tests the merge result. These are different commits, so both run. A draft PR adds nothing, because it cannot be merged.

:::

### Efficiency and safety

- Superseded runs are cancelled for every ref except `main`.
- Every job has a timeout. Cargo uses `--locked`, and dependencies are cached by `Swatinem/rust-cache`.
- The workflow has read-only `contents` permission and uses no secrets, so fork PRs run untrusted code without credentials.
- `ci.yml` has no path filters, so CI result always reports. The docs PR workflow keeps its path filter and is not a required check.
- No job measures performance. Benchmarks stay manual and advisory.

:::warning[Branch protection]

Branch protection is not changed by this workflow. A maintainer should mark **CI result** as the required check, replacing the old per-job checks.

:::

### Limits

- Scheduled runs use the workflow on the default branch, so the weekly extended run starts once this workflow reaches `main`.
- macOS and Windows test suites run only in the extended tier until they have a passing history; ready PRs build all targets there.
- The rules are tested by `python3 -m unittest discover -s tools/ci`, which the Plan job runs first.
