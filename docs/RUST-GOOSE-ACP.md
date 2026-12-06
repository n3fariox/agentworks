# Embedded Goose harness

Choose **Goose · embedded** to run the linked Rust Goose runtime. Agentworks launches its own executable as `agentworks goose-acp` and connects through ACP stdio. Goose owns model requests, tools, approvals, and native conversation storage; Agentworks owns the interface, transcript, and subprocess supervision. No separate Goose executable, Node adapter, or desktop shell is required for its built-in coding tools.

## Configure a provider in Settings

Open **Settings → Model providers** and add a provider with a name, OpenAI-compatible base URL, optional API key, and default model. In its **Available on hosts** checkboxes, choose Local and any registered remote hosts that can use it. This is one provider record and one saved key, shared by those hosts. Offline hosts can be enabled before they reconnect; unchecking every host disables the provider for session use.

**Load models** and **Test connection** use the unsaved fields without saving or sending an inference request. The editor states which connected, enabled host runs the check. They query `/models`, confirming connectivity/model-list access rather than inference or tool-calling capability. Services without `/models` can still be saved with a manually entered model ID.

Click **Save provider** to save immediately. An empty API-key field keeps the saved key; **Remove saved API key** removes it. Keys are never returned in settings responses. New Goose sessions show only providers enabled for their execution host and use the selected provider's default model. **Host environment configuration** retains the original environment-based setup.

The profile ID is saved with each session and reused for discovery, execution, resume, same-host forks, and provider-history deletion. Disabling a host blocks new sessions, prompts, and resumes there; a turn already running can finish. Re-enabling it restores access to its saved conversations. A profile referenced by saved sessions cannot be deleted or have its URL changed. Names, default models, host assignments, and keys can be updated; existing sessions keep their selected model, and rotated keys apply when their harness next starts.

Profiles use OpenAI-compatible **Chat Completions** with an explicit request path, so Goose does not infer Responses routing from an OpenAI model name. Other native protocols remain available through host environment configuration.

The Agentworks server stores the canonical profiles and keys in `.agentworks/model-providers` beneath its runtime directory, overridden with `AGENTWORKS_MODEL_PROVIDERS_DIR`. `profiles.json` holds connection details and `hostIds`. API keys are [service credentials](SECRETS.md#service-credentials) (`provider:<id>`), encrypted with the secrets; keys an older version left in the plaintext `credentials.json` are moved there whenever secrets are unlocked. While secrets are locked, a provider's key cannot be read: sessions using it fail to start with an unlock message and start by themselves once secrets are unlocked, and saving a new key is refused. Authorized remote launches receive connection details and credentials over the SSH worker link for that process only; workers do not save the credentials. Workers must advertise `sharedModelProviders` support.

Each execution host keeps its native Goose state under `goose/<profile-id>` in that host's model-provider directory. Back up the server's provider store and session database, plus the native Goose state on execution hosts, to preserve resumes.

The settings API is `GET /api/model-providers` for all providers; an optional `hostId` query filters the list by availability. `POST` accepts `operation` equal to `save`, `delete`, `test`, or `models`. Save/test/models accept `profile` with optional `id`, `name`, `baseUrl`, `defaultModel`, `hostIds`, optional `apiKey`, and optional `removeKey`. Omitted `hostIds` defaults to Local for compatibility; an empty array disables all hosts. Test/models can instead take a saved `id`, with a `hostId` query selecting the enabled execution host. Delete takes `id`. Session creation and `/api/models` accept `modelProvider` with the shared profile ID. Responses return `keyConfigured` instead of a credential. Provider changes save independently of the global Settings button.

Goose automations can optionally select a profile (`modelProvider` on `POST`/`PUT /api/automations`). It must exist and be enabled on the definition's host when saving, and is saved in the definition. Omitting it, including on `PUT`, keeps host environment configuration exactly as before. Each run, manual or scheduled, re-checks that the profile still exists and is enabled on the host. If not, the run is refused with a 409 (scheduled runs are recorded as `skipped`) and never falls back to the host environment. `GET /api/automations` adds `modelProviderStatus` for bound definitions: `available`, the profile `name`, and `keyConfigured` when available, or a `detail` reason. `keyConfigured` only means a key is stored; whether the provider accepts it is known only when a run contacts it. A profile referenced by an automation cannot be deleted. Native-history imports continue using host environment configuration.

## Configure a provider through the environment

Set Goose's provider configuration on the machine that executes the harness. For an OpenAI-compatible Chat Completions service:

```bash
GOOSE_PROVIDER=openai \
GOOSE_MODEL=your-model-id \
OPENAI_BASE_URL=https://your-provider.example/v1 \
OPENAI_API_KEY=your-api-key \
npm start
```

The service must support the model's tool calls and streaming format. Responses-only providers need corresponding Goose endpoint configuration. Other providers can use Goose's provider-specific environment variables or configuration file.

Agentworks preserves Goose's provider environment regardless of `AGENTWORKS_AUTH_MODE`. That switch continues to control Claude/Codex authentication. Keys are inherited by the child and are not stored in session records or sent to the browser. Provider setup errors appear when discovering models or starting a session.

With host environment configuration, application-launched Goose defaults to `.agentworks/goose` beneath the runtime directory, with `config`, `data`, and `state` subdirectories. Set `GOOSE_PATH_ROOT` to an absolute directory to choose a different store, including an existing Goose profile. Retain this store with the Agentworks database so saved conversations can resume. Direct `agentworks goose-acp` invocation follows Goose's own path defaults unless `GOOSE_PATH_ROOT` is set.

Remote workers include Goose in their available harnesses because it is linked into the worker binary. Managed profiles use the provider configured in Agentworks and must enable that host. Host environment configuration uses credentials and endpoints on the remote host; server environment variables are not forwarded.

## Dependency choices

Goose is pinned to revision `2b17adc33a7176e701c2fef9578a5fc5834ea89a`. Only the `rustls-tls` feature is enabled; optional telemetry, GPU inference, voice, scheduler, and desktop tooling are disabled. Rust 1.94.1 or newer is required.

The full Goose runtime has no stable public Rust API. The entry point uses a small ACP compatibility bridge around its server and public session APIs. Agentworks retains ACP SDK 3.4.0 and schema 1.12.0 through local source copies; Goose uses its original SDK 2.2.0 and schema 1.9.1. The local schema source allows Cargo to resolve both exact schema pins without changing either protocol implementation. See [vendoring notes](../vendor/ACP-SOURCES.md).

Both runtimes link SQLite. Agentworks uses rusqlite 0.39.0 to share `libsqlite3-sys` 0.37 with Goose's SQLx 0.9 and avoid conflicting native SQLite libraries. Database formats and application schemas are unchanged.

Agentworks advertises ACP system prompts in append mode and native forks through its compatibility bridge. Role instructions and shared Agentworks context occupy one managed entry in Goose's system prompt extras, replaced on each new/load/fork so reconnects do not duplicate instructions or retain a parent's session identity. Non-text content and unsupported prompt modes fail before changing native state; override mode is not advertised.

Same-host, same-profile automatic forks copy Goose's native session, retain its configuration and conversation metadata, and trim the child through the selected message ID before activation. Exact IDs avoid timestamp collisions. Missing or invalid boundaries fail rather than including newer history. The parent is unchanged; the child retains its role snapshot and resumes independently. Cross-host/profile forks and explicit transcript/summary forks continue to use carried context.

Goose capabilities determine the remaining lifecycle and model controls. Provider-specific subscription quotas and native CLI history imports are not implemented for Goose.

Foreground Goose subagents appear in separate `Sub:` tabs with their replies, tool activity, and running or final state. The parent waits for its children before continuing. Approvals retain Goose's existing forwarding through the parent; messages and Stop target the main agent. Browser reloads retain recorded child activity, and native session loads replay child transcripts from Goose's store. Older child histories without a recorded outcome show Idle. Nested delegation is not supported.

### Background subagents

`delegate` accepts `background: true`. The tool returns at once and the parent keeps working while the child runs in its own `Sub:` tab, exactly as a foreground child does. When the child finishes, its result is added to the parent's conversation as a message only the model sees, at the next point between model calls, and the parent continues from it. If the parent finishes its reply while children of that turn are still running, the turn stays open until the next child finishes (or a steering message or an ended background job arrives), so the result always reaches the model. The session therefore shows as running until every background child has reported. Approvals from a background child are forwarded through the parent, as for foreground children; while the parent itself is mid-request, a forwarded approval appears when that request returns.

Background children belong to the turn that started them. **Stop** cancels them with the turn, and the model is told which ones did not finish. A running background child cannot be resumed with `delegate` until it has reported. `GOOSE_MAX_CONCURRENT_SUBAGENTS` (default 5) limits running background children separately from foreground ones; further delegations wait for a free slot.

### Background jobs

`shell` accepts `background: true` for servers, watchers and long builds or test runs. The command starts at once with stdout and stderr appended to one output file in a private temporary directory, and the tool returns the job ID and that file's path. `job_status` lists the session's jobs, or reports one job's state, exit code, runtime and last output lines, optionally waiting up to 600 seconds for it to exit. `job_kill` stops a job and its child processes. While jobs run, each model request carries a short note listing them.

Jobs outlive the turn, and the turn does not wait for them. When a job exits, the model is told (command, exit code, runtime, output file and the last 20 output lines) at the next point between model calls. A job that exits while the session is idle is reported at the start of the next turn; it does not start a turn by itself. Stop does not end jobs.

The bridge reports jobs through the [Background jobs](BACKGROUND-JOBS.md) AIR `asyncTasks` extension when the client advertises it, as Agentworks does, so they appear in the Background jobs panel with their output file and can be stopped individually there. A job's spawn is sent after its launching tool call's final update, so the tool card precedes the job. A job started by a subagent is reported on that child session and can be stopped through the root.

Jobs end with the harness process. Each Unix job leads its own process group, which the supervisor's signal to the harness group does not reach, so a small `/bin/sh` watchdog joins the job's process group and holds a pipe from the harness. When that pipe closes, however the harness exits (including SIGKILL), the watchdog kills its own group. Because it is a member, the group's ID cannot be reused for another group while it waits, even after the job's shell has exited. When a job ends normally the harness kills the watchdog instead. If the watchdog cannot start, the job is stopped and `shell` returns an error. On Windows, each job's Job Object ends its process tree when the harness exits. Job records and outputs are not kept across harness restarts.

## Verification

```bash
npm run build
target/debug/agentworks --probe goose
npm run test:goose
npm run test:goose-subagents
npm run test:goose-background
```

The smoke test uses a temporary server provider store and remote conversation store, a project, a database, and a loopback OpenAI-compatible fixture. It exercises shared provider/key management, host assignment and revocation, keyless isolation, model discovery without inference, streamed replies, a built-in shell permission request and execution, process restart with native conversation loading, cancellation, role persistence, exact native forks and profile-bound remote execution through a fake SSH worker. It does not use a paid provider. Set `AGENTWORKS_GOOSE_TEST_PORT` to change its default port 4497, or `AGENTWORKS_TEST_BINARY` to select another built binary.

Provider settings and session selection have desktop/mobile browser checks: `npx playwright test tests/model-providers.spec.mjs`.

The subagent browser suite uses the linked Goose harness and a loopback model fixture on port 4498. It checks concurrent children with colliding tool IDs, streamed replies, approvals, failure/cancellation, browser reload, process restart, native child replay, and clients without subagent support. It requires Playwright Chromium and accepts `AGENTWORKS_TEST_BINARY`.

The background suite (port 4495, `AGENTWORKS_GOOSE_BACKGROUND_TEST_PORT`) uses the same kind of fixture. It checks that a background child runs while the parent replies, forwards its approval while the turn is held, and continues the turn with its result; that Stop cancels a background child; that a background job outlives its turn, is reported in the Background jobs panel and reaches the next turn after exiting while idle; stopping a job from the panel; and that stopping the service ends running jobs.
### Default provider/model combination

**Settings → Harnesses → Goose** pairs a **Default model provider** with an optional **Default model** override. Model discovery and cached suggestions use that selected profile. Leave the model blank to use the profile's own default. Save applies the combination to new sessions only; changing the provider clears the model override so an ID is not accidentally reused with another provider.

The new-session **Model & role** section starts with this combination and allows either part to be changed. Choosing another profile uses that profile's default, not the saved combination's model. When the saved default profile is unavailable on the chosen host, the picker explicitly notes that host environment configuration is used instead; the saved profile’s model override is not applied.

Settings/status expose `defaultModelProvider` (profile ID or null); `defaultModels.goose` is its optional model override. Session API callers that omit `modelProvider` inherit the saved default only when it is authorized for the selected host, otherwise using host environment configuration without the saved profile’s model override. Explicit unavailable profile selections still fail authorization; explicit `modelProvider: null` selects host environment configuration. An explicit session model wins over all defaults.

### Change an existing session's provider

For a Goose session already bound to a managed **OpenAI-compatible** profile, open **Session actions → Change model provider…**, choose an enabled profile and model, then **Apply & restart**. The same Agentworks session, native Goose conversation, transcript, workspace, role and grants remain in place. No prompt is sent by applying the change. Subsequent turns send the existing conversation to the selected endpoint, so choose a provider you trust with that history.

Changes require an idle session without queued inputs, approvals, continuations or unfinished asynchronous tasks. Host-environment and subscription-provider transitions are deliberately unsupported in this first implementation; they return an explicit error rather than falling back or creating a transcript-only replacement. Remote workers must advertise `gooseSessionBinding`; update older workers before changing a remote session's provider.

The API is `POST /api/sessions/{id}/model-provider` with `modelProvider` (required profile ID) and optional `model` (defaults to that profile's default). It validates host availability and readable credentials before stopping the harness. Success acknowledges a saved selection and restart request, not a successful inference request. Watch normal session startup/status events for completion.

The desired selection is durably saved before launching the replacement. A startup failure leaves the session stopped/error with that selection saved; there is **no automatic rollback or fallback**. Resume retries it, or Change model provider can repair the provider/model selection after a failed rebind. A server restart also retains the desired binding. A normal model-only change subsequently becomes the saved model for that binding.

Native history stays in its original profile store even after changing endpoints. Session state records `goose_store_profile` independently of the active `model_provider`, plus `goose_override_session_provider`, `goose_binding_model`, and a `goose_binding_pending` startup-verification flag. Only pending binding-startup failures allow error-state repair; later runtime errors must be explicitly resumed before another provider change. Back up that original store; its profile cannot be deleted while referenced by saved sessions. Same-profile native forks inherit the original store binding; native-history deletion also targets it. Removing the original profile's host assignment does not revoke access to a session now using a different active profile—the active profile controls authorization.

The embedded bridge explicitly updates the saved native provider/model before loading a rebound session, without replacing its conversation. It is opt-in per managed subprocess, and only for the supported OpenAI-compatible transition. Connection details and secrets retain their existing server-to-worker-only transport; the storage override contains only a profile ID, never a path supplied by the browser.

Regression checks use the real embedded harness and local streaming fixtures: `tests/goose-provider-change.spec.mjs` covers the UI, endpoint/key isolation, native history continuity, model persistence, real server restarts, failed startup/recovery, same-profile native forks, original-store deletion and fake-SSH remote execution. No paid provider is used.
