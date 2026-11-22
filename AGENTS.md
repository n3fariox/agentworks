# Agent Guidelines

## Build and Test Workflow

- **Bazel is used for incremental local testing** across worktrees:
  - Run `bazel test //crates/...` for the Rust workspace test suite, or target individual crates (for example `bazel test //crates/agentworks-presentation:unit_test //crates/agentworks-scripting:unit_test`).
  - `.bazelrc` enables `--disk_cache=~/.cache/bazel-disk-cache` and isolated per-worktree output bases, so concurrent builds in separate git worktrees share compiled artifacts safely.
  - See [bazel/README.md](bazel/README.md) for toolchain details and current Bazel limitations.

- **Cargo is the official release build path:**
  - Production, release, and bundle builds use Cargo via `scripts/mise-cargo.sh` (or `mise exec -- cargo ...`), including:
    - Release bundles (`scripts/build-bundle.sh`),
    - Windows worker cross-builds (`scripts/build-windows-worker.sh`, `x86_64-pc-windows-gnu`),
    - `--features model-viewer` builds.
  - Keep Cargo manifests (`Cargo.toml`, `Cargo.lock`) working cleanly alongside `crates/*/BUILD.bazel`. If you add or rename workspace crates or dependencies, update the corresponding `BUILD.bazel` (`all_crate_deps()` / `aliases()`) and re-run `bazel test //crates/...` so `MODULE.bazel.lock` stays current.
  - When running Cargo across concurrent worktrees on machines with a shared `build.build-dir`, override both build and target directories (see [docs/TESTING.md](docs/TESTING.md#rust-library-loops)):

    ```sh
    scripts/mise-cargo.sh --config 'build.build-dir=".cache/rust-build"' test --locked \
      --target-dir .cache/rust-target -p <crate>
    ```

## Verification Docs

- See [docs/TESTING.md](docs/TESTING.md) for full integration, smoke, and browser verification suites (`npm run verify`, Playwright specs).
- See [docs/architecture.md](docs/architecture.md) for crate ownership and dependency boundaries.
