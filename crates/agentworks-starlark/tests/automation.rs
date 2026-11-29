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
        let event = json!({"id":"event","kind":"pr.pushed","data":{"pr":pr,"before":"a".repeat(40),"checkedOut":checked_out,"subscription":{"login":"fixture"}}});
        engine.call(&recipe.handlers[0], &ctx, &event).unwrap().0["result"][0].clone()
    };
    let queued = call(json!("Octocat"), json!(["author"]));
    assert_eq!(queued["kind"], "queue_input");
    assert_eq!(queued["target"], "reviewer");
    let prompt = queued["prompt"].as_str().unwrap();
    assert!(prompt.starts_with("GitHub PR push: ") && prompt.contains(&"a".repeat(40)) && prompt.ends_with("Check it"));
    assert_eq!(call(json!("FIXTURE"), json!(["author"]))["kind"], "skip");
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
