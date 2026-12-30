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

- **Per-worktree `CARGO_TARGET_DIR`**: do **not** share a single `CARGO_TARGET_DIR` across concurrent `git worktree` builds. Cargo hashes workspace-member artifacts without the checkout path, so two worktrees building into the same directory overwrite each other's rlibs (e.g. `libhorsie_extensions-*.rlib`), causing spurious "no method named …" errors or tests silently running against another checkout's code. Keep one target directory per worktree (the default `<worktree>/target`), or run via `./scripts/cargo-wt.sh +1.100.0 ...`, which defaults to `<worktree>/target` and refuses to reuse another worktree's `target/`. If disk space is tight, disable debuginfo and incremental builds for scratch worktrees (`CARGO_PROFILE_DEV_DEBUG=0 CARGO_PROFILE_TEST_DEBUG=0 CARGO_INCREMENTAL=0`) and remove the worktree target dir when done.
- **`no_deferred_tx`**: never start write transactions with `.transaction()` (SQLite `DEFERRED`); use `session_store::write_tx(&mut conn)`, which starts an `IMMEDIATE` transaction so concurrent writers wait on `busy_timeout` instead of failing with `SQLITE_BUSY`. `crates/extensions/tests/no_deferred_tx.rs` enforces this.
- **Fluorite schemas**: the API types are generated from `api/*.fl` (see `crates/api`). Edit the schema, not generated code. `swift_codegen_succeeds_for_all_horsie_schemas` must keep passing so the iOS client can be generated.
- Never commit secrets, personal hostnames/paths, or real user data; use obviously fake values in tests.

## Pull requests

- Branch from `main`; keep PRs focused and small.
- Write a short, imperative commit subject; explain *why* in the PR description when it isn't obvious.
- Add or update tests for behavior changes.
- Don't bump versions or edit `Cargo.lock` unless the change needs it.
