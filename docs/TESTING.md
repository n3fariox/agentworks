# Development and verification

[Documentation index](README.md) · [Quick start](../README.md)

Run commands from the repository root.

## Rust library loops

Use `scripts/mise-cargo.sh test --locked --workspace` for every Rust crate.
Plain `cargo test` selects the server's default workspace member and does not run
dependency crates' unit tests. For focused loops:

```sh
scripts/mise-cargo.sh test --locked -p agentworks-database
scripts/mise-cargo.sh test --locked -p agentworks-presentation
scripts/mise-cargo.sh test --locked -p agentworks-scripting
scripts/mise-cargo.sh test --locked -p agentworks-secrets
scripts/mise-cargo.sh test --locked -p agentworks
```

`npm run test:database`, `npm run test:presentation` and `npm run test:scripting`
run the library commands. `npm run verify` includes all three libraries alongside
the Starlark engine tests. Database tests compile without the server, interpreter
or terminal/native build. The original persistence tests and cross-table rollback
tests run in this independent loop.
With the Bazel baseline available, the corresponding targets are
`//crates/agentworks-database:unit_test`,
`//crates/agentworks-presentation:unit_test`,
`//crates/agentworks-presentation:chat_test`,
`//crates/agentworks-scripting:unit_test`, and
`//crates/agentworks-scripting:reload_test`; `bazel test //crates/...` covers the
whole workspace.

If machine-local Cargo configuration shares intermediates across worktrees,
override **both** paths for branch-specific checks:

```sh
scripts/mise-cargo.sh --config 'build.build-dir=".cache/rust-build"' test --locked \
  --target-dir .cache/rust-target -p agentworks-database -p agentworks-presentation -p agentworks-scripting
```

`--target-dir` alone does not override a configured `build.build-dir`.

## ACP version compatibility

`bazel test //crates/agentworks-acp:unit_test //crates/agentworks-claude-acp:protocol_test`
checks the shared v2 boundary and the native Claude bridge against typed v1/v2
SDK clients. `node --test tests/acp-v2.test.mjs` checks entity upserts and patches.
See [Claude v2 Preview](RUST-CLAUDE-ACP.md#acp-v2-preview) for the rollout flag and
native CLI wire/browser checks.

## Checks

Use `mise exec --` before direct Cargo commands to select the pinned Rust and Zig toolchains. For example, `mise exec -- cargo test --locked`.

With the server running:

```bash
cargo test --locked
npm run test:smoke
```

Remote host links have a separate check that starts its own server and uses `scripts/fake-ssh.sh` in place of ssh, so it needs no SSH server or keys:

```bash
cargo build --locked && npm run test:remote-hosts
npx playwright test tests/terminal.spec.mjs
npm run test:remote-partitions # ~50s: silent transport and replacement ownership
```

Guided enrollment has an isolated real-SSH check (requires `sshd`, `ssh`, and `ssh-keygen`). It creates temporary host keys, a passphrase-protected bootstrap identity, an isolated remote home and authorization file, and a loopback SSH server. The remote home has no mise or Node, so the check proves the worker installs and runs the demo agent without them; nothing is downloaded and no provider is called:

```bash
npm run test:host-enrollment
# Also launch the worker through a real mise in that temporary home:
AGENTWORKS_ENROLL_REAL_MISE=1 npm run test:host-enrollment
```

The browser flow is covered by `npx playwright test tests/hosts.spec.mjs`, including mobile layout, terminal input, setup errors/retries, cancellation, and directory selection.

`npm run test:git-settings` owns ports 4531–4533 and disposable repositories: local and fake-SSH CoW/hooks checks plus desktop/mobile Git settings. It uses only the demo harness.

The smoke test uses the demo agent to exercise ACP streaming, multiple turns, disconnect survival, idempotency, approval allow/stale/invalid responses, cancellation, Markdown sanitization, and directory/origin checks. Workspace checks also cover file boundaries, manual automation runs, approval/concurrency handling, and retained run history. They make no paid model requests.

Compact tool snapshots, tool bodies on demand, reconnect resume and tool headers: `npm run test:tool-bodies` (smoke against `AGENTWORKS_URL`, then an isolated browser check on port 4458).

`npm run test:github` owns port 4541 and disposable repositories, a fake main-host `gh`, and an isolated catalog/database. It covers account/host selection, worktrees, persistence and desktop/mobile GitHub context without live GitHub access.

For browser checks:

```bash
npx playwright install chromium
npx playwright test
```

Browser checks cover desktop/mobile layout, session switching, permission requests across reload, cancellation, images, and Markdown file preview.

After `cargo build --locked`, `npm run verify` starts an isolated server on port 4318, runs the API, remote-host relay, project, project-directory, settings/model, import, workspace/automation, completion-report, worktree-policy, Git-context and browser suites, checks shutdown with an open browser connection, and stops its server. Use `AGENTWORKS_VERIFY_PORT` to change the main test port; worktree policy owns a separate server on port 4351. The project-directory smoke (`npm run test:directories`) owns port 4353 and its browser spec uses 4364.

Architecture and follow-up work: [ROADMAP.md](ROADMAP.md), [Rust/ACP assessment](RUST-INTEGRATION.md), and [morsh reuse notes](MORSH-REUSE.md).

For an opt-in verification of existing CLI sign-ins (one short model prompt per provider):

```bash
AGENTWORKS_URL=http://127.0.0.1:4318 npm run test:signin
```

To verify persistence with an isolated database and real process restarts/crashes:

```bash
npm run test:persistence
# Opt-in: prove Claude/Codex/OpenCode context retention with two short model prompts each:
AGENTWORKS_KEEP_TEST_FIXTURES=1 AGENTWORKS_TEST_HARNESS_RESUME=1 npm run test:persistence
```

Isolated smoke fixtures (catalogs, databases, demo state and Git worktrees) are removed after server shutdown, including on assertion failures. Set `AGENTWORKS_KEEP_TEST_FIXTURES=1` to retain them for inspection; remove the printed fixture directory when finished. Verification also uses a fresh fixture root on every run. Browser screenshots and failure reports remain in `.cache`. `npm run verify` runs smoke scripts in concurrent lanes that keep fixed ports apart, but do not start two verification runs at once. Cleanup cannot run if the test runner is killed with SIGKILL.

To check native history import without new inference, reuse the populated test fixtures from a prior native persistence run:

```bash
AGENTWORKS_IMPORT_FIXTURE_DB=.cache/persistence-<run>/sessions.sqlite3 \
AGENTWORKS_URL=http://127.0.0.1:4318 npm run test:import-capabilities
```

## Browser error reports

The main UI reports uncaught errors, unhandled promise rejections, script load failures,
and Error objects logged with `console.error`. Caught UI exceptions passed to the
app's toast also retain their stack. Reporting starts before the main app initializes.
A **UI error · Diagnostics** button opens recent reports directly on a phone;
**Settings → Service → Browser diagnostics** opens the same panel at any time.
**Copy diagnostics** falls back to selectable text when clipboard access is unavailable.

Reports contain error messages and stacks, source locations, browser/build details,
current session/host/status, and the last 20 clicked control IDs or connection changes.
The collector does not read form values, prompts, request/response bodies, or arbitrary
console strings/objects. API errors carry a separate safe summary. URL queries/fragments
and common credential patterns are removed by the browser; the server also scrubs
known service credentials and secrets delivered to the indicated session. This is
best-effort redaction of error text, not a general-purpose console recording facility.

The last 20 reports are retained in this tab's session storage, scoped to the public
mount path, until cleared or evicted. Unsent reports retry on refresh, reconnect,
once per minute while visible, or **Retry sending**. Reports already sent remain
available to copy. Storage failures leave reporting usable in memory.
The client sends at most 10 reports per minute and deduplicates consecutive matching
errors within 30 seconds. The authenticated same-origin `POST /api/browser-errors`
endpoint accepts a strict schema with a 64 KiB request limit and at most 60 reports
per minute across the service. It writes client-reported events to the service log,
separately from agent transcripts. For a systemd user service:

```sh
journalctl --user -u agentworks.service --since '1 hour ago' | rg 'Browser UI error'
```

After building the server, run `npm run test:browser-diagnostics`. The browser tests
use the actual page/collector with intercepted requests, including mobile layout,
startup failures, secret redaction, unavailable storage, and mounted-path refresh
recovery. The API check starts an isolated server on port 4469 and verifies journal
output, payload bounds, origin protection, and rate limiting. No model is called.
Set `AGENTWORKS_TEST_BINARY` to use an alternate freshly built server binary.
Focused Rust checks: `bazel test //crates/agentworks:unit_test --test_arg=browser_errors`.

## README media

`npm run build && npm run readme:media` regenerates the screenshots and walkthrough GIF in `docs/media` (requires `ffmpeg`). It starts an isolated server on port 4391 (`AGENTWORKS_MEDIA_PORT`), builds throwaway sample repos under `/tmp/agentworks-readme`, and replays the scripted conversation in `scripts/readme-media/conversation.mjs` through the demo agent's `AGENTWORKS_DEMO_SCRIPT` hook; no model is called. Pass names to refresh only some outputs, for example `npm run readme:media -- walkthrough diff`.

## Embedded Goose

After building, `npm run test:goose` runs the linked Goose harness against a loopback OpenAI-compatible fixture with temporary stores. It covers shared profiles, host assignments/revocation, ephemeral remote credentials, private keys, discovery, streaming, shell approvals, native resume after restart, cancellation, a manual `/compact` reported as ACP compaction updates, and opt-in tool call labels without chain summaries, without a paid model call. `npx playwright test tests/model-providers.spec.mjs` checks the Settings editor and session picker on desktop and mobile. See [Goose setup](RUST-GOOSE-ACP.md).

`npm run test:goose-subagents` runs real foreground Goose children against a loopback model fixture, including concurrent child tabs, tool ID isolation, approvals, failure/cancellation, restart, native replay, and capability negotiation. It uses port 4498 and requires Playwright Chromium.

`npm run test:goose-background` runs background Goose subagents and background shell jobs against the same kind of fixture: a held turn continued by a child's result, a forwarded child approval, Stop, job reporting in the Background jobs panel, delivery of an idle job's exit to the next turn, stopping a job, and job cleanup when the service stops. It uses port 4495 (`AGENTWORKS_GOOSE_BACKGROUND_TEST_PORT`). The Goose suites accept `AGENTWORKS_TEST_BINARY`.

## Windows worker cross-builds

On Linux/macOS, install cargo-xwin plus LLVM, CMake and Ninja as described in
[README](../README.md), then run:

```sh
python3 scripts/windows-build-test.py # SDK handoff and staging smoke tests
XWIN_SUBCOMMAND=check scripts/build-xwin.sh -p agentworks-worker
scripts/build-windows-worker.sh --release
scripts/build-bundle.sh --target x86_64-pc-windows-msvc
```

The supported Windows target is `x86_64-pc-windows-msvc`. These commands use the
pinned mise toolchain and isolate `build.build-dir` under `.cache/rust-build`;
worker and bundle staging uses `target/`. The xwin helper discovers the CRT/SDK
from `cargo xwin env` (including `XWIN_CACHE_DIR`) and supplies a Zig libc paths
file for Ghostty. Use the clang-cl backend and cache paths without spaces.
Ghostty retains upstream's pinned source fetch, CPU baseline, and source/system
cache environment overrides. Bazel does not provide the Windows SDK handoff.

CI should run the same commands, cache the cargo-xwin SDK separately from Cargo
artifacts, and inspect `target/bundle/agentworks-<native-platform>.tar.gz` for
`workers/windows-x86_64/agentworks-worker.exe`. No CI workflow is checked in.
Cross-linking and archive inspection do not exercise Windows runtime behavior;
run enrollment and terminal smoke checks on a Windows host separately. Service
installation uses platform folder names and `.exe` names, independent of ABI.

`scripts/windows-launch-test.sh [ssh options...] user@windows-host` checks the
Windows launcher, `scripts/remote-runtime/launch.cmd`, on a real Windows host.
It runs the launcher against stub `mise.exe` and `agentworks.exe` binaries
covering: a plain mise on PATH; a symlinked mise with an absolute or relative
target, a chain of links, and a dangling link; a `mise.cmd` shim; no mise; an unrunnable mise; the
WinGet package-folder last resort; and worker exit codes. The symlink cases need
an elevated session or Developer Mode and are skipped without one. It works
in a scratch folder under the remote `AppData\Local\Temp`, removes it afterwards
and installs nothing. `LAUNCH_CMD=<file>` tests another launcher. Unit tests in
`enrollment/windows.rs` check only the script's structure.

## Central MCP gateway

`npm run test:mcp-upstreams` starts isolated services and deterministic upstream
MCP servers. It covers stdio and authenticated Streamable HTTP, project scope,
approval denial/once/session, cancellation, live revocation, result fidelity,
credential isolation, remote workers, ordered regex permission rules, live draft
previews, invalid regex rejection, and the Settings screen. No model or API
credentials are needed. `AGENTWORKS_BINARY` selects an alternate service binary.

Configuration and current boundaries: [central MCP servers](MCP-GATEWAY.md).
