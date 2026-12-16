load("@agentworks//workflow.star", "WorkflowContext", "Event", "Action", "parameter", "sessions_for_pr", "queue_input", "start_session", "pr_worktree", "review_prompt", "push_prompt", "skip")

def review_requested(ctx: WorkflowContext, event: Event) -> list[Action]:
    pr = event.data["pr"]
    if pr.get("draft"):
        return [skip("Draft PR updates are ignored")]
    matches = sessions_for_pr(ctx.sessions, pr, archived = False)
    if event.kind == "pr.pushed":
        author = (pr.get("author") or "").lower()
        if not author or author == event.data["subscription"]["login"].lower():
            return [skip("Push to the watched account's own PR, or its author is unknown")]
        checked_out = event.data.get("checkedOut") or []
        targets = [s for s in matches if s["id"] not in checked_out]
        if len(targets) != 1:
            return [skip("No single session to re-review this push")]
        return [queue_input(targets[0], push_prompt(pr, event.data["before"], ctx.instructions))]
    if event.data.get("pushReviewed"):
        return [skip("This head was already sent for re-review after its push")]
    if len(matches) > 1:
        return [skip("Multiple matching sessions")]
    prompt = review_prompt(pr, ctx.instructions)
    if matches:
        return [queue_input(matches[0], prompt)]
    return [start_session(settings = ctx.settings, workspace = pr_worktree(pr), prompt = prompt)]

agent.register_github_trigger(
    review_requested,
    host = parameter("host"),
    repo = parameter("repo"),
    account = parameter("account"),
    events = ["pr.assigned_to_me", "pr.review_requested"],
)
