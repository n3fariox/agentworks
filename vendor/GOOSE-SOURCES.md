# Embedded Goose source

`goose-1.61.1` is the Goose crate from https://github.com/aaif-goose/goose at tag `v1.61.1` (revision `66a0e6ce7c1cbe7da735779adcbf2035144f2906`). Its Apache 2.0 license is included. The rest of the Goose crates (`oi-kit-*`, `goose-acp-types`, `goose-acp-macros`) remain pinned Git dependencies. Upstream renamed `goose-agent`, `goose-providers` and their siblings to `oi-kit-*` in 1.57–1.61.

The manifest resolves upstream workspace package/dependency defaults explicitly and points sibling crates at the same Git revision, so this snapshot builds independently of the upstream workspace.

`agentworks-goose-acp` and `agentworks-worker` pin `rmcp` to the version upstream's lockfile resolves (3.11.0 for this tag), because the bridge and Goose share its types.

The Codex provider includes embedding hooks for retrieving a Codex access token per request, an optional host-supplied inference endpoint, and observing response headers. Without these hooks, Goose retains its upstream authentication and response handling. Agentworks registers the hooks before constructing its ACP server. The callback and refresh-token store are owned by Agentworks, and workers obtain only access tokens over their existing ACP transport. No worker OAuth credential file is required.

The response observer exposes subscription quota headers, including model-specific limit families, to the Agentworks ACP bridge. The bridge attaches `_codex/subscriptionLimits` metadata to Codex session usage updates using the same versioned format as the other Codex harnesses. Missing headers retain the original field values and observation times; invalid values clear the affected fields. No extra usage request is made. The existing Goose context/token reporting remains unchanged.

Both hooks are in `src/providers/chatgpt_codex.rs`. `goose-1.61.1/agentworks-managed-auth.patch` is that file's diff against upstream.

## Local patches

Carry these forward when the snapshot is updated, or drop them once upstream covers the behavior.

### Generation throughput

`src/acp/server.rs` forwards per-message output-token counts and API elapsed milliseconds as versioned `_agentworks/throughput` metadata on standard ACP usage updates. It skips missing timing, negative counts, and compaction. This works without Goose custom-notification support and preserves native context/cost values. Samples use message IDs so replay can deduplicate them. `server/load_session.rs` passes no sample for ordinary session usage refreshes.

### Foreground subagent observation

Goose 1.61.1 stores foreground child sessions but exposes their activity to the parent only as notices and forwarded decisions. Tool response metadata includes a child session ID; it does not announce ACP child sessions or stream their transcripts.

- `src/agents/agentworks_subagents.rs`, `services.rs`, `mod.rs`: an optional observer registered on the embedded service instance receives structured child start, activity, and terminal events. With an observer installed, native extension data at `agentworks.subagent.1` stores `running`, `end_turn`, `error`, or `cancelled` for replay. No model-visible history is changed.
- `src/agents/state_machine/ops_subagent.rs`, `subagent_handler.rs`: observe validated foreground children, including cached successful results, normal/error completion, and cancellation or panic cleanup. Child decisions continue through Goose's existing forwarding; the observer never answers them.
- `src/acp/server/agentworks_subagents.rs`, `server.rs`: expose registration and reuse native ACP message/tool conversion for the observer. Child usage and decision requests are excluded, avoiding duplicate usage or approvals.
- `crates/agentworks-goose-acp/src/subagents.rs`: the host negotiates `clientCapabilities.subagents`, sends modern ACP child announcements before activity, and replays directly owned native child histories on load. An interrupted stored `running` state becomes Cancelled; histories without an outcome remain Idle. Existing Agentworks runtime routing and tabs are reused.

`npm run test:goose-subagents` checks the real linked runtime with a loopback model fixture, including two children reusing tool IDs, approvals, live messages/tools, terminal states, native replay, restart, and clients without subagent support. Carry these hooks forward on upgrades; this patch adds no nested execution. Background execution is the next patch.

### Background subagents and background jobs

Upstream removed background subagents in aaif-goose/goose#12729 (they ran outside the state machine and were polled with `load`). Goose 1.61.1 has neither background delegation nor background shell commands. The patch adds both on top of the state machine, so delivery goes through ordinary operations:

- `src/agents/state_machine/agentworks_background.rs` (new): `BackgroundDelivery` (after `SteerOperation`) starts background children requested in the current turn through the existing `ForegroundSubagentRunner`, with the turn's cancellation token, forwards their decision requests, and appends finished child outcomes and ended jobs as one agent-only user message (operation note `agentworks_background.delivered`) whenever the conversation is between model calls (the turn's prompt, tool results, or a final reply). It also lists running jobs in the MOIM. `BackgroundHold` (before `StopHookOperation`, so turn-end operations see the result first) waits, when the model would end the turn while children of that turn run, for the next outcome, a queued steering message or an ended job. `finalize_cancellation` reports unfinished children as cancelled. A process-wide set of running background children lets `delegate` refuse to resume one.
- `src/agents/state_machine/mod.rs`, `src/agents/state_machine_builder.rs`: register the module and the two operations; `GOOSE_MAX_CONCURRENT_SUBAGENTS` is read once and applied to both foreground and background children.
- `src/agents/platform_extensions/summon.rs`: `delegate` accepts `background`, also with `resume`. Background results carry `agentworks_background_subagent: true` instead of `foreground_subagent: true`, so `SubagentOperation` ignores them.
- `src/agents/agentworks_jobs.rs` (new): the process-wide job registry (state, exit code, output file, launching tool call, delivered flag), an optional observer for the embedding bridge, `stop`, and `kill_all_now`.
- `src/agents/platform_extensions/developer/jobs.rs` (new), `mod.rs`, `shell.rs`: `shell` `background: true` starts the command through the existing `build_shell_command` and `ShellProcess` (own process group or Job Object) with output to a file, plus the `job_status` and `job_kill` tools. On Unix a `/bin/sh` watchdog joins the job's process group (pinning its ID against reuse) and kills that group when the harness exits without cleanup; a job whose watchdog cannot start is stopped and refused. `ShellParams` gains `background` (test literals in `src/hooks/mod.rs` and `tests/developer_shell_cleanup.rs` updated).
- `crates/agentworks-goose-acp/src/jobs.rs`: the bridge advertises AIR `asyncTasks` back when the client asks, reports jobs as `async_task_spawned` / `async_task_state_update` after the launching tool call's final update, and handles `_session/async_task/stop` for jobs of the root session or its subagents.

`npm run test:goose-background` exercises both features end to end with a loopback model fixture.

### ACP compaction updates

Upstream Goose reports compaction only as Goose custom status notifications ("Compacting the conversation...", "Compaction complete"), sent only to clients that opt into `_meta.goose.customNotifications`. Those notices carry no summary. The patch makes Goose send ACP `compaction_update` notifications, so Agentworks can show each compaction and its summary in the session log. No upstream issue or PR covered this when it was written (checked 2026-11-02, rechecked against 1.61.1 on 2026-11-26).

Since 1.57, compaction itself lives in the `oi-kit-agent` Git dependency (`oi_kit_agent::compaction::CompactionOperation`, in-band by default: the next inference writes the summary and a later pass harvests it). To avoid vendoring that crate, the patch wraps the operation in the vendored crate instead:

- `src/agents/state_machine/agentworks_compaction.rs` (new): `AgentworksCompactionReporter` delegates every `Operation` method, including the `/compact` command, to the wrapped operation and inspects its results. A new in-band request message is given its id early, and that id names the compaction until its harvest. Standalone compactions get a fresh id. The reporter emits system notifications carrying `{"compaction": {id, status, trigger, preTokens, postTokens, summary, error}}`. `in_progress` is emitted when the request is appended, `completed` when a `CompactConversation` effect appears (the summary is the agent-visible `compaction_summary` message), and `failed` when the result carries an error message or abandons a request left by an interrupted turn. `preTokens` is the provider-reported context size, or an estimate. `postTokens` estimates the compacted agent-visible history.
- `src/agents/state_machine/mod.rs`, `src/agents/state_machine_builder.rs`: register the module and wrap `CompactionOperation` with the reporter.
- `src/acp/server.rs`: notifications carrying that data are sent only as a `session/update` `compaction_update`, with token counts and trigger under `_meta["_goose/compaction"]`. Upstream's own compaction notices are unchanged, so these are not also forwarded as custom status messages. The update is built as JSON because Goose's ACP schema (1.9.1) predates compaction types. It is sent only when `clientCapabilities._meta["agentworks/compaction"]` is `true`. The Agentworks bridge (`crates/agentworks-goose-acp/src/lib.rs`) sets that flag when the client advertises `session.compaction`, because the older schema drops that field. `npm run test:goose` checks a manual `/compact` end to end.

Not covered: loading an existing session does not replay earlier compactions, and tool-pair summarization (aaif-goose/goose#12690, still open) still runs without any notice. Upstream PR aaif-goose/goose#13263 (cache-friendly compaction, still open) targets the code in `oi-kit-agent`. The reporter depends only on its operation name (`compaction`), its `request`/`manual` message notes and its effects, so check those when updating past it.

### Model inventory refresh at session start

Upstream Goose builds a session's model options from a cached provider inventory. For a provider with no cache, it uses Goose's bundled model catalog. It refreshes the cache only in a detached task after `session/new`, `session/load` or `session/fork`, and only when the cache is more than 24 hours old. For an OpenAI-compatible endpoint, the session therefore listed Goose's OpenAI catalog or an old copy of the endpoint's models. A short-lived process, such as model discovery, exits before the refresh can store anything, so the cache never updated.

- `src/acp/server.rs`: when `AGENTWORKS_GOOSE_SESSION_INVENTORY=1`, every session start refreshes the inventory, whatever its age. `prepare_acp_session` waits up to 5 seconds (`SESSION_INVENTORY_REFRESH_WAIT`) for the refresh before it builds the session's model options. If the wait times out, the session uses the cached list, and the refresh keeps running and stores its result for the next session. Without the variable, upstream behavior is unchanged. Upstream 1.61 (aaif-goose/goose#13740) only makes the separate `providers/inventory/refresh` request wait; session start still refreshes in a detached task only when the cache is stale.
- Agentworks sets the variable only for OpenAI-compatible profiles (`configure_connection` in `crates/agentworks-runtime/src/model_providers.rs`). Model discovery for those profiles reads the endpoint's `/models` directly, without starting Goose.

### Tool call labels

Upstream Goose can ask the session model for a short label per tool call (`src/tool_call_labels.rs`) when the client sets `clientCapabilities._meta.goose.toolCallLabelEnrichment`. The tool call first carries Goose's mechanical title (`shell · cargo test`), and a later `tool_call_update` replaces it. Clients cannot tell a generated title from a mechanical one, and the same flag also requests a summary for each run of tool calls, which costs another model request.

- `src/acp/server/tool_calls/enrichment.rs`, `conversion.rs`: a generated title is also sent as `_meta.goose.generatedTitle`, both in the live update and when a stored label is replayed as the initial title on load.
- `src/acp/server.rs`: chain summaries are skipped when `clientCapabilities._meta["agentworks/toolChainSummaries"]` is `false`. Without it, upstream behavior is unchanged.
- The bridge (`crates/agentworks-goose-acp/src/lib.rs`) sets both flags when `AGENTWORKS_GOOSE_TOOL_LABELS=1`. Agentworks sets that variable from Settings → Harnesses → Goose → Generate tool call labels (`gooseToolLabels`, off by default). The header pipeline reads the label as the tool's description.
