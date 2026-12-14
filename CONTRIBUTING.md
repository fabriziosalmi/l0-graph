# Contributing to l0-graph

Thank you for your interest in contributing to `l0-graph`.

## Core Principles

1. **Zero external dependencies**: `l0-graph` relies exclusively on the Rust standard library (`std`). Do not add crates to `[dependencies]` in `Cargo.toml`.
2. **Strict DAG architecture**: Internal modules must never introduce file-level import cycles or multi-function call cycles. This invariant is enforced by `test_self_architecture_draconian_gate`.
3. **Deterministic extraction**: All nodes and edges must be derived deterministically from source syntax. Never introduce probabilistic or LLM-inferred edges.
4. **Explicit resource bounds**: Work and memory must stay bounded on hostile input (see the table in `SECURITY.md`), and what goes over a bound must be counted as skipped, never dropped in silence.

## Verification and Break-Tests

Every bug fix or new extraction rule must include:

- A unit test in `src/tests.rs`, or a CLI test in `tests/cli.rs`, verifying the expected graph structure.
- A break-test verification: temporarily disable the check or parser branch and confirm that `cargo test` fails before re-enabling it.

Before opening a pull request, run:

```bash
cargo fmt --all -- --check
cargo clippy --all-targets -- -D warnings
cargo test
cargo build --release
./target/release/l0-graph check . --strict
```

All commands must exit with code `0` and produce zero compiler or linter warnings.

## Commit Conventions

Use Conventional Commits with an explicit scope, stating the resulting behavior in the subject line:

- `feat(extract): link embedded CREATE TABLE statements to SQL table nodes`
- `fix(graph): restrict receiver method resolution to imported types`
- `docs(readme): document CLI flags and MCP stdio configuration`
