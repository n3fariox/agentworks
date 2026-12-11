# Scheduled automations (A-01)

A definition's recipe trigger can be `manual`, a weekly `schedule`, or a one-time `once`. Scheduled runs use the same path as **Run now**. Agent steps create a session with the same harness/auth checks, workspace policy, one-active-run limit, restart drain gate and request-ID deduplication. Message steps queue input on an existing session instead. The separate [GitHub review trigger](GITHUB-REVIEW-AUTOMATIONS.md) completes when work is dispatched, independently of the review session. The scheduled-run rules below continue to apply to timed triggers.

## Trigger

```json
{"kind":"schedule","timeZone":"Europe/Berlin","at":"09:30","days":[1,2,3,4,5],"missed":"skip"}
```

- `timeZone`: an IANA name resolved by the host's time-zone database (`jiff`). Unknown names are rejected when saving.
- `at`: local 24-hour `HH:MM`. `days`: ISO weekdays, 1 = Monday … 7 = Sunday. Days are sorted and deduplicated.
- Daylight saving: a local time that does not exist (spring forward) runs right after the gap; a repeated local time (fall back) runs once, at its first instance.
- `missed`: `skip` (default) or `runOnce`. See below.

### One-time trigger

```json
{"kind":"once","timeZone":"Europe/Berlin","at":"2026-11-03T09:30","missed":"skip","afterRun":"complete"}
```

- `at`: a local date and time, `YYYY-MM-DDTHH:MM`, resolved in `timeZone` with the same daylight-saving rule as weekly schedules. Saving or resuming an enabled one-time trigger requires it to be at least a minute and at most a year ahead, because arming happens at the save time and an earlier occurrence would never run. A paused definition may keep a past time.
- `missed` works as for weekly schedules.
- The occurrence is handled once, whatever its outcome (`started`, `missed` or `skipped`), and is never retried. In the same transaction that records it, `afterRun` applies:
  - `complete` (default): the definition is paused, gets `completed` (Unix ms) and a new revision, and loses its cursor. It stays listed as **Completed** and can be rescheduled by saving it with a new time, which clears `completed`.
  - `delete`: the definition is removed. Its run and occurrence history stays readable through `GET /api/automations/{id}/runs`.
- Run now remains available while the definition is enabled and does not consume the one-time occurrence.

`GET /api/automations` adds `nextRun` (Unix ms, or `null` when paused or manual). Run now stays available on scheduled definitions.

## Delivering to an existing session

Choose **Send to an existing session** in the automation editor, or use one message step:

```json
{
  "version": 1,
  "trigger": {"kind":"schedule","timeZone":"America/Chicago","at":"08:00","days":[1,2,3,4,5]},
  "steps": [{"kind":"message","recipient":"orchestrator","text":"Request a status report from the sessions associated with my open PRs, including blockers and who we are waiting on."}]
}
```

`recipient` accepts a session ID, session URI, or `orchestrator`. The latter resolves the current live slot for each new occurrence, including after a fork. An occurrence binds its recipient before queueing; crash recovery resumes that binding instead of sending it to a replacement slot. Messages use the durable input queue, wait for an available turn, and follow its pause/recovery policy. They do not create a session or interrupt a running turn. Exactly one message step is allowed; message and agent steps cannot be mixed.

The target must be unarchived and in the definition's project, or be the current orchestrator. An automation authored by the current orchestrator may also target sessions across projects. Scheduled agent-authored message delivery checks the author's live `promptSessions` grant as well as `manageAutomations` and `startSessions`. A missing or invalid recipient is reported in run history. A successful delivery is recorded as `delivered` when queued, independently of whether the recipient completes the work. Input queue pauses, limits and model permissions still apply.

This recipe supplies a fixed prompt. Use a scheduled Starlark handler below to select cached PRs and their associated sessions before messaging the orchestrator.

## Scheduled Starlark handlers

A self-contained automation file can register one time-based handler:

```python
agent.register_schedule(
    morning_status,
    at = "08:00",
    time_zone = "America/Chicago",
    days = [1, 2, 3, 4, 5],
    host = "github.com",
    account = "YOUR_GITHUB_LOGIN",
    refresh_github_if_stale = True,
    missed = "runOnce",
    settings = SETTINGS,
    instructions = "Request status reports for my open PRs with sessions.",
)
```

Use [the complete morning PR script](../crates/agentworks-starlark/scripts/pr_status_daily.star), fill in its settings/account, and import it in Automations or create it through the orchestrator's `create_automation` MCP tool. Import defaults to paused. The source editor preserves the file; schedule and refresh policy are edited in the script. **Run now** queues the same handler without a GitHub event.

The bundled morning-status script and the editor’s new-script template exclude draft PRs from status requests. This filter is in the script; cached PR data still includes drafts.

`repo` defaults to `"*"` (all repositories visible through the selected account), or can select `"owner/repo"`. `host`, `account`, `instructions`, and `settings["provider"]` are optional on `register_schedule` when running standalone local scripts without GitHub or an agent harness. The weekday/time/timezone and missed-run policy use the same scheduler and durable cursor as ordinary timed recipes. A scheduled file registers exactly one handler and cannot mix scheduled and GitHub-event registrations.

### Executing local programs (`exec`)

Scripts can call `exec(argv, cwd = None, timeout_seconds = None)` from `@agentworks//workflow.star` inline inside a handler to run a program directly on the local host (without shell interpolation, with `cwd` checked against the server's allowed roots, timeout `1..=3600` seconds defaulting to `300`, and up to 8 calls per run). It returns an `ExecResult` (`code`, `stdout`, `stderr`, `timed_out`) directly so the script can inspect output and optionally return follow-up actions (such as `send_message` or `start_session`). Stdout, stderr, and exit status are recorded into the run's isolated log, and a non-zero exit code or timeout marks the run `failed`.

At each occurrence the script receives `event.kind == "schedule"`, `event.data["scheduledFor"]`, and `ctx.prs`: open PR summaries with authored/assigned/review-requested flags, fetch time, staleness, completeness, truncation, retry time and any poll error. Each row includes `sessions` with ID/URI references to associated unarchived sessions; `ctx.sessions` supplies their metadata and PR associations. An orchestrator-authored automation sees associations across projects while its author holds the live slot. Other automations see associations within their project.

`refresh_github_if_stale` defaults to `False`. When enabled, a missing/stale membership cache is polled before evaluation; fresh data is reused. The poll shares the dashboard cache, request serialization, existing polling/Octobot cadence, 50-second timeout and retry backoff. It runs outside lifecycle locks, only for a pending undecided occurrence. A failed poll retains last-known data and exposes the error and `retryAt`; scripts can report or skip incomplete/stale scans. That decision consumes this occurrence, including with `missed="runOnce"`; refresh failure does not defer it until `retryAt`. Undecided occurrences are evaluated serially, so slow refreshes can delay other script events without blocking session lifecycle operations. GitHub event handlers never perform this extra refresh.

PR summaries and session metadata are bounded for the interpreter's input budget. Omitted rows clear `complete` and set `truncated`; omitted associations also clear `complete` and `sessionsComplete`. An accepted decision persists its snapshot and effects. After a crash, pending effects reuse that decision rather than re-reading the cache or redirecting messages. Occurrence IDs and input-queue request IDs deduplicate the scan and its deliveries across retries/restarts. Scheduled history records the original occurrence time.

## Dispatch and deduplication

A scheduler checks enabled scheduled definitions every 5 seconds, under the same `run_lock` as manual runs, edits and deletion. Durable state in SQLite (introduced in schema v10; preserved in the combined v11 retention/recovery release):

- `automation_schedules.cursor`: occurrences at or before this instant have been handled.
- `automation_slots`: one row per handled occurrence (`started`, `missed` or `skipped`, with an optional detail).
- Started runs use request ID `schedule:<occurrence ms>` in `automation_runs`, so an occurrence can start at most one session. If the server stops after starting the session but before writing the slot row, the next check finds the run and records it without starting another one.

An occurrence that cannot start (harness unavailable, previous run still active, workspace or host error) is recorded as `skipped` with the reason. It is not retried. While the service is draining for a restart, nothing is claimed. The occurrence is handled after startup.

## Missed occurrences, restarts and pauses

An occurrence is on time if it is handled within 5 minutes. Otherwise, for example after downtime, a long restart drain or a host sleep:

- `skip` records the latest passed occurrence as `missed` and starts nothing.
- `runOnce` starts the latest passed occurrence once, with the detail "Started late under the run-once policy."

Only the latest passed occurrence is considered. Earlier ones are collapsed into it, and the detail notes this. Nothing is ever replayed more than once.

Creating a schedule, changing it, or resuming a paused definition arms the cursor at the current time. Occurrences before saving, or while paused, are never run. Pausing keeps the definition and its history. Turning the trigger back to manual, or deleting the definition, removes the cursor. Slot and run history is kept.

`GET /api/automations/{id}/runs` returns runs with `scheduledFor` for scheduled ones, plus `missed`/`skipped` occurrence rows (`sessionId: null`, `detail`).

## Limits

One time per definition: weekly days or a single date (no cron, intervals or monthly rules). Interrupted scheduled runs follow existing automation recovery, so they are never replayed. Scheduler state is server-local. Remote-host definitions are dispatched by the server and are skipped while their host is unavailable.

## Agent-managed automations

Sessions and external controllers can manage project automations through MCP with the `manageAutomations` grant. The grant is off by default, is not part of the Participant or Coordinator presets, is never inherited by child or automation sessions, and does not imply coordinator authority. Humans grant it in **Agents & inbox** or when creating a controller.

| Tool | Grant | Effect |
| --- | --- | --- |
| `list_automations` | `runAutomations` or `manageAutomations` | Project definitions. Managers also see trigger, `nextRun`, `revision` and `createdBy`. |
| `get_automation`, `list_automation_runs` | same | One definition's full view; its recent runs and missed/skipped occurrences. |
| `create_automation` | `manageAutomations` + `startSessions` | Same fields and validation as the browser editor (`name`, `provider`, `cwd`, optional `model`, `modelProvider`, `enabled`, `prompt` or `workflow`). Ordinary callers use their own project and host (`local` for controllers). The orchestrator specifies a `project` ID or slug when creating; updates infer it from the definition unless supplied. Supply `source` and optional `scriptName` to create or replace a self-contained Starlark automation; its settings must match the selected project and caller host. |
| `update_automation` | `manageAutomations` + `startSessions` | Replaces an agent-created definition. `revision` must match the current one, otherwise 409. |
| `set_automation_enabled` | `manageAutomations` | Pauses any project definition, or resumes an agent-created one. Resuming re-arms the schedule as in the browser, so nothing missed while paused runs. |
| `delete_automation` | `manageAutomations` | Deletes an agent-created definition. Run and occurrence history is kept. |

- **Authorship.** A definition created through MCP records `createdBy` (actor ID and title). Human edits keep it. Agents can only resume, replace or delete agent-created definitions. Human-created ones are human-managed, except that an agent may pause them.
- **Unattended authority.** A scheduled occurrence of an agent-created definition is checked against its author's current state: the author must still exist (controller not revoked, session not deleted), be in the definition's project, and hold `manageAutomations` and `startSessions`. Otherwise the occurrence is recorded `skipped` with the reason and nothing starts. Human-created definitions and human **Run now** are unaffected. `run_automation` uses the caller's own grants.
- **Idempotency.** Every mutation needs a `requestId` (1–100 characters). The request and its result are stored in `automation_agent_requests`, keyed `(actor, requestId)`, in the same transaction as the change. An identical retry replays the result with `duplicate: true`; reusing the ID for anything else returns 409.
- **Limits.** At most 20 agent-created definitions per project.
- **Orchestrator.** The [orchestrator](AGENT-COMMUNICATION.md#orchestrator-prototype) reads automations in every project: `list_automations` takes an optional `project` and adds `projectId`/`projectSlug` to each row. It can run and manage definitions in any project, but never Ungrouped ones. The live slot has effective `manageAutomations` access; ordinary coordinator presets do not gain it. Agent-created-only edit/resume/delete rules still apply. Unattended runs authored by the orchestrator require it to remain in the live slot with the necessary execution grants; clearing or replacing the slot removes that authority. Mutations are audited like other agent operations.
- **Resilience.** A stored definition that cannot be read is logged and skipped by listing and the scheduler instead of stopping every schedule. Restore validation still rejects it.

The same-user trust caveat in [Agent communication](AGENT-COMMUNICATION.md) applies: these are application-level controls, not isolation from processes running as the service's OS user.

Schema v12 adds `automation_agent_requests` and the `manageAutomations` grant. Older binaries refuse a v12 database.

## Checks

`cargo test -p agentworks automations` covers validation, time zones, DST, the grace/missed policy and the slot ledger. `npx playwright test tests/automation-workflow.spec.mjs` covers the editor, real dispatch at the next minute, deduplication across restart, and downtime simulated by moving the durable cursor back. `npm run test:automation-manager` drives the MCP tools through real controller clients: grants, project boundaries, authorship rules, revisions, request replay, audit, the fire-time author check after revocation, and skipping an unreadable row.
