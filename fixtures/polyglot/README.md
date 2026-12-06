# Polyglot acceptance workspace

A small workspace used by Sorite's acceptance tests (task 020). Tests copy it
to a temporary folder before opening it, so nothing here is modified.

- `rust/`: Cargo workspace with library `calc` (unit and integration tests)
  and binary `app`.
- `dotnet/`: `Shop.slnx` with `Shop.Core`, console `Shop.App` and xunit
  `Shop.Tests` (net10.0).
- `python/`: `src`-layout package `shop` with `unittest` tests; the virtual
  environment is created by the test that needs it, never committed.
- `docs/`, `settings.json`: plain text and configuration.

Every language has the same small functions: `classify` (assignment, branch
and return), `divide` (fails when the divisor is zero) and `label` (an
operation the predictor does not evaluate). Running each program ends with a
division by zero on purpose.
