# Bazel build notes

Agentworks supports building and testing with Bazel (`bazel test //crates/...`) using hermetic Rust, Zig (`rules_zig`), Zig C/C++ (`hermetic_cc_toolchain`), and Node.js (`rules_nodejs`) toolchains.

## Caching across worktrees

`.bazelrc` configures `--disk_cache=~/.cache/bazel-disk-cache` so compiled crates and native artifacts (`libghostty-vt`, `aws-lc-sys`, `libsqlite3-sys`, `ring`, `zstd-sys`) are shared across git worktrees.

## Known differences from Cargo

- **`model-viewer` feature is not supported under Bazel:** `crates/agentworks/build.rs` reads `web/model-viewer-assets` produced by `npm run build:model-viewer` and writes canonicalized absolute paths into `$OUT_DIR/model_viewer_assets.rs`. Build with Cargo (`--features model-viewer`) when bundling 3D model viewer assets.
- **Windows cross-build (`--config=windows`):** Platform `//bazel:windows_x86_64`, `all_crate_deps()` `cfg(windows)` selects (including `windows-sys`), and `x86_64-windows-gnu` `ghostty_vt` (including `compiler_rt.obj` stripping) are wired, but full `x86_64-pc-windows-gnu` cross-linking of `agentworks-worker` has not been verified under Bazel yet; use `scripts/build-windows-worker.sh` for Windows worker bundles.
