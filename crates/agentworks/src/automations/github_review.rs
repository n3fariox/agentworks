//! Event runs finish at durable dispatch, independently of the review session.
use super::*;
use agentworks_database::Store;
use serde_json::Value;
use std::collections::HashSet;
type Result<T> = std::result::Result<T, Box<dyn std::error::Error + Send + Sync>>;

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct GithubReview {
    pub host: String,
    pub owner: String,
    pub repo: String,
    pub login: String,
    #[serde(default = "enabled")]
    pub assigned: bool,
    #[serde(default = "enabled")]
    pub review_requested: bool,
    /// Head changes on open PRs linked to sessions in the automation's project.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub pushed: bool,
    #[serde(default)]
    pub include_existing: bool,
}
impl GithubReview {
    pub fn validate(&mut self) -> std::result::Result<(), &'static str> {
        self.host = self.host.trim().to_ascii_lowercase();
        self.owner = self.owner.trim().to_ascii_lowercase();
        self.repo = self.repo.trim().to_ascii_lowercase();
        self.login = self.login.trim().to_ascii_lowercase();
        if crate::github::parse_origin(&format!(
            "https://{}/{}/{}",
            self.host, self.owner, self.repo
        ))
        .is_none()
            || self.login.is_empty()
            || self.login.len() > 100
            || !self
                .login
                .bytes()
                .all(|c| c.is_ascii_alphanumeric() || matches!(c, b'-' | b'_' | b'.'))
            || !(self.assigned || self.review_requested || self.pushed)
        {
            return Err(
                "Choose a GitHub host, owner, repository, account and at least one GitHub trigger",
            );
        }
        Ok(())
    }
}
use super::scripts;
fn trigger(def: &Definition) -> Option<&scripts::ScriptTrigger> {
    scripts::binding(def)
}

fn trigger_name(recipe: &scripts::Resolved) -> &str {
    recipe.script.automation_trigger.as_ref().unwrap()["name"]
        .as_str()
        .unwrap()
}
fn event_pr(scope: &GithubReview, number: &str, pr: &Value) -> Value {
    let mut pr = pr.clone();
    pr["host"] = json!(scope.host);
    pr["owner"] = json!(scope.owner);
    pr["repo"] = json!(scope.repo);
    pr["url"] = json!(format!(
        "https://{}/{}/{}/pull/{number}",
        scope.host, scope.owner, scope.repo
    ));
    pr
}
/// Persist transport facts and the exact script version that will handle them.
/// Returns the PR numbers that produced an occurrence.
fn observe(
    db: &mut Store,
    def: &Definition,
    recipe: &scripts::Resolved,
    snapshot: &Value,
    at: u64,
) -> Result<HashSet<String>> {
    // Membership does not depend on push selection: toggling pushes must not
    // reset it and replay existing requests.
    let scope = serde_json::to_string(&GithubReview {
        pushed: false,
        ..recipe.scope.clone()
    })?;
    let trigger_name = trigger_name(recipe);
    let tx = db.transaction()?;
    let old = tx.reviews().baseline(&def.id, trigger_name)?;
    let previous: Option<Value> = old
        .filter(|(s, _)| *s == scope)
        .map(|(_, s)| serde_json::from_str(&s))
        .transpose()?;
    let mut fired = HashSet::new();
    if previous.as_ref() == Some(snapshot) {
        return Ok(fired);
    }
    for (number, row) in snapshot.as_object().ok_or("Invalid review snapshot")? {
        let old = previous.as_ref().map(|v| &v[number]);
        let initial = previous.is_none();
        let assigned = recipe.scope.assigned
            && row["assigned"] == true
            && old.is_none_or(|r| r["assigned"] != true);
        let requested = recipe.scope.review_requested
            && row["requested"] == true
            && old.is_none_or(|r| r["requested"] != true);
        if (assigned || requested) && (!initial || recipe.scope.include_existing) {
            let kind = if requested {
                "pr.review_requested"
            } else {
                "pr.assigned_to_me"
            };
            let payload = json!({"kind":kind,"number":number.parse::<u64>()?,"pr":event_pr(&recipe.scope,number,&row["pr"]),"assigned":assigned,"reviewRequested":requested,"initial":initial,
                "subscription":recipe.scope,"recipe":{"script":recipe.script.name,"hash":recipe.script.hash,"source":recipe.source,"handler":trigger_name}});
            tx.reviews().append_event(
                &Uuid::new_v4().to_string(),
                &def.id,
                def.revision,
                &payload.to_string(),
                at,
            )?;
            fired.insert(number.clone());
        }
    }
    tx.reviews()
        .save_baseline(&def.id, trigger_name, &scope, &snapshot.to_string())?;
    tx.commit()?;
    Ok(fired)
}
/// Head SHAs a push baseline remembers per PR. A head seen before never counts
/// as a push again, so a lagging session cannot move it backwards and forwards.
const SEEN_HEADS: usize = 20;
/// Records head changes on linked PRs in their own baseline, independent of
/// membership. `skip` holds PRs that already produced an occurrence this poll.
fn observe_pushes(
    db: &mut Store,
    def: &Definition,
    recipe: &scripts::Resolved,
    linked: &Value,
    skip: &HashSet<String>,
    at: u64,
) -> Result<()> {
    let scope = serde_json::to_string(&recipe.scope)?;
    let trigger_name = trigger_name(recipe);
    let key = format!("{trigger_name}#pushed");
    let tx = db.transaction()?;
    let previous: Option<Value> = tx
        .reviews()
        .baseline(&def.id, &key)?
        .filter(|(s, _)| *s == scope)
        .map(|(_, s)| serde_json::from_str(&s))
        .transpose()?;
    let mut baseline = serde_json::Map::new();
    for (number, row) in linked.as_object().ok_or("Invalid linked PR snapshot")? {
        // Absent: newly linked, a first poll or a new scope; never a push.
        let old = previous
            .as_ref()
            .map(|v| &v[number])
            .filter(|o| o.is_object());
        let before = old.and_then(|o| o["head"].as_str());
        let mut seen: Vec<String> = old
            .and_then(|o| o["seen"].as_array())
            .into_iter()
            .flatten()
            .filter_map(|s| s.as_str().map(str::to_owned))
            .collect();
        // No agreement yet, or a head seen before: keep the current one.
        let head = match row["head"].as_str() {
            Some(h) if before != Some(h) && seen.iter().any(|s| s == h) => before,
            Some(h) => Some(h),
            None => before,
        };
        let mut pr = row["pr"].clone();
        for field in ["title", "author", "headBranch", "baseBranch"] {
            if pr[field].is_null()
                && let Some(value) = old.map(|o| &o["pr"][field]).filter(|v| !v.is_null())
            {
                pr[field] = value.clone();
            }
        }
        if let (Some(before), Some(head)) = (before, head)
            && before != head
            && !skip.contains(number)
        {
            let mut event_pr = event_pr(&recipe.scope, number, &pr);
            event_pr["headSha"] = json!(head);
            let payload = json!({"kind":"pr.pushed","number":number.parse::<u64>()?,"pr":event_pr,"assigned":false,"reviewRequested":false,"initial":false,
                "before":before,"checkedOut":row["checkedOut"],
                "subscription":recipe.scope,"recipe":{"script":recipe.script.name,"hash":recipe.script.hash,"source":recipe.source,"handler":trigger_name}});
            tx.reviews().append_event(
                &Uuid::new_v4().to_string(),
                &def.id,
                def.revision,
                &payload.to_string(),
                at,
            )?;
        }
        if let Some(head) = head
            && !seen.iter().any(|s| s == head)
        {
            seen.push(head.to_owned());
        }
        let excess = seen.len().saturating_sub(SEEN_HEADS);
        seen.drain(..excess);
        baseline.insert(
            number.clone(),
            json!({"pr":pr,"head":head,"seen":seen,"checkedOut":row["checkedOut"]}),
        );
    }
    let baseline = Value::Object(baseline);
    if previous.as_ref() != Some(&baseline) {
        tx.reviews()
            .save_baseline(&def.id, &key, &scope, &baseline.to_string())?;
    }
    tx.commit()?;
    Ok(())
}
/// Open PRs in the subscription's repository that a live session of this
/// automation's project tracks, from local tracking baselines and the PR pool
/// only: background tracking, and octobot hints when a stream is connected,
/// keep those current.
///
/// `head` is set only while every such session that can read GitHub agrees on
/// it, so a push is recorded once all of them have seen it, and `checkedOut`
/// (the sessions whose checkout is at that head) is then complete.
async fn linked_heads(
    app: &App,
    def: &Definition,
    scope: &GithubReview,
) -> std::result::Result<Value, String> {
    let tracked = app
        .store
        .lock()
        .unwrap()
        .tracked_prs_in_repo(&scope.host, &scope.owner, &scope.repo)
        .map_err(|_| "Could not read PR tracking")?;
    // The store is released before session metadata is read.
    let live: HashSet<String> = {
        let sessions = app.sessions.lock().unwrap();
        tracked
            .iter()
            .filter(|(id, ..)| {
                sessions.get(id).is_some_and(|s| {
                    let d = s.data.lock().unwrap();
                    !d.lifecycle.archived && d.project_id == def.project_id
                })
            })
            .map(|(id, ..)| id.clone())
            .collect()
    };
    #[derive(Default)]
    struct Linked {
        material: Value,
        heads: std::collections::BTreeSet<String>,
        checked_out: std::collections::BTreeSet<String>,
    }
    let valid_sha = |v: &Value| {
        v.as_str()
            .filter(|s| matches!(s.len(), 40 | 64) && s.bytes().all(|c| c.is_ascii_hexdigit()))
            .map(str::to_owned)
    };
    let mut linked: std::collections::BTreeMap<u64, Linked> = Default::default();
    for (id, snapshot, status, _) in &tracked {
        if !live.contains(id) {
            continue;
        }
        let Ok(Value::Object(prs)) = serde_json::from_str::<Value>(snapshot) else {
            continue;
        };
        for (number, material) in prs {
            let Some(number) = number.parse::<u64>().ok().filter(|n| *n > 0) else {
                continue;
            };
            if material["state"] != "OPEN" {
                continue;
            }
            let entry = linked.entry(number).or_default();
            // A session that cannot read GitHub keeps its last good snapshot,
            // which proves nothing about the current head.
            match valid_sha(&material["headSha"]).filter(|_| status == "ready") {
                Some(sha) => {
                    if material["headMatches"] == true {
                        entry.checked_out.insert(format!("{sha} {id}"));
                    }
                    entry.heads.insert(sha);
                    entry.material = material;
                }
                None if entry.material.is_null() => entry.material = material,
                None => {}
            }
        }
    }
    let repo = crate::github::Repository {
        host: scope.host.clone(),
        owner: scope.owner.clone(),
        name: scope.repo.clone(),
    };
    let mut rows = serde_json::Map::new();
    for (number, entry) in linked {
        let head = (entry.heads.len() == 1)
            .then(|| entry.heads.first().cloned())
            .flatten();
        let checked_out: Vec<_> = head
            .as_ref()
            .map(|head| {
                entry
                    .checked_out
                    .iter()
                    .filter_map(|e| e.strip_prefix(&format!("{head} ")).map(str::to_owned))
                    .collect()
            })
            .unwrap_or_default();
        // Stable fields only, so an unchanged PR leaves the baseline alone.
        let pooled = crate::github::pooled_pr(app, &repo, number).await;
        let field = |k: &str| pooled.as_ref().map_or(Value::Null, |p| p[k].clone());
        let m = &entry.material;
        rows.insert(
            number.to_string(),
            json!({"pr":{"kind":"pullRequest","number":number,"url":m["url"],"state":m["state"],"draft":m["draft"],
                "title":field("title"),"author":field("author"),"headBranch":field("headBranch"),"baseBranch":field("baseBranch")},
                "head":head,"checkedOut":checked_out}),
        );
    }
    Ok(Value::Object(rows))
}
pub async fn scheduler(app: App) {
    let mut timer = tokio::time::interval(std::time::Duration::from_secs(5));
    timer.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    loop {
        timer.tick().await;
        if let Err(e) = tick(&app).await {
            eprintln!(
                "Script automation: {}",
                agentworks_runtime::provider::safe_error(&e.to_string())
            );
        }
    }
}
async fn tick(app: &App) -> Result<()> {
    {
        let _communication = app.communication_lock.lock().await;
        let _run = app.run_lock.lock().await;
        scripts::reconcile(app).map_err(|(_, e)| e)?;
    }
    let defs = app.store.lock().unwrap().usable_automations()?;
    'definitions: for def in defs
        .into_iter()
        .filter(|d| d.enabled && d.script_error.is_none() && trigger(d).is_some())
    {
        if crate::service_restart::allow_start(app).is_err() {
            return Ok(());
        }
        let recipes = scripts::resolve_all(
            &app.store.lock().unwrap(),
            &app.scripts.engine(),
            trigger(&def).unwrap(),
        );
        let mut errors = Vec::new();
        match recipes {
            Err(e) => errors.push(e),
            Ok(recipes) => {
                for recipe in recipes {
                    let name = trigger_name(&recipe).to_owned();
                    // Membership and pushes fail independently: pushes need no search.
                    let membership = if recipe.scope.assigned || recipe.scope.review_requested {
                        Some(crate::github::review_requests(app, &recipe.scope).await)
                    } else {
                        None
                    };
                    let linked = if recipe.scope.pushed {
                        Some(linked_heads(app, &def, &recipe.scope).await)
                    } else {
                        None
                    };
                    let _communication = app.communication_lock.lock().await;
                    let _run = app.run_lock.lock().await;
                    if crate::service_restart::allow_start(app).is_err() {
                        return Ok(());
                    }
                    if !app
                        .store
                        .lock()
                        .unwrap()
                        .automation(&def.id)?
                        .is_some_and(|d| d.enabled && d.revision == def.revision)
                    {
                        continue 'definitions;
                    }
                    let mut fired = HashSet::new();
                    match membership {
                        Some(Ok(snapshot)) => {
                            fired = observe(
                                &mut app.store.lock().unwrap(),
                                &def,
                                &recipe,
                                &snapshot,
                                now(),
                            )?
                        }
                        Some(Err(e)) => errors.push(format!("{name}: {e}")),
                        None => {}
                    }
                    match linked {
                        Some(Ok(linked)) => observe_pushes(
                            &mut app.store.lock().unwrap(),
                            &def,
                            &recipe,
                            &linked,
                            &fired,
                            now(),
                        )?,
                        Some(Err(e)) => errors.push(format!("{name} pushes: {e}")),
                        None => {}
                    }
                }
            }
        }
        let _communication = app.communication_lock.lock().await;
        let _run = app.run_lock.lock().await;
        if crate::service_restart::allow_start(app).is_err() {
            return Ok(());
        }
        if !app
            .store
            .lock()
            .unwrap()
            .automation(&def.id)?
            .is_some_and(|d| d.enabled && d.revision == def.revision)
        {
            continue;
        }
        app.store.lock().unwrap().record_review_poll(
            &def.id,
            now() as i64,
            (!errors.is_empty()).then(|| errors.join("; ")).as_deref(),
        )?;
        let pending = app
            .store
            .lock()
            .unwrap()
            .pending_review_events(&def.id, def.revision)?;
        for (id, payload) in pending {
            dispatch(app, &def, &id, &payload).await?;
        }
    }
    Ok(())
}
fn finish(app: &App, id: &str, status: &str, detail: &str, target: Option<&str>) -> Result<()> {
    app.store
        .lock()
        .unwrap()
        .finish_review_event(id, status, detail, target)
}
async fn decide(app: &App, def: &Definition, id: &str, payload: &Value) -> Result<()> {
    let source = payload["recipe"]["source"]
        .as_str()
        .ok_or("Missing pinned script source")?;
    let mut binding = trigger(def).ok_or("Missing script binding")?.clone();
    if let Some(handler) = payload["recipe"]["handler"].as_str() {
        binding.handler = handler.into();
    }
    let recipe = scripts::resolve_source(&app.scripts.engine(), &binding, source)?;
    if payload["recipe"]["hash"] != recipe.script.hash {
        return Err("Pinned script hash does not match source".into());
    }
    let pr = &payload["pr"];
    // Read-only snapshot. Effects are authorized against live sessions later.
    let rows = crate::github::matching_sessions(
        app,
        &crate::github::SessionQuery {
            host: pr["host"].as_str().ok_or("Missing PR host")?.into(),
            owner: pr["owner"].as_str().ok_or("Missing PR owner")?.into(),
            repo: pr["repo"].as_str().ok_or("Missing PR repository")?.into(),
            number: pr["number"].as_u64().ok_or("Missing PR number")?,
        },
    )
    .map_err(|(_, e)| e)?;
    let sessions:Vec<_>=rows.into_iter().filter(|r|r["session"]["projectId"].as_str()==def.project_id.as_deref()).map(|r|{
        let s=&r["session"];
        json!({"id":s["id"],"title":s["title"],"archived":s["archived"],"status":s["status"],"provider":s["provider"],"cwd":s["cwd"],"hostId":s["hostId"],"projectId":s["projectId"],"pullRequests":[{"host":pr["host"],"owner":pr["owner"],"repo":pr["repo"],"number":pr["number"]}]})
    }).collect();
    let ctx = json!({"workflow":id,"owner":def.created_by.as_ref().map(|a|a.id.as_str()).unwrap_or("human"),"state":{},"parameters":trigger(def).unwrap().parameters,"instructions":def.prompt,"settings":{"provider":def.provider,"cwd":def.cwd,"projectId":def.project_id,"hostId":def.host_id,"model":def.model,"modelProvider":def.model_provider,"title":def.name},"sessions":sessions});
    let mut ctx = ctx;
    let descriptor = recipe.script.automation_trigger.as_ref().unwrap();
    if descriptor["settings"].is_object() {
        ctx["settings"] = descriptor["settings"].clone();
    }
    if let Some(instructions) = descriptor["instructions"].as_str() {
        ctx["instructions"] = json!(instructions);
    }
    // Occurrences recorded before pushes existed carry no kind.
    let kind = payload["kind"]
        .as_str()
        .unwrap_or(if payload["reviewRequested"] == true {
            "pr.review_requested"
        } else {
            "pr.assigned_to_me"
        });
    let mut data = json!({"pr":payload["pr"],"assigned":payload["assigned"],"reviewRequested":payload["reviewRequested"],"initial":payload["initial"],"subscription":payload["subscription"]});
    if kind == "pr.pushed" {
        data["before"] = payload["before"].clone();
        data["checkedOut"] = payload["checkedOut"].clone();
    }
    let event = json!({"id":id,"kind":kind,"data":data});
    let engine = app.scripts.engine();
    let script = recipe.script.clone();
    let (value, _) = tokio::task::spawn_blocking(move || engine.call(&script, &ctx, &event))
        .await?
        .map_err(|e| e.to_string())?;
    let effects = scripts::effects(&value)?;
    // Whatever the script says, a push is never sent back to a session whose
    // checkout already has the new head: that is usually the one that pushed.
    if kind == "pr.pushed"
        && let Some(target) = effects
            .iter()
            .filter(|e| e.kind == "queue_input")
            .filter_map(|e| e.target.as_deref())
            .find(|t| {
                payload["checkedOut"]
                    .as_array()
                    .is_some_and(|c| c.contains(&json!(t)))
            })
    {
        return Err(format!("Session {target} already has the pushed head checked out").into());
    }
    // Validate every proposed effect before accepting any of them.
    for effect in &effects {
        validate_effect(app, def, effect)?;
    }
    let actions = effects
        .iter()
        .map(|effect| Ok((effect.key.clone(), serde_json::to_string(effect)?)))
        .collect::<Result<Vec<_>>>()?;
    let decision = json!({"script":recipe.script.name,"hash":recipe.script.hash,"state":value["state"],"actions":effects});
    app.store
        .lock()
        .unwrap()
        .prepare_review_actions(id, &actions, &decision.to_string())
}
fn validate_effect(
    app: &App,
    def: &Definition,
    effect: &scripts::Effect,
) -> std::result::Result<(), String> {
    if effect.kind == "queue_input" {
        let target = crate::session(app, effect.target.as_deref().ok_or("Missing target")?)
            .map_err(|(_, e)| e)?;
        let data = target.data.lock().unwrap();
        if data.lifecycle.archived || data.project_id != def.project_id {
            return Err("The selected session was archived or moved to another project".into());
        }
    }
    if effect.kind == "start_session" {
        let settings: scripts::Settings =
            serde_json::from_value(effect.settings.clone().ok_or("Missing settings")?)
                .map_err(|e| e.to_string())?;
        if Some(settings.project_id.as_str()) != def.project_id.as_deref()
            || settings.host_id != def.host_id
        {
            return Err("Actions must use the automation's project and execution host".into());
        }
        if let Some(workspace) = &effect.workspace {
            serde_json::from_value::<crate::worktrees::Workspace>(workspace.clone())
                .map_err(|e| e.to_string())?;
        }
    }
    Ok(())
}
async fn dispatch(app: &App, def: &Definition, id: &str, payload: &Value) -> Result<()> {
    if def.project_id.is_none() {
        return finish(
            app,
            id,
            "skipped",
            "The review project no longer exists",
            None,
        );
    }
    if let Some(error) = &def.script_error {
        return finish(app, id, "skipped", error, None);
    }
    if let Err(reason) = author_permits(app, def) {
        return finish(app, id, "skipped", &reason, None);
    }
    let scope: GithubReview = serde_json::from_value(payload["subscription"].clone())?;
    if !app
        .catalog
        .lock()
        .unwrap()
        .data
        .github
        .connections
        .iter()
        .any(|c| {
            c.enabled
                && c.host.eq_ignore_ascii_case(&scope.host)
                && c.login.eq_ignore_ascii_case(&scope.login)
        })
    {
        return finish(
            app,
            id,
            "skipped",
            "The selected GitHub account is disabled",
            None,
        );
    }
    let enabled = app
        .store
        .lock()
        .unwrap()
        .enabled_automation_source(
            payload["recipe"]["script"]
                .as_str()
                .ok_or("Missing script name")?,
        )?
        .is_some();
    if !enabled {
        return finish(
            app,
            id,
            "skipped",
            "The automation script is missing or disabled",
            None,
        );
    }
    let prepared = app.store.lock().unwrap().review_prepared(id)?;
    if !prepared && let Err(e) = decide(app, def, id, payload).await {
        return finish(
            app,
            id,
            "skipped",
            &format!("Script decision failed: {e}"),
            None,
        );
    }
    let actions: Vec<(String, scripts::Effect, String, Option<String>)> =
        app.store.lock().unwrap().review_actions(id)?;
    let mut target = None;
    let mut count = 0;
    for (key, effect, status, previous_target) in actions {
        if status == "completed" {
            target = previous_target.or(target);
            count += 1;
            continue;
        }
        if effect.kind == "skip" {
            return finish(
                app,
                id,
                "skipped",
                effect.detail.as_deref().unwrap_or("Skipped by script"),
                None,
            );
        }
        match perform(app, def, id, &key, &effect).await {
            Ok(session) => {
                app.store
                    .lock()
                    .unwrap()
                    .complete_review_action(id, &key, &session)?;
                target = Some(session);
                count += 1;
            }
            Err(error) => {
                if error.retry {
                    app.store.lock().unwrap().review_retry_detail(
                        id,
                        &format!("Dispatch will retry: {}", error.reason),
                    )?;
                    return Ok(());
                }
                return finish(app, id, "skipped", &error.reason, target.as_deref());
            }
        }
    }
    finish(
        app,
        id,
        "completed",
        &format!("Script dispatched {count} action(s)"),
        target.as_deref(),
    )
}
struct EffectFailure {
    reason: String,
    retry: bool,
}
impl From<String> for EffectFailure {
    fn from(reason: String) -> Self {
        Self {
            reason,
            retry: false,
        }
    }
}
impl From<&str> for EffectFailure {
    fn from(reason: &str) -> Self {
        reason.to_owned().into()
    }
}
async fn perform(
    app: &App,
    def: &Definition,
    id: &str,
    key: &str,
    effect: &scripts::Effect,
) -> std::result::Result<String, EffectFailure> {
    let request = format!("github:{id}:{key}");
    if effect.kind == "queue_input" {
        let target = effect.target.as_deref().ok_or("Missing target")?;
        let s = crate::session(app, target).map_err(|(status, reason)| EffectFailure {
            reason,
            retry: status.is_server_error(),
        })?;
        {
            let d = s.data.lock().unwrap();
            if d.lifecycle.archived || d.project_id != def.project_id {
                return Err("The selected session was archived or moved to another project".into());
            }
        }
        let _ = crate::input_queue::enqueue_locked(
            app,
            target,
            effect.prompt.as_deref().unwrap(),
            &request,
            true,
        )
        .map_err(|(status, reason)| EffectFailure {
            reason,
            retry: status.is_server_error(),
        })?;
        return Ok(target.into());
    }
    let settings: scripts::Settings =
        serde_json::from_value(effect.settings.clone().unwrap()).map_err(|e| e.to_string())?;
    let mut workspace = effect
        .workspace
        .clone()
        .map(serde_json::from_value::<crate::worktrees::Workspace>)
        .transpose()
        .map_err(|e| e.to_string())?;
    if let Some(w) = &mut workspace
        && w.mode == crate::worktrees::Mode::NewWorktree
        && w.branch.is_none()
    {
        w.branch = Some(format!("automation-{id}-{key}"));
    }
    let link = workspace
        .as_ref()
        .and_then(|w| w.pull_request.as_ref())
        .map(|pr| crate::github::Link {
            host: pr.host.clone(),
            owner: pr.owner.clone(),
            repo: pr.repo.clone(),
            kind: "pullRequest".into(),
            number: pr.number,
        });
    let Json(session) = create_session(
        State(app.clone()),
        Json(Create {
            workspace,
            provider: settings.provider,
            cwd: settings.cwd,
            title: settings.title,
            model: settings.model,
            model_provider: settings.model_provider,
            project_id: Some(settings.project_id),
            host_id: Some(settings.host_id),
            role: settings.role,
            automation: Some(Origin {
                automation_id: def.id.clone(),
                name: def.name.clone(),
                run_id: Uuid::new_v4().to_string(),
                request_id: request,
                initiated_by: None,
                outcome: Some("dispatched".into()),
            }),
            queued_prompt: effect.prompt.clone(),
            ..Default::default()
        }),
    )
    .await
    .map_err(|(status, reason)| EffectFailure {
        reason,
        retry: status.is_server_error(),
    })?;
    let target = session["id"].as_str().ok_or("Missing session ID")?;
    if let Some(link) = link {
        let mut catalog = app.catalog.lock().unwrap();
        let mut config = catalog.data.github.clone();
        let links = config.links.entry(target.into()).or_default();
        if !links.contains(&link) {
            links.push(link);
            catalog.github(config).map_err(|e| EffectFailure {
                reason: e.to_string(),
                retry: true,
            })?;
        }
    }
    Ok(target.into())
}
pub(super) fn poll_status(app: &App, id: &str) -> Value {
    app.store
        .lock()
        .unwrap()
        .review_poll_status(id)
        .ok()
        .flatten()
        .unwrap_or(Value::Null)
}
#[cfg(test)]
mod tests {
    use super::*;
    fn definition() -> Definition {
        serde_json::from_value(json!({"id":"review","name":"Review queue","provider":"demo","model":null,"cwd":"/","locationId":"l","hostId":"local","projectId":"p","prompt":"Review correctness and tests.","enabled":true,"created":1,"updated":1,"revision":1,
            "workflow":{"version":1,"trigger":{"kind":"script","script":"github_review.star","parameters":{}},"steps":[{"kind":"agent","text":"Review correctness and tests."}]}})).unwrap()
    }
    fn snapshot(number: u64, assigned: bool, requested: bool, sha: &str) -> Value {
        json!({number.to_string():{"assigned":assigned,"requested":requested,"pr":{"number":number,"headSha":sha}}})
    }
    fn events(db: &rusqlite::Connection) -> Vec<(String, Value)> {
        let mut q = db
            .prepare("SELECT id,payload FROM automation_events ORDER BY created,id")
            .unwrap();
        q.query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?)))
            .unwrap()
            .map(|r| {
                let (id, payload) = r.unwrap();
                (id, serde_json::from_str(&payload).unwrap())
            })
            .collect()
    }
    fn attach(app: &App, id: &str, number: u64) {
        app.catalog.lock().unwrap().data.github.links.insert(
            id.into(),
            vec![crate::github::Link {
                host: "github.com".into(),
                owner: "team".into(),
                repo: "repo".into(),
                kind: "pullRequest".into(),
                number,
            }],
        );
    }
    fn configure(f: &crate::github_tracking::tests::Fixture) -> Definition {
        configure_with(f, json!({}))
    }
    /// `extra` overrides fields of the generator form, e.g. `{"pushed":true}`.
    fn configure_with(f: &crate::github_tracking::tests::Fixture, extra: Value) -> Definition {
        let mut def = definition();
        def.cwd = f.s.cwd().to_string_lossy().into_owned();
        f.app
            .catalog
            .lock()
            .unwrap()
            .data
            .projects
            .push(serde_json::from_value(json!({"id":"p","name":"Reviews"})).unwrap());
        f.s.data.lock().unwrap().project_id = Some("p".into());
        crate::input_queue::initialize(&f.app).unwrap();
        let recipe = recipe_with(&def, &extra);
        def.script_hash = Some(recipe.script.hash.clone());
        f.app
            .store
            .lock()
            .unwrap()
            .save_automation_source(&def, None, None, Some(&recipe.source))
            .unwrap();
        def
    }
    fn observe_app(app: &App, def: &Definition, value: &Value, at: u64) {
        let mut store = app.store.lock().unwrap();
        let recipe =
            scripts::resolve(&store, &app.scripts.engine(), trigger(def).unwrap()).unwrap();
        super::observe(&mut store, def, &recipe, value, at).unwrap();
    }
    fn recipe(def: &Definition) -> scripts::Resolved {
        recipe_with(def, &json!({}))
    }
    fn recipe_with(def: &Definition, extra: &Value) -> scripts::Resolved {
        let mut form = json!({"host":"github.com","repo":"team/repo","account":"fixture","settings":{"provider":def.provider,"cwd":def.cwd,"projectId":"p","hostId":"local","title":def.name},"steps":[{"kind":"agent","text":def.prompt}]});
        for (k, v) in extra.as_object().unwrap() {
            form[k] = v.clone();
        }
        let form = serde_json::from_value(form).unwrap();
        let source = super::super::generator::generate(&form).unwrap();
        scripts::resolve_source(
            &agentworks_starlark::engine::Engine::new().unwrap(),
            trigger(def).unwrap(),
            &source,
        )
        .unwrap()
    }
    fn observe(db: &mut Store, def: &Definition, value: &Value, at: u64) -> Result<()> {
        super::observe(db, def, &recipe(def), value, at).map(drop)
    }
    #[test]
    fn script_bindings_are_untimed_and_validated() {
        let mut def = definition();
        assert!(def.workflow.clone().unwrap().compile().is_ok());
        assert!(def.timed().is_none());
        assert!(def.workflow.as_ref().unwrap().trigger.timing().is_none());
        if let Trigger::Script(t) = &mut def.workflow.as_mut().unwrap().trigger {
            t.script = "../unsafe.star".into();
        }
        assert!(def.workflow.unwrap().compile().is_err());
    }
    #[test]
    fn membership_edges_baseline_and_reopen_are_durable() {
        let path = std::env::temp_dir().join(format!("review-events-{}.sqlite3", Uuid::new_v4()));
        let mut def = definition();
        {
            let mut store = crate::store::Store::open(&path).unwrap();
            observe(&mut store, &def, &snapshot(17, true, true, "a"), 1).unwrap();
            assert!(events(&store.test_connection()).is_empty()); // baseline does not sweep backlog
            observe(&mut store, &def, &snapshot(17, true, true, "b"), 2).unwrap();
            assert!(events(&store.test_connection()).is_empty()); // pushes are not new requests
            observe(&mut store, &def, &snapshot(17, true, false, "b"), 3).unwrap();
        }
        {
            let mut store = crate::store::Store::open(&path).unwrap();
            observe(&mut store, &def, &snapshot(17, true, true, "b"), 4).unwrap();
            let rows = events(&store.test_connection());
            assert_eq!(rows.len(), 1);
            assert_eq!(rows[0].1["reviewRequested"], true);
            assert_eq!(rows[0].1["assigned"], false);
            observe(&mut store, &def, &snapshot(17, true, true, "b"), 5).unwrap();
            assert_eq!(events(&store.test_connection()).len(), 1);
            // An invalid/failed observation cannot erase membership.
            assert!(observe(&mut store, &def, &Value::Null, 6).is_err());
            observe(&mut store, &def, &snapshot(17, true, true, "b"), 7).unwrap();
            assert_eq!(events(&store.test_connection()).len(), 1);
            observe(&mut store, &def, &json!({}), 8).unwrap();
            observe(&mut store, &def, &snapshot(17, true, true, "c"), 9).unwrap();
            assert_eq!(events(&store.test_connection()).len(), 2); // removed then re-added
            def.id = "include-existing".into();
            let mut backlog = recipe(&def);
            backlog.scope.include_existing = true;
            super::observe(
                &mut store,
                &def,
                &backlog,
                &snapshot(18, true, true, "d"),
                10,
            )
            .unwrap();
            assert_eq!(events(&store.test_connection()).len(), 3);
        }
        for suffix in ["", "-wal", "-shm", ".lock"] {
            let _ = std::fs::remove_file(format!("{}{suffix}", path.display()));
        }
        let _ = std::fs::remove_file(path.with_extension("sqlite3.lock"));
    }
    #[tokio::test]
    async fn existing_session_queue_replay_and_busy_reviews_do_not_hold_event_runs_open() {
        let f = crate::github_tracking::tests::Fixture::new().await;
        let def = configure(&f);
        attach(&f.app, &f.s.id, 17);
        observe_app(&f.app, &def, &json!({}), 1);
        observe_app(&f.app, &def, &snapshot(17, true, true, &"a".repeat(40)), 2);
        let (id, payload) = events(&f.app.store.lock().unwrap().test_connection()).remove(0);
        f.s.data.lock().unwrap().status = "idle".into();
        dispatch(&f.app, &def, &id, &payload).await.unwrap();
        assert_eq!(f.s.data.lock().unwrap().input_queue.items.len(), 1);
        let runs = f
            .app
            .store
            .lock()
            .unwrap()
            .automation_runs(&def.id)
            .unwrap();
        assert_eq!(runs[0]["status"], "completed");
        assert_eq!(runs[0]["sessionId"], f.s.id);
        assert!(
            f.s.data.lock().unwrap().input_queue.items[0]
                .text
                .contains(&"a".repeat(40))
        );
        // Lost acknowledgement after queue acceptance; durable bindings dedup.
        f.app
            .store
            .lock()
            .unwrap()
            .test_connection()
            .execute(
                "UPDATE automation_events SET status='pending' WHERE id=?1",
                [&id],
            )
            .unwrap();
        dispatch(&f.app, &def, &id, &payload).await.unwrap();
        assert_eq!(f.s.data.lock().unwrap().input_queue.items.len(), 1);
        observe_app(&f.app, &def, &json!({}), 3);
        observe_app(&f.app, &def, &snapshot(17, true, true, &"b".repeat(40)), 4);
        let (id, payload) = events(&f.app.store.lock().unwrap().test_connection()).remove(1);
        {
            let mut d = f.s.data.lock().unwrap();
            d.status = "running".into();
            d.input_queue.ready = false;
        }
        dispatch(&f.app, &def, &id, &payload).await.unwrap();
        let d = f.s.data.lock().unwrap();
        assert_eq!(d.input_queue.items.len(), 2);
        drop(d);
        assert!(
            f.app
                .store
                .lock()
                .unwrap()
                .automation_runs(&def.id)
                .unwrap()
                .iter()
                .all(|r| r["status"] == "completed")
        );
    }
    #[tokio::test]
    async fn ambiguous_matches_skip_and_archived_sessions_do_not_receive_inputs() {
        let f = crate::github_tracking::tests::Fixture::new().await;
        let def = configure(&f);
        attach(&f.app, &f.s.id, 17);
        let Json(other) = create_session(
            State(f.app.clone()),
            Json(Create {
                provider: "demo".into(),
                cwd: def.cwd.clone(),
                project_id: Some("p".into()),
                ..Default::default()
            }),
        )
        .await
        .unwrap();
        let other_id = other["id"].as_str().unwrap();
        attach(&f.app, other_id, 17);
        observe_app(&f.app, &def, &json!({}), 1);
        observe_app(&f.app, &def, &snapshot(17, true, true, &"a".repeat(40)), 2);
        let (id, payload) = events(&f.app.store.lock().unwrap().test_connection()).remove(0);
        dispatch(&f.app, &def, &id, &payload).await.unwrap();
        let runs = f
            .app
            .store
            .lock()
            .unwrap()
            .automation_runs(&def.id)
            .unwrap();
        assert_eq!(runs[0]["status"], "skipped");
        assert!(
            runs[0]["detail"]
                .as_str()
                .unwrap()
                .contains("Multiple matching")
        );
        assert!(f.s.data.lock().unwrap().input_queue.items.is_empty());
        f.app
            .sessions
            .lock()
            .unwrap()
            .get(other_id)
            .unwrap()
            .data
            .lock()
            .unwrap()
            .lifecycle
            .archived = true;
        observe_app(&f.app, &def, &json!({}), 3);
        observe_app(&f.app, &def, &snapshot(17, true, true, &"a".repeat(40)), 4);
        let (id, payload) = events(&f.app.store.lock().unwrap().test_connection()).remove(1);
        dispatch(&f.app, &def, &id, &payload).await.unwrap();
        assert_eq!(f.s.data.lock().unwrap().input_queue.items.len(), 1);
    }
    #[tokio::test]
    async fn new_reviews_get_pinned_worktrees_and_creation_replay_is_idempotent() {
        let f = crate::github_tracking::tests::Fixture::new().await;
        let def = configure(&f);
        let sha = String::from_utf8(
            std::process::Command::new("git")
                .args(["rev-parse", "HEAD"])
                .current_dir(&def.cwd)
                .output()
                .unwrap()
                .stdout,
        )
        .unwrap()
        .trim()
        .to_owned();
        observe_app(&f.app, &def, &json!({}), 1);
        observe_app(&f.app, &def, &snapshot(17, false, true, &sha), 2);
        let (id, payload) = events(&f.app.store.lock().unwrap().test_connection()).remove(0);
        dispatch(&f.app, &def, &id, &payload).await.unwrap();
        let runs = f
            .app
            .store
            .lock()
            .unwrap()
            .automation_runs(&def.id)
            .unwrap();
        assert_eq!(runs.len(), 1);
        assert_eq!(runs[0]["status"], "completed");
        let target = runs[0]["sessionId"].as_str().unwrap();
        assert_ne!(target, f.s.id);
        let s = crate::session(&f.app, target).unwrap();
        assert_ne!(s.cwd(), f.s.cwd());
        let actual = std::process::Command::new("git")
            .args(["rev-parse", "HEAD"])
            .current_dir(s.cwd())
            .output()
            .unwrap();
        assert_eq!(String::from_utf8(actual.stdout).unwrap().trim(), sha);
        assert_eq!(
            s.data
                .lock()
                .unwrap()
                .automation
                .as_ref()
                .unwrap()
                .outcome
                .as_deref(),
            Some("dispatched")
        );
        let n = f.app.sessions.lock().unwrap().len();
        f.app
            .store
            .lock()
            .unwrap()
            .test_connection()
            .execute(
                "UPDATE automation_events SET status='pending' WHERE id=?1",
                [&id],
            )
            .unwrap();
        dispatch(&f.app, &def, &id, &payload).await.unwrap();
        assert_eq!(f.app.sessions.lock().unwrap().len(), n);
        // Another PR starts while this review is still alive.
        observe_app(&f.app, &def, &json!({}), 3);
        observe_app(&f.app, &def, &snapshot(18, true, false, &sha), 4);
        let (id, payload) = events(&f.app.store.lock().unwrap().test_connection()).remove(1);
        dispatch(&f.app, &def, &id, &payload).await.unwrap();
        assert_eq!(f.app.sessions.lock().unwrap().len(), n + 1);
        assert!(
            f.app
                .store
                .lock()
                .unwrap()
                .automation_runs(&def.id)
                .unwrap()
                .iter()
                .all(|r| r["status"] == "completed")
        );
    }
    #[tokio::test]
    async fn edits_cancel_pending_events_and_pause_rearms_the_baseline() {
        let f = crate::github_tracking::tests::Fixture::new().await;
        let mut def = configure(&f);
        observe_app(&f.app, &def, &json!({}), 1);
        observe_app(&f.app, &def, &snapshot(17, true, true, "a"), 2);
        def.revision += 1;
        f.app
            .store
            .lock()
            .unwrap()
            .save_automation(&def, None, None)
            .unwrap();
        assert_eq!(
            f.app
                .store
                .lock()
                .unwrap()
                .automation_runs(&def.id)
                .unwrap()[0]["status"],
            "skipped"
        );
        def.enabled = false;
        f.app
            .store
            .lock()
            .unwrap()
            .save_automation(&def, None, None)
            .unwrap();
        def.enabled = true;
        f.app
            .store
            .lock()
            .unwrap()
            .save_automation(&def, None, None)
            .unwrap();
        observe_app(&f.app, &def, &snapshot(17, true, true, "a"), 3);
        assert_eq!(
            events(&f.app.store.lock().unwrap().test_connection()).len(),
            1
        );
    }
    #[tokio::test]
    async fn background_ticks_preserve_baseline_on_failure_and_share_cached_membership() {
        let mut f = crate::github_tracking::tests::Fixture::new().await;
        let def = configure(&f);
        attach(&f.app, &f.s.id, 17);
        let scope = &recipe(&def).scope;
        f.app
            .github
            .seed_review_requests(scope, snapshot(17, true, true, &"a".repeat(40)))
            .await;
        tick(&f.app).await.unwrap();
        assert!(events(&f.app.store.lock().unwrap().test_connection()).is_empty());
        // Disabled account is an unavailable poll, never an empty membership.
        f.app.catalog.lock().unwrap().data.github.connections[0].enabled = false;
        tick(&f.app).await.unwrap();
        assert!(poll_status(&f.app, &def.id)["error"].as_str().is_some());
        f.app.catalog.lock().unwrap().data.github.connections[0].enabled = true;
        // Simulate losing the in-memory hub on restart. The stored baseline
        // must still suppress a duplicate initial request.
        f.app.github = std::sync::Arc::new(crate::github::Hub::default());
        f.app
            .github
            .seed_review_requests(scope, snapshot(17, true, true, &"a".repeat(40)))
            .await;
        tick(&f.app).await.unwrap();
        assert!(events(&f.app.store.lock().unwrap().test_connection()).is_empty());
        f.app
            .github
            .seed_review_requests(scope, snapshot(17, true, false, &"a".repeat(40)))
            .await;
        tick(&f.app).await.unwrap();
        f.app
            .github
            .seed_review_requests(scope, snapshot(17, true, true, &"b".repeat(40)))
            .await;
        tick(&f.app).await.unwrap();
        assert_eq!(f.s.data.lock().unwrap().input_queue.items.len(), 1);
        assert_eq!(
            f.app
                .store
                .lock()
                .unwrap()
                .automation_runs(&def.id)
                .unwrap()[0]["status"],
            "completed"
        );
        tick(&f.app).await.unwrap();
        assert_eq!(f.s.data.lock().unwrap().input_queue.items.len(), 1);
    }
    #[tokio::test]
    async fn agent_authors_need_live_prompt_authority_before_dispatch() {
        let f = crate::github_tracking::tests::Fixture::new().await;
        let mut def = configure(&f);
        def.created_by = Some(Author {
            id: f.s.id.clone(),
            title: "Review coordinator".into(),
        });
        attach(&f.app, &f.s.id, 17);
        let mut access = mail::Access {
            manage_automations: true,
            start_sessions: true,
            ..Default::default()
        };
        f.app
            .store
            .lock()
            .unwrap()
            .save_access(&f.s.id, &access)
            .unwrap();
        observe_app(&f.app, &def, &json!({}), 1);
        observe_app(&f.app, &def, &snapshot(17, true, true, &"a".repeat(40)), 2);
        let (id, payload) = events(&f.app.store.lock().unwrap().test_connection()).remove(0);
        dispatch(&f.app, &def, &id, &payload).await.unwrap();
        let runs = f
            .app
            .store
            .lock()
            .unwrap()
            .automation_runs(&def.id)
            .unwrap();
        assert_eq!(runs[0]["status"], "skipped");
        assert!(
            runs[0]["detail"]
                .as_str()
                .unwrap()
                .contains("prompt_sessions")
        );
        assert!(f.s.data.lock().unwrap().input_queue.items.is_empty());
        access.prompt_sessions = true;
        f.app
            .store
            .lock()
            .unwrap()
            .save_access(&f.s.id, &access)
            .unwrap();
        observe_app(&f.app, &def, &json!({}), 3);
        observe_app(&f.app, &def, &snapshot(17, true, true, &"b".repeat(40)), 4);
        let (id, payload) = events(&f.app.store.lock().unwrap().test_connection()).remove(1);
        dispatch(&f.app, &def, &id, &payload).await.unwrap();
        assert_eq!(f.s.data.lock().unwrap().input_queue.items.len(), 1);
    }
    #[tokio::test]
    async fn deleting_the_project_pauses_review_subscriptions_and_cancels_pending_dispatch() {
        let f = crate::github_tracking::tests::Fixture::new().await;
        let def = configure(&f);
        observe_app(&f.app, &def, &json!({}), 1);
        observe_app(&f.app, &def, &snapshot(17, true, true, "a"), 2);
        f.app
            .store
            .lock()
            .unwrap()
            .detach_automation_project("p")
            .unwrap();
        let saved = f
            .app
            .store
            .lock()
            .unwrap()
            .automation(&def.id)
            .unwrap()
            .unwrap();
        assert!(!saved.enabled);
        assert!(saved.project_id.is_none());
        assert_eq!(saved.revision, def.revision + 1);
        let runs = f
            .app
            .store
            .lock()
            .unwrap()
            .automation_runs(&def.id)
            .unwrap();
        assert_eq!(runs[0]["status"], "skipped");
        assert!(
            runs[0]["detail"]
                .as_str()
                .unwrap()
                .contains("project deleted")
        );
    }
    fn custom_source(body: &str, events: &str) -> String {
        format!(
            r#"load("@agentworks//workflow.star", "WorkflowContext", "Event", "Action", "parameter", "sessions_for_pr", "queue_input", "start_session", "skip")
SETTINGS = None
def custom(ctx: WorkflowContext, event: Event) -> list[Action]:
{body}
agent.register_github_trigger(custom, host="github.com", repo="team/repo", account="fixture", events={events}, settings=SETTINGS, instructions="Review correctness and tests.")
"#
        )
    }
    fn save_recipe(app: &App, source: &str) {
        let def = app
            .store
            .lock()
            .unwrap()
            .automation("review")
            .unwrap()
            .unwrap();
        let settings = json!({"provider":def.provider,"cwd":def.cwd,"projectId":def.project_id,"hostId":def.host_id,"title":def.name});
        let source = source.replace(
            "SETTINGS = None",
            &format!("SETTINGS = {}", super::super::generator::literal(&settings)),
        );
        app.scripts
            .engine()
            .compile_automation("github_review.star", &source)
            .unwrap();
        app.store
            .lock()
            .unwrap()
            .save_automation_source(&def, None, None, Some(&source))
            .unwrap();
    }
    #[tokio::test]
    async fn script_owns_registration_routing_composition_and_pinned_replay() {
        let f = crate::github_tracking::tests::Fixture::new().await;
        let def = configure(&f);
        attach(&f.app, &f.s.id, 17);
        let source = custom_source(
            "    matches = sessions_for_pr(ctx.sessions, event.data[\"pr\"])\n    return [queue_input(matches[0], \"Custom first\", key=\"one\"), queue_input(matches[0], \"Custom second\", key=\"two\")]",
            "[\"pr.review_requested\"]",
        );
        save_recipe(&f.app, &source);
        observe_app(&f.app, &def, &json!({}), 1);
        observe_app(&f.app, &def, &snapshot(17, true, false, &"a".repeat(40)), 2);
        assert!(events(&f.app.store.lock().unwrap().test_connection()).is_empty()); // subscription is script-owned
        observe_app(&f.app, &def, &snapshot(17, true, true, &"a".repeat(40)), 3);
        let (id, payload) = events(&f.app.store.lock().unwrap().test_connection()).remove(0);
        // Editing the recipe affects future events, not an already observed one.
        save_recipe(
            &f.app,
            &custom_source(
                "    return [skip(\"Custom policy: leave this PR alone\")]",
                "[\"pr.review_requested\"]",
            ),
        );
        dispatch(&f.app, &def, &id, &payload).await.unwrap();
        assert_eq!(
            f.s.data
                .lock()
                .unwrap()
                .input_queue
                .items
                .iter()
                .map(|i| i.text.as_str())
                .collect::<Vec<_>>(),
            ["Custom first", "Custom second"]
        );
        assert_eq!(f.app.sessions.lock().unwrap().len(), 1);
        // Lose both action acknowledgements: the queue bindings still dedup.
        f.app
            .store
            .lock()
            .unwrap()
            .test_connection()
            .execute(
                "UPDATE automation_event_actions SET status='pending' WHERE event_id=?1",
                [&id],
            )
            .unwrap();
        f.app
            .store
            .lock()
            .unwrap()
            .test_connection()
            .execute(
                "UPDATE automation_events SET status='pending' WHERE id=?1",
                [&id],
            )
            .unwrap();
        dispatch(&f.app, &def, &id, &payload).await.unwrap();
        assert_eq!(f.s.data.lock().unwrap().input_queue.items.len(), 2);
        observe_app(&f.app, &def, &json!({}), 4);
        observe_app(&f.app, &def, &snapshot(17, true, true, &"b".repeat(40)), 5);
        let (id, payload) = events(&f.app.store.lock().unwrap().test_connection()).remove(1);
        dispatch(&f.app, &def, &id, &payload).await.unwrap();
        assert_eq!(f.s.data.lock().unwrap().input_queue.items.len(), 2);
        assert!(
            f.app
                .store
                .lock()
                .unwrap()
                .automation_runs(&def.id)
                .unwrap()
                .iter()
                .any(|r| r["status"] == "skipped"
                    && r["detail"].as_str().unwrap().contains("Custom policy"))
        );
    }
    #[tokio::test]
    async fn invalid_or_cross_project_effects_are_rejected_before_any_effect() {
        let f = crate::github_tracking::tests::Fixture::new().await;
        let def = configure(&f);
        attach(&f.app, &f.s.id, 17);
        let source = custom_source(
            "    settings = dict(ctx.settings)\n    settings[\"projectId\"] = \"another-project\"\n    return [queue_input(ctx.sessions[0], \"must not dispatch\"), start_session(settings=settings, prompt=\"forbidden\")]",
            "[\"pr.assigned_to_me\"]",
        );
        save_recipe(&f.app, &source);
        observe_app(&f.app, &def, &json!({}), 1);
        observe_app(&f.app, &def, &snapshot(17, true, true, &"a".repeat(40)), 2);
        let (id, payload) = events(&f.app.store.lock().unwrap().test_connection()).remove(0);
        dispatch(&f.app, &def, &id, &payload).await.unwrap();
        assert!(f.s.data.lock().unwrap().input_queue.items.is_empty());
        assert_eq!(f.app.sessions.lock().unwrap().len(), 1);
        let runs = f
            .app
            .store
            .lock()
            .unwrap()
            .automation_runs(&def.id)
            .unwrap();
        assert_eq!(runs[0]["status"], "skipped");
        assert!(
            runs[0]["detail"]
                .as_str()
                .unwrap()
                .contains("project and execution host")
        );
    }
    #[tokio::test]
    async fn generated_file_settings_and_instructions_drive_dispatch() {
        let f = crate::github_tracking::tests::Fixture::new().await;
        configure(&f);
        let form=serde_json::from_value(json!({"host":"github.com","repo":"team/repo","account":"fixture","settings":{"provider":"demo","cwd":f.s.cwd(),"projectId":"p","hostId":"local","title":"From the file"},"steps":[{"kind":"agent","text":"The file owns this prompt."}]})).unwrap();
        let source = super::super::generator::generate(&form).unwrap();
        let Json(created) = crate::automations::create(
            State(f.app.clone()),
            Json(
                serde_json::from_value(json!({"name":"Source authority","source":source})).unwrap(),
            ),
        )
        .await
        .unwrap();
        let mut def = f
            .app
            .store
            .lock()
            .unwrap()
            .automation(created["id"].as_str().unwrap())
            .unwrap()
            .unwrap();
        // The catalog fields are only an index/fallback for older bindings.
        def.provider = "not-a-harness".into();
        def.prompt = "stale indexed instructions".into();
        let sha = String::from_utf8(
            std::process::Command::new("git")
                .args(["rev-parse", "HEAD"])
                .current_dir(f.s.cwd())
                .output()
                .unwrap()
                .stdout,
        )
        .unwrap()
        .trim()
        .to_owned();
        observe_app(&f.app, &def, &json!({}), 1);
        observe_app(&f.app, &def, &snapshot(17, true, true, &sha), 2);
        let (id, payload) = events(&f.app.store.lock().unwrap().test_connection()).remove(0);
        dispatch(&f.app, &def, &id, &payload).await.unwrap();
        let run = f
            .app
            .store
            .lock()
            .unwrap()
            .automation_runs(&def.id)
            .unwrap()
            .remove(0);
        assert_eq!(run["status"], "completed");
        let session = crate::session(&f.app, run["sessionId"].as_str().unwrap()).unwrap();
        assert_eq!(session.provider, "demo");
        let effect: String = f
            .app
            .store
            .lock()
            .unwrap()
            .test_connection()
            .query_row(
                "SELECT payload FROM automation_event_actions WHERE event_id=?1",
                [id],
                |r| r.get(0),
            )
            .unwrap();
        assert!(effect.contains("The file owns this prompt."));
        assert!(!effect.contains("stale indexed instructions"));
    }
    #[tokio::test]
    async fn multiple_named_triggers_share_one_automation_and_poll_cache_without_sharing_cursors() {
        let f = crate::github_tracking::tests::Fixture::new().await;
        let def = configure(&f);
        attach(&f.app, &f.s.id, 17);
        let source = recipe(&def).source.replace(
            "events = [\"pr.assigned_to_me\", \"pr.review_requested\"]",
            "events = [\"pr.assigned_to_me\"]",
        );
        let source = format!(
            "{source}\nagent.register_github_trigger(review_requested,name=\"review-again\",host=\"github.com\",repo=\"team/repo\",account=\"fixture\",events=[\"pr.review_requested\"],settings=SETTINGS,instructions=instruction_steps(STEPS),steps=STEPS)\n"
        );
        let Json(saved) = crate::automations::update(
            State(f.app.clone()),
            axum::extract::Path(def.id.clone()),
            Json(serde_json::from_value(json!({"source":source})).unwrap()),
        )
        .await
        .unwrap();
        let def = f
            .app
            .store
            .lock()
            .unwrap()
            .automation(saved["id"].as_str().unwrap())
            .unwrap()
            .unwrap();
        let scope = scripts::resolve_all(
            &f.app.store.lock().unwrap(),
            &f.app.scripts.engine(),
            trigger(&def).unwrap(),
        )
        .unwrap()
        .remove(0)
        .scope;
        f.app.github.seed_review_requests(&scope, json!({})).await;
        tick(&f.app).await.unwrap();
        assert!(events(&f.app.store.lock().unwrap().test_connection()).is_empty());
        f.app
            .github
            .seed_review_requests(&scope, snapshot(17, false, true, &"a".repeat(40)))
            .await;
        tick(&f.app).await.unwrap();
        let rows = events(&f.app.store.lock().unwrap().test_connection());
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].1["recipe"]["handler"], "review-again");
        assert_eq!(f.s.data.lock().unwrap().input_queue.items.len(), 1);
        f.app
            .github
            .seed_review_requests(&scope, snapshot(17, true, true, &"a".repeat(40)))
            .await;
        tick(&f.app).await.unwrap();
        assert_eq!(
            events(&f.app.store.lock().unwrap().test_connection()).len(),
            2
        );
        assert_eq!(f.s.data.lock().unwrap().input_queue.items.len(), 2);
        assert_eq!(
            f.app
                .store
                .lock()
                .unwrap()
                .test_connection()
                .query_row(
                    "SELECT count(*) FROM automation_trigger_baselines WHERE automation_id=?1",
                    [&def.id],
                    |r| r.get::<_, i64>(0)
                )
                .unwrap(),
            2
        );
        let Json(page) = crate::automations::list(State(f.app.clone()))
            .await
            .unwrap();
        assert_eq!(page.as_array().unwrap().len(), 1);
        assert_eq!(page[0]["registrations"].as_array().unwrap().len(), 2);
    }

    /// One session's PR tracking baseline: PR `number` at `sha`, as tracking stores it.
    fn track(
        f: &crate::github_tracking::tests::Fixture,
        session: &str,
        number: u64,
        sha: &str,
        status: &str,
        at: i64,
        head_matches: bool,
    ) {
        let snapshot = json!({number.to_string():{"number":number,"url":format!("https://github.com/team/repo/pull/{number}"),"state":"OPEN","draft":false,"headSha":sha,"headMatches":head_matches}});
        let mut store = f.app.store.lock().unwrap();
        let tx = store.transaction().unwrap();
        tx.tracking()
            .save_baseline(&agentworks_database::tracking::BaselineWrite {
                session,
                scope: Some(&json!(["github.com", "team", "repo", "fixture", "topic"]).to_string()),
                snapshot: &snapshot.to_string(),
                status,
                observed_at: at,
                next_poll: i64::MAX,
                hooks: "",
            })
            .unwrap();
        tx.commit().unwrap();
    }
    async fn second_session(f: &crate::github_tracking::tests::Fixture) -> String {
        let req =
            serde_json::from_value(json!({"provider":"demo","cwd":f.s.cwd(),"title":"Reviewer"}))
                .unwrap();
        let Json(created) = crate::create_session(State(f.app.clone()), Json(req))
            .await
            .unwrap();
        let id = created["id"].as_str().unwrap().to_owned();
        let s = crate::session(&f.app, &id).unwrap();
        let mut d = s.data.lock().unwrap();
        d.project_id = Some("p".into());
        d.status = "idle".into();
        drop(d);
        id
    }
    fn pushes_only() -> Value {
        json!({"assigned":false,"reviewRequested":false,"pushed":true})
    }
    /// What the scheduler observes for a push subscription in one tick.
    async fn observe_pushes(f: &crate::github_tracking::tests::Fixture, def: &Definition, at: u64) {
        let recipe = {
            let store = f.app.store.lock().unwrap();
            scripts::resolve(&store, &f.app.scripts.engine(), trigger(def).unwrap()).unwrap()
        };
        assert!(recipe.scope.pushed);
        let linked = linked_heads(&f.app, def, &recipe.scope).await.unwrap();
        super::observe_pushes(
            &mut f.app.store.lock().unwrap(),
            def,
            &recipe,
            &linked,
            &HashSet::new(),
            at,
        )
        .unwrap();
    }
    fn pushes(f: &crate::github_tracking::tests::Fixture) -> Vec<(String, Value)> {
        events(f.app.store.lock().unwrap().test_connection())
            .into_iter()
            .filter(|(_, p)| p["kind"] == "pr.pushed")
            .collect()
    }
    async fn seed_author(f: &crate::github_tracking::tests::Fixture, author: &str) {
        f.app
            .github
            .seed_pool_pr("fixture", json!({"kind":"pullRequest","number":17,"title":"Fix it","author":author,"headSha":"0".repeat(40),"fetchedAt":1}))
            .await;
    }
    #[tokio::test]
    async fn pushes_to_a_linked_pr_queue_a_re_review_in_its_session() {
        let f = crate::github_tracking::tests::Fixture::new().await;
        let def = configure_with(&f, pushes_only());
        let (a, b, c) = ("a".repeat(40), "b".repeat(40), "c".repeat(40));
        let me = f.s.id.clone();
        seed_author(&f, "octocat").await;
        // Linking the PR and repeated observations are a baseline, not a push.
        track(&f, &me, 17, &a, "ready", 1, false);
        observe_pushes(&f, &def, 1).await;
        observe_pushes(&f, &def, 2).await;
        assert!(pushes(&f).is_empty());
        // Tracking that cannot read GitHub proves nothing; recovery is no push.
        track(&f, &me, 17, &a, "unavailable", 3, false);
        observe_pushes(&f, &def, 3).await;
        track(&f, &me, 17, &a, "ready", 4, false);
        observe_pushes(&f, &def, 4).await;
        assert!(pushes(&f).is_empty());

        track(&f, &me, 17, &b, "ready", 5, false);
        observe_pushes(&f, &def, 5).await;
        let (id, payload) = pushes(&f).remove(0);
        assert_eq!(payload["before"], json!(a));
        assert_eq!(payload["pr"]["headSha"], json!(b));
        assert_eq!(payload["pr"]["author"], "octocat");
        f.s.data.lock().unwrap().status = "idle".into();
        dispatch(&f.app, &def, &id, &payload).await.unwrap();
        let prompt = f.s.data.lock().unwrap().input_queue.items[0].text.clone();
        assert!(prompt.starts_with("GitHub PR push: https://github.com/team/repo/pull/17"));
        assert!(prompt.contains(&a) && prompt.contains(&b));

        // Back to a head seen before is never a push, nor is returning from it.
        track(&f, &me, 17, &a, "ready", 6, false);
        observe_pushes(&f, &def, 6).await;
        track(&f, &me, 17, &b, "ready", 7, false);
        observe_pushes(&f, &def, 7).await;
        assert_eq!(pushes(&f).len(), 1);
        // Losing the pooled copy (restart) keeps the author already known.
        f.app.github.clear_pool().await;
        // A session whose checkout already has the new head pushed it.
        track(&f, &me, 17, &c, "ready", 8, true);
        observe_pushes(&f, &def, 8).await;
        let (id, payload) = pushes(&f).remove(1);
        assert_eq!(payload["checkedOut"], json!([me]));
        assert_eq!(payload["pr"]["author"], "octocat");
        dispatch(&f.app, &def, &id, &payload).await.unwrap();
        assert_eq!(f.s.data.lock().unwrap().input_queue.items.len(), 1);
        let runs = f
            .app
            .store
            .lock()
            .unwrap()
            .automation_runs(&def.id)
            .unwrap();
        assert_eq!(runs.iter().filter(|r| r["status"] == "skipped").count(), 1);
        assert_eq!(
            runs.iter().filter(|r| r["status"] == "completed").count(),
            1
        );
    }
    #[tokio::test]
    async fn a_push_waits_for_every_session_and_goes_to_the_one_that_did_not_push() {
        let f = crate::github_tracking::tests::Fixture::new().await;
        let def = configure_with(&f, pushes_only());
        let (a, b, c) = ("a".repeat(40), "b".repeat(40), "c".repeat(40));
        let author = f.s.id.clone();
        let reviewer = second_session(&f).await;
        seed_author(&f, "octocat").await;
        track(&f, &author, 17, &a, "ready", 1, true);
        track(&f, &reviewer, 17, &a, "ready", 1, false);
        observe_pushes(&f, &def, 1).await;
        // The reviewer polls first: no push until the author's tracking agrees,
        // so the pushing checkout is known when the occurrence is recorded.
        track(&f, &reviewer, 17, &b, "ready", 2, false);
        observe_pushes(&f, &def, 2).await;
        assert!(pushes(&f).is_empty());
        track(&f, &author, 17, &b, "ready", 3, true);
        observe_pushes(&f, &def, 3).await;
        let (id, payload) = pushes(&f).remove(0);
        assert_eq!(payload["checkedOut"], json!([author]));
        f.s.data.lock().unwrap().status = "idle".into();
        dispatch(&f.app, &def, &id, &payload).await.unwrap();
        let queued = |id: &str| {
            crate::session(&f.app, id)
                .unwrap()
                .data
                .lock()
                .unwrap()
                .input_queue
                .items
                .len()
        };
        assert_eq!((queued(&author), queued(&reviewer)), (0, 1));

        // The freshest session dropping out must not move the head back to the
        // lagging session's, or forward again when it catches up.
        track(&f, &author, 17, &c, "ready", 4, true);
        observe_pushes(&f, &def, 4).await;
        track(&f, &author, 17, &c, "unavailable", 5, true);
        observe_pushes(&f, &def, 5).await;
        assert_eq!(
            pushes(&f).len(),
            1,
            "a lagging session alone cannot confirm an older head"
        );
        track(&f, &reviewer, 17, &c, "ready", 6, false);
        observe_pushes(&f, &def, 6).await;
        let all = pushes(&f);
        assert_eq!(all.len(), 2);
        assert_eq!(
            (
                all[1].1["before"].clone(),
                all[1].1["pr"]["headSha"].clone()
            ),
            (json!(b), json!(c))
        );
        assert_eq!(
            all[1].1["checkedOut"],
            json!([]),
            "unreadable sessions are not counted as checked out"
        );
    }
    #[tokio::test]
    async fn the_host_never_queues_a_push_into_the_checkout_that_has_it() {
        let f = crate::github_tracking::tests::Fixture::new().await;
        // A pre-push handler that reviews every event wherever it can.
        let def = configure_with(&f, pushes_only());
        let source = r#"load("@agentworks//workflow.star", "WorkflowContext", "Event", "Action", "queue_input", "review_prompt", "sessions_for_pr")
def review(ctx: WorkflowContext, event: Event) -> list[Action]:
    return [queue_input(sessions_for_pr(ctx.sessions, event.data["pr"])[0], review_prompt(event.data["pr"], "Review."))]
agent.register_github_trigger(review, host="github.com", repo="team/repo", account="fixture", events=["pr.pushed"], settings={"provider":"demo","cwd":"/","projectId":"p","hostId":"local"}, instructions="Review.")
"#;
        let recipe =
            scripts::resolve_source(&f.app.scripts.engine(), trigger(&def).unwrap(), source)
                .unwrap();
        let payload = json!({"kind":"pr.pushed","number":17,"pr":{"host":"github.com","owner":"team","repo":"repo","number":17,"url":"https://github.com/team/repo/pull/17","headSha":"b".repeat(40)},
            "before":"a".repeat(40),"checkedOut":[f.s.id],"subscription":recipe.scope,"recipe":{"script":recipe.script.name,"hash":recipe.script.hash,"source":source,"handler":"default"}});
        attach(&f.app, &f.s.id, 17);
        {
            let mut store = f.app.store.lock().unwrap();
            let tx = store.transaction().unwrap();
            tx.reviews()
                .append_event("loop", &def.id, def.revision, &payload.to_string(), 1)
                .unwrap();
            tx.commit().unwrap();
        }
        f.s.data.lock().unwrap().status = "idle".into();
        dispatch(&f.app, &def, "loop", &payload).await.unwrap();
        assert!(f.s.data.lock().unwrap().input_queue.items.is_empty());
        let runs = f
            .app
            .store
            .lock()
            .unwrap()
            .automation_runs(&def.id)
            .unwrap();
        assert_eq!(runs[0]["status"], "skipped");
        assert!(
            runs[0]["detail"]
                .as_str()
                .unwrap()
                .contains("already has the pushed head")
        );
    }
    #[tokio::test]
    async fn pushes_to_the_watched_accounts_own_pr_are_skipped() {
        let f = crate::github_tracking::tests::Fixture::new().await;
        let def = configure_with(&f, pushes_only());
        seed_author(&f, "Fixture").await;
        let me = f.s.id.clone();
        track(&f, &me, 17, &"a".repeat(40), "ready", 1, false);
        observe_pushes(&f, &def, 1).await;
        track(&f, &me, 17, &"b".repeat(40), "ready", 2, false);
        observe_pushes(&f, &def, 2).await;
        let (id, payload) = pushes(&f).remove(0);
        f.s.data.lock().unwrap().status = "idle".into();
        dispatch(&f.app, &def, &id, &payload).await.unwrap();
        assert!(f.s.data.lock().unwrap().input_queue.items.is_empty());
        let runs = f
            .app
            .store
            .lock()
            .unwrap()
            .automation_runs(&def.id)
            .unwrap();
        assert_eq!(runs[0]["status"], "skipped");
    }
    #[tokio::test]
    async fn ticks_detect_pushes_while_the_review_search_fails() {
        let f = crate::github_tracking::tests::Fixture::new().await;
        let def = configure_with(&f, json!({"pushed":true}));
        let me = f.s.id.clone();
        seed_author(&f, "octocat").await;
        // The review search is held back for the account on every tick.
        f.app
            .github
            .seed_failure("github.com:fixture", "Rate limited")
            .await;
        track(&f, &me, 17, &"a".repeat(40), "ready", 1, false);
        tick(&f.app).await.unwrap();
        track(&f, &me, 17, &"b".repeat(40), "ready", 2, false);
        tick(&f.app).await.unwrap();
        assert!(
            poll_status(&f.app, &def.id)["error"]
                .as_str()
                .unwrap()
                .contains("Rate limited")
        );
        assert_eq!(f.s.data.lock().unwrap().input_queue.items.len(), 1);
    }
    #[test]
    fn turning_pushes_on_keeps_the_membership_baseline() {
        let path = std::env::temp_dir().join(format!("push-scope-{}.sqlite3", Uuid::new_v4()));
        let mut db = crate::store::Store::open(&path).unwrap();
        let def = definition();
        let existing = json!({"includeExisting":true});
        let with_pushes = json!({"includeExisting":true,"pushed":true});
        let rows = snapshot(17, true, true, &"a".repeat(40));
        assert_eq!(
            super::observe(&mut db, &def, &recipe_with(&def, &existing), &rows, 1)
                .unwrap()
                .len(),
            1
        );
        assert!(
            super::observe(&mut db, &def, &recipe_with(&def, &with_pushes), &rows, 2)
                .unwrap()
                .is_empty()
        );
        assert_eq!(events(db.test_connection()).len(), 1);
        drop(db);
        let _ = std::fs::remove_file(&path);
    }
    #[test]
    fn existing_subscriptions_keep_their_baseline_scope() {
        let scope: GithubReview = serde_json::from_value(json!({"host":"github.com","owner":"team","repo":"repo","login":"fixture","assigned":true,"reviewRequested":true,"includeExisting":false})).unwrap();
        assert!(!serde_json::to_string(&scope).unwrap().contains("pushed"));
    }
}
