# Agent setup and configuration

[Documentation index](README.md) · [Quick start](../README.md)

Run commands from the repository root.

## Real agents

By default, Claude and Codex reuse the **existing agent sign-in on the host**. Run Agentworks as the same OS user that runs the CLIs. It inherits their normal credential locations (including any existing `CODEX_HOME` or `CLAUDE_CONFIG_DIR` override), without copying tokens or starting a new login flow.

If a sign-in has expired, refresh it through `codex login` or Claude's `/login` command on the host, then try a new session. The browser never asks for account credentials. Default mode clears API-key overrides in the child environment so an unrelated key does not change the intended account/billing path.

API keys are optional. To explicitly use them instead, provide `ANTHROPIC_API_KEY` for Claude or `CODEX_API_KEY` / `OPENAI_API_KEY` for Codex and start with:

```bash
AGENTWORKS_AUTH_MODE=api_key mise exec -- cargo run --locked
```

Only this explicit API-key mode isolates provider configuration/authentication under `.agentworks/claude` and `.agentworks/codex`, keeping it separate from the host CLI login store.

**Claude** and **Codex** run the [Rust Claude](RUST-CLAUDE-ACP.md) and
[Rust Codex](RUST-CODEX-ACP.md) ACP bridges built into the binary (provider IDs
`claude-rust` and `codex-rust`). They need a native `claude` or `codex` executable on
PATH (or `CLAUDE_CODE_EXECUTABLE` / `CODEX_PATH`) and no Node or npm adapter. Each
shares the host CLI sign-in.

The npm adapters (`claude-agent-acp` and the vendored `codex-acp`) have been removed.
Sessions, automations and settings saved under their old provider IDs, `claude` and
`codex`, keep those IDs and run on the Rust bridges, which read the same native
history. Default models saved for the old IDs carry over to the Rust harnesses.
Forking an old session into a Rust harness hands over its transcript.

Settings → Harnesses groups each harness's defaults (model, permission mode) and a
**Show in the new session picker** switch. A hidden harness keeps its ID and its
existing sessions; it is only left out of the new-session and automation pickers. The
picker lists harnesses you used most recently first (remembered in this browser).

The Rust Codex bridge attaches cached subscription windows to genuine context usage events. The usage display preserves each window's source observation time separately from context. No extra account queries or polling are performed; quotas appear after native push notifications and a genuine usage event. See the [metadata contract](CODEX-SUBSCRIPTION-QUOTA.md).

To check the ACP handshake without making an inference request:

```bash
mise exec -- cargo run --locked -- --probe demo
mise exec -- cargo run --locked -- --probe claude
mise exec -- cargo run --locked -- --probe codex
```

Probes report negotiated capabilities/authentication methods only. A successful probe does not prove inference access or complete provider behavior. Actual prompts consume provider usage.

## Models, commands, skills, and settings

In **New session**, choose a directory and harness, then click **Load models**. This starts a temporary ACP session to discover the harness’s advertised models without sending a prompt. Select a model before creating the session; it is applied before the first turn. The session toolbar also allows changes while idle. OpenCode stays restricted to its advertised free models.

The sidebar’s **Settings** button saves default model IDs per harness and allowed root directories on this host. Each root has its own input row; use **Add root** or its remove button to edit the list. Each harness has a **Load models** button to populate model-ID suggestions using the first currently allowed root. Save root changes before discovering models in a newly added directory. Blank defaults use the harness configuration. A session can explicitly select **Harness default** to override a saved default. Missing/stale model choices fail visibly instead of silently choosing another model.

New Claude sessions default to the adapter's normal **Auto** permission mode. Settings → **Claude default permission mode**, beside the Claude model default, can save Auto, Default, Accept edits, or Plan (`claudeDefaultPermissionMode` in the catalog; an absent value means Auto). The choice is captured for new Claude sessions only, then requested after the adapter advertises it and confirmed before the initial prompt. If unavailable, the adapter's current mode is retained with an explanation in Session options. Rejected or unconfirmed selections stop initialization before any prompt. Existing sessions, native reconnects, Codex/OpenCode defaults, and controller grants retain their existing behavior.

Settings live in the catalog (`AGENTWORKS_CATALOG_PATH`, or `.agentworks/dev/catalog.json` for development runs) and survive restart. Before roots have been saved, `AGENTWORKS_ROOTS` (or the startup directory) supplies the defaults; saved roots take precedence thereafter. Changes apply to new sessions and model discovery; existing sessions retain their cwd/model and file gateway. Roots control which directories can be selected, not the tool sandbox or agent permissions.

The **Notifications** bell opens a persistent workspace inbox on every page. Alerts remain until dismissed and link to the relevant session or automation; opening an alert does not dismiss it. The tray needs no browser permission.

Settings → **Notifications** offers an immediate-save opt-in for turn completion, approvals/questions and failures across sessions. Click **Allow notifications in this browser** to request permission, then **Send a test notification** to check display. Permission is never requested automatically. Trusted HTTPS or HTTP localhost/loopback is required; ordinary HTTP LAN/VPN addresses cannot use this feature. Root-hosted TLS proxies can derive the public origin from overwritten `X-Forwarded-Proto` and `X-Forwarded-Host` headers; keep the backend private. See [setup, permission flow and limitations](NOTIFICATIONS.md). Delivery requires an open, connected tab; mobile/background push is not implemented.

Use **/ Commands & skills**, or type `/` or `$`, to browse the session’s ACP-advertised commands. Picking one inserts it into the composer; sending executes it through the harness. Claude skill/command names use `/name`; Codex advertises skills as `$name`. The harness discovers skills using its own host/project configuration and session directory. This list is retained across browser reconnects. Only advertised ACP commands are offered; the full terminal CLI command set is not guaranteed in chat mode.

Type `@` anywhere in the composer (at the start or after a space) to fuzzy-search other non-archived sessions in the same project; ↑/↓ moves, Enter or Tab inserts `@session-title`, Escape dismisses. When you send, each recognized mention becomes a link such as `[@session-title](agentworks://sessions/<id>)`. Agentworks MCP tools that take a session (`send_message`, `get_completion`, `prompt_session`, `cancel_session`) accept that URI or a bare ID, and `list_sessions` returns both, so agents can pass the URI through unchanged. Messages work the same way: `read_inbox` and `send_message` return `agentworks://messages/<n>` (plus sender/recipient session URIs), and `read_message`, `acknowledge_message` and `replyTo` accept either that URI or the number. `read_message` returns one message in full and acknowledges it when you are the recipient. Set `expectReply` on `send_message` to be woken by the recipient's first reply. The agent still needs Agentworks communication access to actually message the peer.

The **Usage** button runs Claude’s `/usage` or Codex’s `/status` in the current session and displays its output in the transcript without replacing a draft. Verified with existing personal sign-ins: both returned 5-hour and weekly quota percentages and reset times. Claude also returned request/session totals. These are account-level subscription limits shared with other clients, not exact per-session message counts; availability depends on the harness/account. No inference prompt is needed for these two installed adapter commands. The [quota dashboard](DASHBOARD-QUOTA-REFRESH.md) displays retained observations without background provider polling.

An opt-in check initializes both signed-in harnesses, selects advertised models, and runs their local usage commands:

```bash
AGENTWORKS_URL=http://127.0.0.1:4318 npm run test:capabilities
```

## OpenCode free-model testing

OpenCode has native ACP support, so no npm adapter is required. Install `opencode` on the host (the tested version here is `2.0.26`), or set `AGENTWORKS_OPENCODE_PATH` to its executable. Select **OpenCode** when creating a session; it uses the free models unless you choose a model provider under **Model & role**.

Agentworks reads the model options advertised by OpenCode and offers the `opencode/*-free` entries plus Big Pickle in the session's model picker. It explicitly selects one before accepting a prompt and restricts picker changes to that advertised free list. Available models, free status, and limits can change; this is not a permanent pricing guarantee. See [native ACP support](https://docs.opencode.ai/docs/acp/) and [current OpenCode free models](https://opencode.ai/v2/docs/console/models/#free-models).

OpenCode runs with isolated XDG data/config/cache/state under `.agentworks/opencode/`. The app does not import your existing OpenCode login/configuration. No API key was required for the tested Big Pickle prompt.

### OpenCode with a managed model provider

A new OpenCode session can use an **OpenAI-compatible** profile from **Settings → Model providers** in place of the free models: choose it under **Model & role → Model provider** (the default is **OpenCode free models**). The profile must be enabled for the session's host. Subscription profiles (Claude, ChatGPT) are Goose-only and are not offered.

At each start Agentworks gives OpenCode a generated config through `OPENCODE_CONFIG_CONTENT`. It defines one provider, `agentworks`, for the profile's base URL, and turns off OpenCode's built-in providers, so the session offers only the profile's models, named `agentworks/<model>`. The config names the key as `{env:AGENTWORKS_OPENCODE_PROVIDER_KEY}`; the key itself is only in that variable, and remote workers receive it over the worker link without saving it. Like Goose's `OPENAI_API_KEY`, the variable is visible to commands the agent runs. OpenCode expands `{env:…}`/`{file:…}` references in its config text, so model IDs and URLs containing braces are dropped or refused.

OpenCode only accepts models its config lists. Each start lists the endpoint's current `/models`; if that fails, the last cached list plus the session's saved model are used, so an unreachable model listing does not block a resume. A project's own `opencode.json` still applies, as with free models.

Not yet supported for OpenCode profiles: a saved default provider, changing a session's provider, router candidates, automations, and importing existing OpenCode sessions with a profile. Remote hosts need a worker that advertises `opencodeModelProviders`. Tested with OpenCode 2.2.7; `tests/opencode-model-providers.spec.mjs` covers local and fake-SSH remote sessions against a loopback fixture.

An opt-in real model check sends one short prompt in an empty test directory:

```bash
AGENTWORKS_URL=http://127.0.0.1:4318 npm run test:opencode
```

To include the native session/model-picker browser check without inference:

```bash
AGENTWORKS_TEST_OPENCODE=1 npm run test:browser
```

## Session permission modes

Session permission modes advertised by the native harness appear beside the model picker while idle. Selecting Auto uses the harness's own review policy, and confirmed selection persists across reconnects. Unsupported modes remain hidden; any model-dependent fallback is shown as reported by the adapter. `GET /api/sessions/{id}/permission-mode` reads the configuration; `POST` with `{"mode":"auto"}` requests an advertised mode only while idle. This does not change Agentworks controller grants or automatically retry interrupted turns. Isolated acceptance: `PLAYWRIGHT_BROWSERS_PATH=$PWD/.cache/browsers node scripts/permission-modes-smoke.mjs` (set `AGENTWORKS_TEST_BINARY` to a built executable if needed).

## Goose · embedded

Goose is linked into the Agentworks binary and runs through its `goose-acp` entry point. Use **Settings → Model providers** to add an OpenAI-compatible connection once and choose its **Available on hosts**, then select it when creating a Goose session. Host environment configuration remains available. See [embedded Goose setup](RUST-GOOSE-ACP.md) for OpenAI-compatible endpoints, storage, remote execution, and verification.

## Agentworks harness (experimental)

Agentworks' own minimal coding agent (`crates/agentworks-harness`), in the vein of Freehand and mini-harness: a short system prompt, a shell tool (bash, or PowerShell on Windows), append-only history, and a meter line after each model call showing context, tokens, cache use, cost and elapsed time. It is built into the binary and runs through its `harness-acp` entry point, so there is nothing to install. Models are reached through [Rig](https://github.com/0xPlaygrounds/rig) (`rig-core`, pinned), behind the harness's own `ModelPort` trait.

When creating a session, choose a **ChatGPT** model provider from Settings → Model providers. Each turn then asks the server for a fresh access token, and the model picker lists the ChatGPT plan's models. Alternatively, choose host environment configuration: the picker then lists the models of every provider whose API key is set on the host, such as `ANTHROPIC_API_KEY` or `OPENAI_API_KEY`, named `vendor/model`. With an **OpenAI-compatible** provider, the picker lists the endpoint's `/models` (or the provider's default model if the list cannot be read), and requests use Chat Completions at its base URL with its key. The context window each model reports (`context_length`, or vLLM's `max_model_len`) drives the meter and compaction. Claude Code providers are refused for now. Reasoning effort is a second session option. The model and effort chosen are saved in the session file and restored when the session loads, as long as that model is still offered.

**Quota, forking and switching provider.**
- **Quota:** with a ChatGPT provider, the harness reads the subscription limits ChatGPT reports in its response headers and passes them on with its usage updates. Agentworks shows them per provider as "Agentworks harness · <provider>".
- **Forking:** each reply has a stable id. A fork on the same host, harness and provider is native: the child session's history is the parent's up to and including the reply forked at. Replies saved before ids existed fall back to Agentworks' transcript fork.
- **Switching provider:** **Change model provider…** moves a session between ChatGPT providers, OpenAI-compatible providers and host environment keys, while idle or after a failed startup. The harness keeps its own history, so nothing is lost: it restarts with the new provider, loads the same session, and selects the chosen model.

**Retries and compaction.** A transient provider failure (a rate limit, overload or dropped connection) is retried up to 5 times. Each retry waits as long as the provider asks, or otherwise 2, 4, 8, 16 then 32 seconds, never more than 2 minutes, and is shown as a notice. Before a request, once the previous one used 85% of the model's context window, the harness compacts: the model summarizes all but the last 6 items into one summary item, never separating a tool call from its result. A request the provider rejects as too long is compacted the same way and tried once more.

Sessions are JSONL files under `.agentworks/harness/sessions/`, or under `AGENTWORKS_HARNESS_HOME`. Each file starts with the session's id and working directory. Assistant replies keep the provider's native items, so encrypted reasoning replays exactly after a restart. The session id is also the prompt-cache key, so a resumed session keeps its cache. Loading a session replays it; listing filters by directory. Cancelling kills the running command's whole process group. Calls a cancelled turn left open are answered as cancelled before the next turn.

**Roles.** The harness accepts ACP system prompts. Roles and the shared session context are appended to its own prompt, or replace it in override mode.

**Project instructions and skills.** When a session opens, the harness reads instruction files once. The first is its home's `AGENTS.md`. Then, for each directory from the project root (the nearest `.git`) down to the working directory, it reads that directory's `AGENTS.md`, or its `CLAUDE.md` when there is no `AGENTS.md`. Skills use the Agent Skills format (a directory with a `SKILL.md` whose frontmatter gives `name` and `description`). They are found in `.agents/skills` and `.claude/skills` from the working directory up to the project root, then in the harness home's `skills`, `~/.agents/skills` and `~/.claude/skills`; the nearest skill with a name wins. The system prompt lists each skill, and the model reads one with the shell when a task matches. Each skill is also offered as a slash command: `/name text` sends its instructions with the request. Files that are skipped are reported at the start of the next prompt. Edits take effect in the next session.

**Context tool.** The model manages its own context with a `context` tool. `list` shows the earlier items with their sizes. `trim` replaces tool outputs it no longer needs with a marker. `summarize` replaces a range of earlier items with its own summary, which is compaction on demand. Edits only reach items before the reply that makes them, and they never separate a tool call from its result. The history file is rewritten atomically. Each edit makes the provider re-read the conversation from the first edited item.

**MCP servers.** The servers a client passes in `mcpServers`, stdio or streamable HTTP, connect when a session opens or loads. That includes Agentworks' own server. Their tools reach the model as `mcp__<server>__<tool>` and appear as `server · tool`. A server that fails is reported at the start of the next prompt; it does not fail the session.

**Background work.** A shell command with `background: true` runs as a task. Its output goes to a log file under the session's `.tasks` directory, with no timeout. The `agent` tool hands a self-contained task to a subagent with a fresh context and the same model and tools, in the foreground or as a background task. The model is told once, before its next request, when each task finishes, even after the turn that started it has ended. A `tasks` tool lists, waits for, reads and stops tasks. Agentworks shows tasks in Background jobs through the AIR `asyncTasks` extension and can stop them from there. Closing the session stops its tasks.

**Live output.** When the client advertises `_meta.terminal_output_delta` (Agentworks does), a shell call is shown as a terminal, as with the Claude bridge. Its output, stdout and stderr together, streams into the call as it arrives, gathered into batches every 100 ms or 8 KiB. The call ends with its exit code instead of a second copy of the output. A timeout or a failure to start is added to the terminal. A background command streams into the call that started it until the task ends. Live output stops after 1 MiB per command; the command goes on, and the model still sees its usual bounded output.

**Limits.** These bound the harness's memory and disk use; they are not a sandbox.
- A foreground command's `timeout_secs` is clamped to 1 second to 24 hours (default 120 seconds). Longer work runs with `background: true`.
- Only the first and last 64 KiB of each output stream are held, and the conversation keeps at most 30,000 characters of it.
- A background task's log keeps its first 4 MiB; later output is read and discarded. Its result shows the last 8 KiB.
- A session keeps at most 32 finished tasks and 64 MiB of their logs. The oldest are pruned first, starting with those the model has already been told about, and their logs are deleted.
- Logs left by an earlier process are deleted when the session opens again, and closing a session deletes its logs.
- `tasks output` reads only the end of the log.
- At most 8 tool calls from one reply run at once, and at most 16 background tasks per session.

**Images.** Image attachments reach the model with the prompt: up to 8 per prompt, about 20 MB each. They are saved in the session file and replayed when the session loads. A model the catalog knows cannot read images refuses them up front. For an endpoint model, the endpoint decides.

Shell commands run as a process tree, a process group on Unix and a job object on Windows, so cancelling, a timeout or stopping a task kills everything the command started. Not yet: permission prompts (commands run without asking). For a quick check outside Agentworks, the crate's development CLI runs one turn in a terminal with keys from the environment: `cargo run -p agentworks-harness -- --model anthropic/claude-sonnet-5-5 --session /tmp/s.jsonl "prompt"`

## Antigravity (official ACP)

Install the official Antigravity CLI on each execution host and sign in once with `agy`. Select **Antigravity** when creating a session. Agentworks launches `agy acp`, reuses the native credential store, and saves the ACP session ID for resume. No conversation ID scraping is needed. Set `AGENTWORKS_ANTIGRAVITY_PATH` to select another CLI executable; remote hosts need an updated Agentworks worker.

This harness uses your cached Antigravity account even when Agentworks is configured for API-key authentication for Claude/Codex. Inherited `GEMINI_API_KEY` and `GOOGLE_API_KEY` values are cleared for this launch. Models and thinking levels come from the ACP server. Agentworks roles and shared session instructions use the advertised `_meta.antigravity.systemPrompt.append` extension on new, load, and resume requests. This appends text to Antigravity's instructions; it does not replace them. A saved role fails to open if the adapter no longer advertises append support.

Quota comes from the installed CLI's native `agy --print /usage --output-format json` command, which reports zero model turns. Agentworks reads its structured `command.data.groups[].buckets[]`, never the display text or model-generated prose. Remaining fractions, reset times, and query observation times appear in the composer and shared dashboard account card. Reads run on session start/resume, after completed turns, or **Refresh quota**, coalesced per host for 30 seconds; failures preserve the last report and its age. This path queries account quota and does not send an ACP prompt or estimate quota from token counts. It reports all quota groups even if some models are unavailable to this ACP client. Remote quota reads require an updated worker advertising `antigravityQuota`. Sign-in UI remains unwired; use the native CLI login.

Google's current [ACP setup guide](https://antigravity.google/docs/ide/extensions/acp/) recommends `agy acp`. The [ACP registry](https://github.com/agentclientprotocol/registry/blob/main/antigravity-acp/agent.json) also distributes a standalone server; this integration uses the installed CLI rather than downloading a separate server.

Opt-in integration check: `AGENTWORKS_TEST_BINARY=/path/to/agentworks node scripts/antigravity-acp-smoke.mjs`. Add `--role` to verify the system-prompt extension with real Gemini replies before and after resume, or `--prompt` to verify real Gemini replies and preserved conversation context after suspend/resume; this consumes account usage. The check uses isolated Agentworks state and port 4461.

Verified with installed Antigravity ACP/CLI 1.4.12. The system-prompt metadata and structured quota output are native extensions rather than stable ACP fields; capability checks and strict command validation fence unsupported versions. See Google’s [quota command guide](https://antigravity.google/docs/cli/commands/usage/). Automated coverage: `node --test tests/antigravity-usage.test.mjs` and `playwright test tests/antigravity.spec.mjs`.

Antigravity ACP 1.5.5 advertises **Default**, **Accept edits**, **Auto**, and **Plan** through its native session mode/config APIs. Choose an advertised value in **Session options → Session permission mode** while idle. The confirmed selection is saved and reapplied on resume; **Restart harness** picks up an upgraded CLI and newly available modes. Older CLI versions may advertise none. Auto approves edits and safe commands while retaining review for irreversible actions; it is distinct from bypassing permissions.

The composer quota display follows the selected model: Gemini 4 Argon uses the separate reported `gemini-argon-wtu-weekly` bucket, Gemini 3.8 Flash uses `gemini-weekly` and `gemini-5h`, and the current Claude Opus/Sonnet 5.5 and GPT-OSS 120B catalog uses `3p-weekly` and `3p-5h`. The native quota command does not expose model IDs per bucket, so these are explicit mappings for the verified catalog and Pro account rather than a generic protocol guarantee. Missing buckets or unknown model IDs show mapping unavailable instead of an unrelated quota. All account groups remain visible on the dashboard. No model request is needed to switch the display.

Antigravity's ACP server is part of the installed `agy` executable. Agentworks launches that executable from PATH (or `AGENTWORKS_ANTIGRAVITY_PATH`); it does not install or update a separate registry package. Manage the CLI on each execution host: `agy update` requests an update, and Google's CLI also has a background self-updater. After an update, **Restart harness** starts the new executable and resumes the saved conversation. Existing harness processes continue running their loaded version. To manage updates manually, Google documents `AGY_CLI_DISABLE_AUTO_UPDATE=true`; Agentworks does not set it. Agentworks's quota mapping and extension integration are maintained in this repository. See [Google's updater documentation](https://antigravity.google/docs/cli/troubleshooting/#resolve-self-updater-locks-and-failures).

## Hermes (official ACP)

Two opt-in harnesses run [Hermes Agent](https://hermes-agent.nousresearch.com/docs) through its own `hermes acp` server. Both are off by default: switch them on in **Settings** to offer them in the new-session picker. Both are local only, so remote workers neither offer nor start them. Agentworks finds `hermes` on PATH, or at `AGENTWORKS_HERMES_PATH`.

- **Hermes · System** (`hermes`) uses your own Hermes home (`HERMES_HOME`, or `~/.hermes`) untouched. Sessions share your Hermes memory, skills, sign-in and session list, and Agentworks never writes that home's config.
- **Hermes · Managed** (`hermes-managed`) uses a home Agentworks owns at `<runtime root>/.agentworks/hermes`. Before each launch, Agentworks sets `auth.adopt_external_logins: false` and `gateway.unmanaged_idle_exit_seconds: 60` there with `hermes config set` if they are missing, and leaves the rest of the file alone. Sign it in once from **Settings → Harnesses → Hermes · Managed → Sign in**, which runs `hermes auth add <provider> --no-browser` in that home in a terminal on the page, or from a shell with `HERMES_HOME=<runtime root>/.agentworks/hermes hermes auth add openai-codex --no-browser`.

Each Hermes section in Settings shows the home it uses, which providers it is signed in to (from `hermes auth list`), and whether it borrows the Claude and Codex CLI logins. Checking never creates the managed home.

Hermes can't be pip-installed: its packaging refuses wheel builds outside Nix. Use the shell installer, Docker or Nix from the [installation guide](https://hermes-agent.nousresearch.com/docs/getting-started/installation).

Hermes borrows the Claude Code and Codex CLI logins by default (`auth.adopt_external_logins: true`). Their refresh tokens are single-use and rotate, so a Hermes refresh can log out the Claude and Codex sessions Agentworks runs on the same account. The managed home turns borrowing off. For the system entry, set `auth.adopt_external_logins: false` in your own Hermes config and sign Hermes in on its own with `hermes auth add`.

`hermes acp` is only a viewer: one gateway daemon per Hermes home owns sessions, MCP connections and tool execution, and outlives the ACP process. Agentworks doesn't stop it. A gateway Hermes started on its own exits after `gateway.unmanaged_idle_exit_seconds` without clients (600 by default; 60 in the managed home). An installed gateway service keeps running. The first session against a cold gateway takes roughly 10–15 seconds to open; later ones open in about a second. A new Hermes home also provisions itself: on first use Hermes's package manager starts a detached background job that downloads Python and installs an environment into the home (about 750 MB with a source-checkout Hermes). Expect that once for the managed home.

Each session keeps its own working directory, and the Agentworks MCP server is registered per session, so sessions never share a token. Models (`provider:model` IDs), the **Edits** approval policy and reasoning effort come from standard ACP config options. Load, resume and fork are native, and history replay works after the gateway restarts. Roles aren't supported: Hermes advertises no system-prompt extension. Hermes names MCP tools `mcp__editor_<server>_<hash>__<tool>`, which tool cards show as-is.

Verified against Hermes Agent `main` (December 2026, release v0.23.6).
