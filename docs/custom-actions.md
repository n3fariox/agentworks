# Custom workflow actions

An action registers a Starlark function that receives an `ActionContext`.
`settings` declares the form shown before invocation; its submitted values become
`ctx.settings`. The function decides what to create, attach or queue.

Save a `.star` file in **Settings → Starlark hooks → New script**, choosing
**Workflow action / hotkey** as the starter:

```python
load("@agentworks//action.star", "ActionContext", "pr_worktree")

def review_pr(ctx: ActionContext) -> None:
    if ctx.pr == None:
        return
    session = ctx.create_session({
        "projectId": ctx.settings["project"],
        "provider": ctx.settings["provider"],
        "title": "Review PR #" + str(ctx.pr["number"]),
        "description": ctx.settings["instructions"],
        "workspace": pr_worktree(ctx.pr),
    })
    ctx.attach_pr(session, ctx.pr)
    if ctx.settings["start"]:
        ctx.queue_input(session, ctx.settings["instructions"] + "\n\n" + ctx.pr["url"])

agent.register_action(
    review_pr,
    name = "review_pr",
    label = "Review PR",
    context = "pr",
    hotkey = "Mod+Shift+R",
    settings = {
        "project": {"type": "project", "label": "Project", "required": True},
        "provider": {"type": "provider", "label": "Harness", "default": "codex-rust", "required": True},
        "instructions": {"type": "textarea", "label": "Instructions", "default": "Review for correctness and missing tests.", "required": True},
        "start": {"type": "boolean", "label": "Start the review", "default": False},
    },
)
```

Choose the PR's **Workflow…** menu in the GitHub view, or focus/click its row and
use the command palette or hotkey. Submit the action's form to call the function.
This example creates an Agentworks session in the selected project and a new
worktree at the PR head, then explicitly attaches the PR. Checking **Start the
review** also queues the instructions; otherwise it creates a session without a
prompt. Existing session scheduling and project workspace/routing policies apply.

## Form fields

`settings` is optional; `{}` gives an action with no parameter fields. Each entry
is a field name mapped to a descriptor:

| Type | Control and value |
| --- | --- |
| `text` | Single-line text; string |
| `textarea` | Multiline text; string |
| `boolean` | Checkbox; boolean |
| `select` | Dropdown from an `options` list of strings |
| `project` | Current Agentworks projects; project ID string |
| `provider` | Visible harnesses; provider ID string |

Every descriptor needs `type` and `label`. Optional `default` supplies its initial
value. A project field without a default uses the current workspace project.
`required = True` requires nonempty text/a selected option, or a checked checkbox.
A form supports at most 24 fields; text values are limited to 16 KB. Schemas are
validated when saved, and submitted values are checked again on the server.
Field values are plain data: no template substitution or source interpolation.

## Context and methods

| Member | Meaning |
| --- | --- |
| `ctx.settings` | Validated form values |
| `ctx.project_id` | Selected workspace project ID, or `None` |
| `ctx.session` | Selected session metadata, or `None` |
| `ctx.pr` | Selected PR data, or `None`; includes `host`, `owner`, `repo`, `number`, `url`, `headSha` and other displayed PR fields |
| `ctx.create_session(settings, key="session")` | Creates a session and returns its metadata dict, including `id` |
| `ctx.attach_pr(session, pr)` | Adds a PR link to the session, preserving existing links; validates the origin repository |
| `ctx.queue_input(session, text, key="input")` | Queues instructions using the normal session input queue |

`create_session` accepts the normal session creation fields, including `projectId`,
`provider`, `model`, `modelProvider`, `cwd`, `hostId`, `title`, `description`,
`prompt`, `role`, `workspace`, and `resumePolicy`. If omitted, the project defaults
to `ctx.project_id`, and the directory/host come from that project's saved
locations. The host owns `requestId`. `pr_worktree(pr)` builds a PR-head workspace
request; it does not attach the PR automatically.

Functions may use conditionals, loops and helpers, and can create multiple sessions
or act on `ctx.session` without creating one. Use distinct `key` values for
multiple creates or queue operations. At most 16 host operations run per invocation.
Host operations are available only while an action is explicitly invoked; loading
a script or running a presentation hook does not enable them. There is no generic
HTTP, shell or filesystem method on this context.

## Invocation and shortcuts

The server binds an invocation ID to its script version and submitted context.
Repeated requests return the recorded result instead of running the function
again. Concurrent requests, interrupted runs and partial failures do not replay
completed operations. Earlier effects remain if a later operation fails; the form
shows completed operations and session links. **Run again** after a failure is a
new invocation. **Retry request** after a network error recovers the original
invocation's result. An interrupted run requires inspection and a fresh invocation.

Retry recovery is available for **seven days** from invocation issuance. IDs use
`<Unix-milliseconds>:<nonce>`; the browser generates them automatically. Old IDs
remain expired after their receipts are pruned and cannot start an action again.
After expiry, the form reports that recovery is unavailable; inspecting previous
sessions and clicking **Run again** explicitly creates a new invocation. A client
clock more than five minutes ahead of the server is rejected.

Receipts store a BLAKE3 digest of submitted inputs, operation kinds, session IDs,
acknowledgement flags, and at most 2 KB of error diagnostics. The invocation form,
PR snapshot, session metadata, and queued input result bodies are not retained.
Diagnostics may quote script or server error text. Inline method calls still return
full results to the running function. Receipt rows are bounded
to 16 KB, with at most 1,000 rows and an 8 MiB data budget. Unfinished invocations
reserve their maximum receipt size before effects run; completed ones release
unused bytes. At capacity, new invocations are rejected before the handler runs,
while existing receipts remain available for recovery. No retryable receipt is
evicted to make space. Cleanup runs at startup, before admission, and hourly, so
expired rows are removed within an hour while the service runs. These limits cover
receipt data, rather than total SQLite file size or unrelated session storage.

Use `context = "session"` (the default) for actions available throughout the app.
Omit `hotkey` to use the palette and PR menu. Multiple actions may share a file;
names must be unique within it. Action functions can coexist with presentation
hooks, and are managed separately from automation files.

Hotkeys use `Mod+Shift+<A-Z>`; Mod is Ctrl or Cmd. They are inactive while typing,
in terminals, and while a dialog is open. Conflicting enabled hotkeys report a
conflict; choose the action from the palette or change its key. Browser and OS
shortcuts may take precedence. Disabled or invalid scripts contribute no actions.
Settings changes apply immediately; reload other tabs after editing elsewhere.
