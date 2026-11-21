# Bazel build notes

Agentworks supports building and testing with Bazel (`bazel test //crates/...`) using hermetic Rust, Zig (`rules_zig`), Zig C/C++ (`hermetic_cc_toolchain`), and Node.js (`rules_nodejs`) toolchains.

## Caching across worktrees

`.bazelrc` configures `--disk_cache=~/.cache/bazel-disk-cache` so compiled crates and native artifacts (`libghostty-vt`, `aws-lc-sys`, `libsqlite3-sys`, `ring`, `zstd-sys`) are shared across git worktrees.

## `rules_rust` patches

`MODULE.bazel` applies two patches to `rules_rust` `0.75.0`:

- `bazel/rules_rust-proc-macro-root.patch`: Fixes `cargo-bazel`'s `crate_universe/src/metadata/cargo_tree_resolver.rs` when synthesizing `explicit_proc_macro_deps` for a virtual workspace (`Cargo.toml`) whose tree contains excluded nested `[workspace]` crates under `vendor/` (`goose-1.56.0`, `agent-client-protocol-3.4.0`, `agent-client-protocol-schema-1.12.0`). Without this fix, pushing `"."` into `workspace.members` causes `cargo tree` to fail with `multiple workspace roots found in the same workspace`.
- `bazel/rules_rust-use-bootstrap.patch`: Forces `crate_universe/extensions.bzl` to use `@cargo_bazel_bootstrap` (compiled from patched source) instead of downloading the prebuilt `cargo-bazel` binary listed in the release tarball's `crate_universe/private/urls.bzl` (`CARGO_BAZEL_URLS`), while still honoring explicit `CARGO_BAZEL_GENERATOR_URL` overrides (`if use_environ:`). Without this second patch, the prebuilt unpatched `cargo-bazel` is used and fails during `crate` splicing even when `rules_rust-proc-macro-root.patch` is present.

## Known differences from Cargo

- **`model-viewer` feature is not supported under Bazel:** `crates/agentworks/build.rs` reads `web/model-viewer-assets` produced by `npm run build:model-viewer` and writes canonicalized absolute paths into `$OUT_DIR/model_viewer_assets.rs`. Build with Cargo (`--features model-viewer`) when bundling 3D model viewer assets.
- **Windows cross-build (`--config=windows`):** Platform `//bazel:windows_x86_64`, `all_crate_deps()` `cfg(windows)` selects (including `windows-sys`), and `x86_64-windows-gnu` `ghostty_vt` (including `compiler_rt.obj` stripping) are wired, but full `x86_64-pc-windows-gnu` cross-linking of `agentworks-worker` has not been verified under Bazel yet; use `scripts/build-windows-worker.sh` for Windows worker bundles.
