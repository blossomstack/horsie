//! Rebuilds `horsie-server` when the Web UI bundle changes.
//!
//! `rust-embed` (see `src/web_ui.rs`) bakes `web/dist` into release binaries at compile time,
//! but Cargo doesn't know about that input: without this, a `target/release` built before
//! `npm run build` keeps serving the "Web UI not built" page. Cargo scans a directory given to
//! `rerun-if-changed` recursively. `web/dist/.gitkeep` is tracked, so the directory normally
//! exists; if it's missing, the crate still compiles (`allow_missing`) and Cargo reruns this
//! script on each build until it appears.

fn main() {
    // Relative to this crate's directory (crates/server), like `#[folder = "../../web/dist"]`.
    println!("cargo:rerun-if-changed=../../web/dist");
    println!("cargo:rerun-if-changed=build.rs");
}
