# Contributing to Horsie

Thanks for helping! Bug reports, fixes and features are welcome.

## Setup

- Rust toolchain **1.100.0** (`rustup toolchain install 1.100.0`).
- The desktop app (`crates/app`, GPUI) builds on macOS; other crates are plain Rust.

```bash
git clone https://github.com/blossomstack/horsie.git
cd horsie
cargo +1.100.0 check --locked --workspace
cargo +1.100.0 test --locked --workspace
```

CI runs `cargo check` and `cargo test --locked --workspace` on every PR, so please make sure they pass.

## Project rules

- **`no_deferred_tx`**: never start write transactions with `.transaction()` (SQLite `DEFERRED`); use `session_store::write_tx(&mut conn)`, which starts an `IMMEDIATE` transaction so concurrent writers wait on `busy_timeout` instead of failing with `SQLITE_BUSY`. `crates/extensions/tests/no_deferred_tx.rs` enforces this.
- **Fluorite schemas**: the API types are generated from `api/*.fl` (see `crates/api`). Edit the schema, not generated code. `swift_codegen_succeeds_for_all_horsie_schemas` must keep passing so the iOS client can be generated.
- Never commit secrets, personal hostnames/paths, or real user data; use obviously fake values in tests.

## Pull requests

- Branch from `main`; keep PRs focused and small.
- Write a short, imperative commit subject; explain *why* in the PR description when it isn't obvious.
- Add or update tests for behavior changes.
- Don't bump versions or edit `Cargo.lock` unless the change needs it.
