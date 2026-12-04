load("@agentworks//workflow.star", "WorkflowContext", "Event", "Action", "send_message", "skip")

SETTINGS = {
    "provider": "codex",
    "cwd": "/path/to/repo",
    "projectId": "YOUR_PROJECT_ID",
    "hostId": "local",
    "title": "Morning PR status",
}

def morning_status(ctx: WorkflowContext, event: Event) -> list[Action]:
    if ctx.prs["stale"] or not ctx.prs["complete"]:
        return [send_message("orchestrator", "Morning PR status could not run: " + (ctx.prs.get("error") or "PR data or session associations are incomplete."))]
    requests = []
    for row in ctx.prs["rows"]:
        if row["authored"] and not row["pr"].get("draft") and row.get("sessions"):
            recipients = ", ".join([session["uri"] for session in row["sessions"]])
            requests.append(row["pr"]["url"] + "\nSessions: " + recipients)
    if not requests:
        return [skip("No authored open PRs have an unarchived session")]
    return [send_message(
        "orchestrator",
        "Request a status report from the sessions listed for each PR below. Ask about progress, blockers, who we are waiting on, and the next action. Collect their replies and summarize them here.\n\n" + "\n\n".join(requests),
    )]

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
    instructions = "Request morning status reports for my open PRs with existing sessions.",
)
