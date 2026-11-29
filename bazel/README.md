# Bazel build notes

Agentworks supports building and testing with Bazel (`bazel test //crates/...`) using hermetic Rust, Zig (`rules_zig`), Zig C/C++ (`hermetic_cc_toolchain`), and Node.js (`rules_nodejs`) toolchains.

## Caching across worktrees

Bazel uses isolated per-worktree output bases and a shared disk cache configured outside the repository so compiled crates and native artifacts (`libghostty-vt`, `aws-lc-sys`, `libsqlite3-sys`, `ring`, `zstd-sys`) are shared safely across git worktrees.

## `rules_rust` patches

`MODULE.bazel` applies three patches to `rules_rust` `0.75.0`:

- `bazel/rules_rust-proc-macro-root.patch`: Fixes `cargo-bazel`'s `crate_universe/src/metadata/cargo_tree_resolver.rs` when synthesizing `explicit_proc_macro_deps` for a virtual workspace (`Cargo.toml`) whose tree contains excluded nested `[workspace]` crates under `vendor/` (`goose-1.61.1`, `agent-client-protocol-3.4.0`, `agent-client-protocol-schema-1.12.0`). Without this fix, pushing `"."` into `workspace.members` causes `cargo tree` to fail with `multiple workspace roots found in the same workspace`.
- `bazel/rules_rust-use-bootstrap.patch`: Forces `crate_universe/extensions.bzl` to use `@cargo_bazel_bootstrap` (compiled from patched source) instead of downloading the prebuilt `cargo-bazel` binary listed in the release tarball's `crate_universe/private/urls.bzl` (`CARGO_BAZEL_URLS`), while still honoring explicit `CARGO_BAZEL_GENERATOR_URL` overrides (`if use_environ:`). Without this second patch, the prebuilt unpatched `cargo-bazel` is used and fails during `crate` splicing even when `rules_rust-proc-macro-root.patch` is present.
- `bazel/rules_rust-relative-local-crates.patch`: Keeps workspace-local crate source paths and render options relative in `MODULE.bazel.lock`, including generated `crates.bzl`. The mirror rule resolves these paths against the current root module at repository evaluation time, so a lock generated in one worktree does not read another worktree's vendored sources. External absolute path dependencies retain their existing behavior.

## Known differences from Cargo

- **`model-viewer` feature is not supported under Bazel:** `crates/agentworks/build.rs` reads `web/model-viewer-assets` produced by `npm run build:model-viewer` and writes canonicalized absolute paths into `$OUT_DIR/model_viewer_assets.rs`. Build with Cargo (`--features model-viewer`) when bundling 3D model viewer assets.
- **Windows cross-build:** Use `scripts/build-windows-worker.sh` (`cargo xwin`, `x86_64-pc-windows-msvc`). Bazel does not wire the MSVC Rust/C++ toolchains or the Windows SDK handoff to Zig; its Ghostty rule rejects Windows targets. Linux/macOS incremental tests remain supported.
