---
title: Names and identifiers
---

# Names and identifiers

The product is **Sorite**. Its working name was **Axiom**, and some internal identifiers still use it. This page says which names are user-facing (and must say Sorite) and which are stable identifiers that stay as they are until a migration is planned.

:::info[Rule]

Text a person reads (window title, dialogs, notices, guidance, documentation, the label on AI requests) says **Sorite**. Identifiers that are stored, typed in scripts or sent to other programs keep their current spelling: renaming them would silently break existing settings, extensions or scripts.

:::

## User-facing: Sorite

Window title, UI text, tool guidance ("Sorite never installs SDKs"), the label on predicted values sent to an AI provider, the debug adapter's `clientName`, and the documentation. Historical records ([Phase 2 validation](../roadmap/phase-2-validation.md)) keep the name used at the time.

## Stable identifiers: unchanged

| Identifier | Where it is used | Why it stays |
|---|---|---|
| `axiom` binary, `axiom-desktop`, `axiom-perf` packages, Linux app id `axiom` | Command line, scripts, desktop files, CI | Renaming breaks launchers and scripts |
| Config directory `<platform config dir>/axiom`, `.axiom-config` fallback, `AXIOM_CONFIG_DIR` | Settings, trust, toolchains, recovery records | Renaming loses existing settings and trust decisions |
| Extension and provider ids `axiom.rust`, `axiom.csharp/…`, publisher `axiom` | Extension manifests, settings that select providers | Persisted and referenced by manifests |
| AI tool ids `axiom.read_range`, `axiom.list_files`, … | Sent to the model, recorded in audits | Wire names; changing them changes saved audits |
| Debug adapter `clientID` `axiom`, language server `clientInfo.name` `axiom` | Sent to adapters and servers | Some tools key behaviour on the client id |
| Temporary file prefix `.axiom-` | Short-lived files next to saved files | Harmless; changing it needs no migration but brings no benefit |
| Test-only variables (`AXIOM_DEBUG_REPAINT`, …) and the `AxiomApp` type | Development only | Internal |

Saved files and recovery records already use `sorite-save` and `sorite-recovery`.

## Changing an identifier later

Rename a stored identifier only with a migration: read the old name and the new one, write the new one, and keep accepting the old one for at least one release, noted in the release notes. Wire names (tool ids, client ids) can change in a release without migration, but audits and documentation that quote them must be updated together.
