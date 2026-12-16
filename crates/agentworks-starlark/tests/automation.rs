use agentworks_starlark::{GITHUB_REVIEW_SCRIPT, engine::Engine};
use serde_json::json;

#[test]
fn script_registers_subscription_and_composes_data_only_primitives() {
    let engine = Engine::new().unwrap();
    let recipe = engine
        .compile_automation("custom_review.star", GITHUB_REVIEW_SCRIPT)
        .unwrap();
    assert_eq!(recipe.hooks[0].hook, "github_trigger");
    assert_eq!(recipe.hooks[0].trigger.as_ref().unwrap()["host"], "$host");
    let pr = json!({"host":"github.com","owner":"team","repo":"repo","number":17,"headSha":"a".repeat(40),"url":"https://github.com/team/repo/pull/17"});
    let event = json!({"id":"event","kind":"pr.review_requested","data":{"pr":pr}});
    let mut ctx = json!({"workflow":"run","owner":"human","state":{},"settings":{"provider":"demo","projectId":"p"},"sessions":[],"instructions":"Check correctness"});
    let (value, _) = engine.call(&recipe.handlers[0], &ctx, &event).unwrap();
    assert_eq!(value["result"][0]["kind"], "start_session");
    assert_eq!(value["result"][0]["workspace"]["pullRequest"]["headSha"], pr["headSha"]);
    let session = json!({"id":"one","archived":false,"pullRequests":[{"host":"GITHUB.COM","owner":"TEAM","repo":"repo","number":17}]});
    ctx["sessions"] = json!([session]);
    let (value, _) = engine.call(&recipe.handlers[0], &ctx, &event).unwrap();
    assert_eq!(value["result"][0]["kind"], "queue_input");
    assert_eq!(value["result"][0]["target"], "one");
    ctx["sessions"] = json!([session, session]);
    let (value, _) = engine.call(&recipe.handlers[0], &ctx, &event).unwrap();
    assert_eq!(value["result"][0]["kind"], "skip");
    ctx["sessions"][0]["archived"] = json!(true);
    let (value, _) = engine.call(&recipe.handlers[0], &ctx, &event).unwrap();
    assert_eq!(value["result"][0]["kind"], "queue_input");
    for replacement in ["events = []", "events = [\"push\"]"] {
        let source =
            GITHUB_REVIEW_SCRIPT.replace("events = [\"pr.assigned_to_me\", \"pr.review_requested\"]", replacement);
        assert!(engine.compile_automation("invalid.star", &source).is_err());
    }
}

#[test]
fn review_template_skips_draft_requests_and_pushes_before_routing() {
    let engine = Engine::new().unwrap();
    let recipe = engine.compile_automation("review.star", GITHUB_REVIEW_SCRIPT).unwrap();
    let pr = json!({"host":"github.com","owner":"team","repo":"repo","number":17,"draft":true,"url":"https://github.com/team/repo/pull/17","headSha":"b".repeat(40),"author":"octocat"});
    let session = json!({"id":"reviewer","archived":false,"pullRequests":[{"host":"github.com","owner":"team","repo":"repo","number":17}]});
    for sessions in [json!([]), json!([session])] {
        let ctx = json!({"workflow":"run","owner":"human","state":{},"settings":{"provider":"demo","projectId":"p"},"sessions":sessions,"instructions":"Review"});
        for kind in ["pr.assigned_to_me", "pr.review_requested", "pr.pushed"] {
            let mut event = json!({"id":"event","kind":kind,"data":{"pr":pr,"before":"a".repeat(40),"subscription":{"login":"fixture"}}});
            let (value, _) = engine.call(&recipe.handlers[0], &ctx, &event).unwrap();
            assert_eq!(value["result"].as_array().unwrap().len(), 1);
            assert_eq!(value["result"][0]["kind"], "skip");
            assert_eq!(value["result"][0]["detail"], "Draft PR updates are ignored");
            // A subsequent ready PR update is eligible for ordinary routing.
            event["data"]["pr"]["draft"] = json!(false);
            let (ready, _) = engine.call(&recipe.handlers[0], &ctx, &event).unwrap();
            if kind != "pr.pushed" || !sessions.as_array().unwrap().is_empty() {
                assert_ne!(ready["result"][0]["kind"], "skip");
            }
        }
    }
}

#[test]
fn template_routes_pushes_away_from_own_prs_and_the_pushing_checkout() {
    let engine = Engine::new().unwrap();
    let source = GITHUB_REVIEW_SCRIPT.replace(
        "events = [\"pr.assigned_to_me\", \"pr.review_requested\"]",
        "events = [\"pr.pushed\", \"pr.review_requested\", \"pr.pushed\"]",
    );
    let recipe = engine.compile_automation("pushes.star", &source).unwrap();
    // A repeated event is selected once.
    assert_eq!(
        recipe.hooks[0].trigger.as_ref().unwrap()["events"],
        json!(["pr.pushed", "pr.review_requested"])
    );
    let link = json!([{"host":"github.com","owner":"team","repo":"repo","number":17}]);
    let sessions = json!([
        {"id":"author","archived":false,"pullRequests":link},
        {"id":"reviewer","archived":false,"pullRequests":link},
    ]);
    let ctx = json!({"workflow":"run","owner":"human","state":{},"settings":{},"sessions":sessions,"instructions":"Check it"});
    let call = |author: serde_json::Value, checked_out: serde_json::Value| {
        let pr = json!({"host":"github.com","owner":"team","repo":"repo","number":17,"headSha":"b".repeat(40),"url":"https://github.com/team/repo/pull/17","author":author});
        let event = json!({"id":"event","kind":"pr.pushed","data":{"pr":pr,"before":"a".repeat(40),"checkedOut":checked_out,"subscription":{"login":"FiXtUrE"}}});
        engine.call(&recipe.handlers[0], &ctx, &event).unwrap().0["result"][0].clone()
    };
    let queued = call(json!("Octocat"), json!(["author"]));
    assert_eq!(queued["kind"], "queue_input");
    assert_eq!(queued["target"], "reviewer");
    let prompt = queued["prompt"].as_str().unwrap();
    assert!(prompt.starts_with("GitHub PR push: ") && prompt.contains(&"a".repeat(40)) && prompt.ends_with("Check it"));
    assert_eq!(call(json!("FIXTURE"), json!(["author"]))["kind"], "skip");
    assert_eq!(call(json!("fixture"), json!(["author"]))["kind"], "skip");
    assert_eq!(call(json!(null), json!(["author"]))["kind"], "skip");
    // Two sessions could each be the reviewer: no guess.
    assert_eq!(call(json!("octocat"), json!([]))["kind"], "skip");
    // A review request for a head a push prompt already covered is skipped.
    let pr = json!({"host":"github.com","owner":"team","repo":"repo","number":17,"headSha":"b".repeat(40),"url":"https://github.com/team/repo/pull/17"});
    let mut request = json!({"id":"event","kind":"pr.review_requested","data":{"pr":pr,"pushReviewed":true}});
    let one = json!({"workflow":"run","owner":"human","state":{},"settings":{},"sessions":[sessions[1]],"instructions":"Check it"});
    let result =
        |event: &serde_json::Value| engine.call(&recipe.handlers[0], &one, event).unwrap().0["result"][0].clone();
    assert_eq!(result(&request)["kind"], "skip");
    request["data"]["pushReviewed"] = json!(false);
    assert_eq!(result(&request)["kind"], "queue_input");
}

#[test]
fn script_kinds_are_enforced_and_mixed_registrations_are_rejected() {
    let engine = Engine::new().unwrap();
    assert!(
        engine
            .compile_registered("review.star", GITHUB_REVIEW_SCRIPT)
            .err()
            .unwrap()
            .message
            .contains("Hook scripts cannot")
    );
    let hook = "load(\"@agentworks//github.star\", \"GithubContext\")\ndef hook(ctx: GithubContext, event: dict[str, typing.Any]) -> None:\n    return None\nagent.register_github(hook)\n";
    assert!(
        engine
            .compile_automation("hook.star", hook)
            .err()
            .unwrap()
            .message
            .contains("only register automation")
    );
    let mixed = format!("{GITHUB_REVIEW_SCRIPT}\n{hook}");
    assert!(engine.compile_registered("mixed.star", &mixed).is_err());
    assert!(engine.compile_automation("mixed.star", &mixed).is_err());
    let duplicate = format!(
        "{GITHUB_REVIEW_SCRIPT}\nagent.register_github_trigger(review_requested,host=\"github.com\",repo=\"team/repo\",account=\"fixture\",events=[\"pr.review_requested\"])\n"
    );
    assert!(engine.compile_automation("duplicate.star", &duplicate).is_err());
}

#[test]
fn messages_to_the_orchestrator_are_data_only_actions() {
    let engine = Engine::new().unwrap();
    let source = r#"load("@agentworks//workflow.star", "WorkflowContext", "Event", "Action", "send_message")
def notify(ctx: WorkflowContext, event: Event) -> list[Action]:
    return [send_message("orchestrator", "Status for " + event.data["pr"]["url"])]
agent.register_github_trigger(notify, host="github.com", repo="team/repo", account="fixture", events=["pr.review_requested"])
"#;
    let recipe = engine.compile_automation("notify.star", source).unwrap();
    let (value, _) = engine.call(&recipe.handlers[0], &json!({"workflow":"run","owner":"human","state":{}}), &json!({"id":"event","kind":"pr.review_requested","data":{"pr":{"url":"https://github.com/team/repo/pull/17"}}})).unwrap();
    assert_eq!(value["result"][0]["kind"], "queue_input");
    assert_eq!(value["result"][0]["target"], "orchestrator");
}

#[test]
fn scripts_can_inspect_pr_cache_freshness_and_poll_errors() {
    let engine = Engine::new().unwrap();
    let source = r#"load("@agentworks//workflow.star", "WorkflowContext", "Event", "Action", "skip")
def inspect(ctx: WorkflowContext, event: Event) -> list[Action]:
    if ctx.prs.get("stale", True):
        return [skip(ctx.prs.get("error") or "PR cache needs refresh")]
    return [skip("Cached PR count: " + str(len(ctx.prs["rows"])))]
agent.register_github_trigger(inspect, host="github.com", repo="team/repo", account="fixture", events=["pr.review_requested"])
"#;
    let recipe = engine.compile_automation("cache.star", source).unwrap();
    let event = json!({"id":"event","kind":"pr.review_requested","data":{}});
    let ctx = |prs| json!({"workflow":"run","owner":"human","state":{},"prs":prs});
    let call = |prs| engine.call(&recipe.handlers[0], &ctx(prs), &event).unwrap().0["result"][0]["detail"].clone();
    assert_eq!(call(json!({"stale":true,"error":"Rate limited"})), "Rate limited");
    assert_eq!(call(json!({"stale":false,"rows":[{}]})), "Cached PR count: 1");
}

#[test]
fn morning_status_registers_a_weekday_time_trigger_and_uses_pr_session_associations() {
    use agentworks_starlark::PR_STATUS_DAILY_SCRIPT;
    let engine = Engine::new().unwrap();
    let recipe = engine
        .compile_automation("morning.star", PR_STATUS_DAILY_SCRIPT)
        .unwrap();
    assert_eq!(recipe.hooks[0].hook, "schedule_trigger");
    let descriptor = recipe.handlers[0].automation_trigger.as_ref().unwrap();
    assert_eq!(descriptor["schedule"]["at"], "08:00");
    assert_eq!(descriptor["schedule"]["days"], json!([1, 2, 3, 4, 5]));
    assert_eq!(descriptor["refreshGithubIfStale"], true);
    assert_eq!(descriptor["repo"], "*");
    let event = json!({"id":"morning","kind":"schedule","data":{}});
    let ctx = json!({"workflow":"morning","owner":"human","state":{},"prs":{"stale":false,"complete":true,"rows":[
        {"authored":true,"pr":{"url":"https://github.com/team/one/pull/17"},"sessions":[{"uri":"agentworks://sessions/one"}]},
        {"authored":true,"pr":{"url":"https://github.com/team/two/pull/18"},"sessions":[{"uri":"agentworks://sessions/two"}]},
        {"authored":false,"pr":{"url":"https://github.com/team/other/pull/19"},"sessions":[{"uri":"agentworks://sessions/other"}]},
        {"authored":true,"pr":{"url":"https://github.com/team/draft/pull/20","draft":true},"sessions":[{"uri":"agentworks://sessions/draft"}]}
    ]}});
    let (value, _) = engine.call(&recipe.handlers[0], &ctx, &event).unwrap();
    let prompt = value["result"][0]["prompt"].as_str().unwrap();
    assert!(prompt.contains("sessions/one") && prompt.contains("sessions/two"));
    assert!(!prompt.contains("sessions/other"));
    assert!(!prompt.contains("sessions/draft") && !prompt.contains("/draft/pull/20"));
    let mut only_drafts = ctx.clone();
    only_drafts["prs"]["rows"] = json!([ctx["prs"]["rows"][3]]);
    let (value, _) = engine.call(&recipe.handlers[0], &only_drafts, &event).unwrap();
    assert_eq!(value["result"][0]["kind"], "skip");
    for replacement in ["days = [0]", "days = []"] {
        let source = PR_STATUS_DAILY_SCRIPT.replace("days = [1, 2, 3, 4, 5]", replacement);
        assert!(engine.compile_automation("invalid.star", &source).is_err());
    }
    assert!(engine.compile_registered("hook.star", PR_STATUS_DAILY_SCRIPT).is_err());
}

#[test]
fn automation_scripts_capture_prints_including_before_errors() {
    let engine = Engine::new().unwrap();
    let ok_source = r#"load("@agentworks//workflow.star", "WorkflowContext", "Event", "Action", "skip")
def run(ctx: WorkflowContext, event: Event) -> list[Action]:
    print("evaluating", event.kind)
    print("count:", 2)
    return [skip("done")]
agent.register_github_trigger(run, host="github.com", repo="team/repo", account="fixture", events=["pr.review_requested"])
"#;
    let recipe = engine.compile_automation("prints.star", ok_source).unwrap();
    let (res, logs) = engine.call_with_logs(
        &recipe.handlers[0],
        &json!({"workflow":"run","owner":"human","state":{}}),
        &json!({"id":"event","kind":"pr.review_requested","data":{}}),
    );
    assert!(res.is_ok());
    assert_eq!(logs, vec!["evaluating pr.review_requested", "count: 2"]);

    let err_source = r#"load("@agentworks//workflow.star", "WorkflowContext", "Event", "Action")
def run(ctx: WorkflowContext, event: Event) -> list[Action]:
    print("before boom")
    fail("boom")
agent.register_github_trigger(run, host="github.com", repo="team/repo", account="fixture", events=["pr.review_requested"])
"#;
    let err_recipe = engine.compile_automation("err_prints.star", err_source).unwrap();
    let (res, logs) = engine.call_with_logs(
        &err_recipe.handlers[0],
        &json!({"workflow":"run","owner":"human","state":{}}),
        &json!({"id":"event","kind":"pr.review_requested","data":{}}),
    );
    assert!(res.is_err());
    assert_eq!(logs, vec!["before boom"]);
}

#[test]
fn standalone_schedule_supports_inline_exec_and_exec_result_inspection() {
    use agentworks_starlark::engine::{ExecRequest, ExecResponse};
    let engine = Engine::new().unwrap();
    let source = r#"load("@agentworks//workflow.star", "WorkflowContext", "Event", "Action", "exec", "send_message")

SETTINGS = {"cwd": "/tmp", "projectId": "p", "hostId": "local", "title": "Disk clean"}

def clean(ctx: WorkflowContext, event: Event) -> list[Action]:
    res = exec(["/usr/local/bin/clean-disk.sh", "--dry-run"], timeout_seconds = 60)
    print("stdout=" + res.stdout)
    if res.code != 0 or res.timed_out:
        return [send_message("orchestrator", "failed: " + res.stderr)]
    return []

agent.register_schedule(
    clean,
    at = "03:00",
    time_zone = "UTC",
    days = [1, 2, 3, 4, 5, 6, 7],
    settings = SETTINGS,
)
"#;
    let recipe = engine.compile_automation("clean.star", source).unwrap();
    let trigger = recipe.handlers[0].automation_trigger.as_ref().unwrap();
    assert!(trigger["host"].is_null());
    assert!(trigger["account"].is_null());

    // Without an exec handler, exec fails cleanly.
    let (no_exec, _) = engine.call_with_logs(
        &recipe.handlers[0],
        &json!({"workflow":"run","owner":"human","state":{}}),
        &json!({"id":"run1","kind":"schedule","data":{"scheduledFor":1000}}),
    );
    assert!(no_exec.is_err());

    // With an exec handler, res.code/stdout/stderr/timed_out are inspected inline in one pass.
    let mut seen = Vec::new();
    let (res, logs) = engine.call_with_exec(
        &recipe.handlers[0],
        &json!({"workflow":"run","owner":"human","state":{}}),
        &json!({"id":"run1","kind":"schedule","data":{"scheduledFor":1000}}),
        move |req: ExecRequest| {
            seen.push(req.argv);
            // Sleep slightly longer than the 200ms Starlark bytecode wall cap to confirm clock pause.
            std::thread::sleep(std::time::Duration::from_millis(250));
            Ok(ExecResponse {
                code: Some(2),
                stdout: "ok line".into(),
                stderr: "disk full".into(),
                timed_out: false,
            })
        },
    );
    let value = res.unwrap().0;
    assert_eq!(logs, vec!["stdout=ok line"]);
    assert_eq!(value["result"][0]["kind"], "queue_input");
    assert_eq!(value["result"][0]["prompt"], "failed: disk full");
}
