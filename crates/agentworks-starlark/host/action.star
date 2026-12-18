# Human-invoked actions. Host calls run inline and return their results.
def create_session(settings: dict, key: str = "session") -> dict:
    return __action_call("create_session", {"settings": settings, "key": key})

def attach_pr(session: dict, pr: dict) -> dict:
    return __action_call("attach_pr", {"sessionId": session["id"], "pr": pr})

def queue_input(session: dict, text: str, key: str = "input") -> dict:
    return __action_call("queue_input", {"sessionId": session["id"], "text": text, "key": key})

ActionContext = record(
    state = dict,
    settings = dict,
    project_id = str | None,
    session = dict | None,
    pr = dict | None,
    create_session = field(typing.Any, create_session),
    attach_pr = field(typing.Any, attach_pr),
    queue_input = field(typing.Any, queue_input),
)

def pr_worktree(pr: dict) -> dict:
    return {
        "mode": "newWorktree",
        "baseRef": pr["headSha"],
        "pullRequest": {"host": pr["host"], "owner": pr["owner"], "repo": pr["repo"], "number": pr["number"], "headSha": pr["headSha"]},
    }
