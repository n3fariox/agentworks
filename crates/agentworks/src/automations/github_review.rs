//! Event runs finish at durable dispatch, independently of the review session.
use super::*;
use agentworks_database::Store;
use serde_json::Value;
use std::collections::{HashMap, HashSet};
#[cfg(unix)]
use std::os::unix::process::CommandExt;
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
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub commented: bool,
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
            || !(self.assigned || self.review_requested || self.pushed || self.commented)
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
/// What push tracking knows about a PR when its membership fires: a new head
/// tracking has seen but not yet recorded, the recorded head and the heads it
/// replaced, when tracking last observed the PR, and the last head a push
/// occurrence was recorded for.
#[derive(Default)]
struct PushHint {
    new_head: Option<String>,
    head: Option<String>,
    seen: Vec<String>,
    observed_at: Option<u64>,
    fired: Option<String>,
}
impl PushHint {
    /// The head a membership occurrence should review instead of the search's,
    /// when tracking's view is the newer one. A cached search can trail
    /// tracking, but tracking can also be the one behind, so commit identity
    /// alone cannot order them: the later observation wins. Without both
    /// times, only a search head tracking already moved past gives way.
    fn review_head(&self, searched: &Value, searched_at: Option<u64>) -> Option<String> {
        let searched = searched.as_str()?;
        let tracked = self.new_head.as_ref().or(self.head.as_ref())?;
        if searched == tracked {
            return None;
        }
        let tracking_newer = match (searched_at, self.observed_at) {
            (Some(searched_at), Some(observed_at)) => observed_at > searched_at,
            _ => self.head.as_deref() == Some(searched) || self.seen.iter().any(|s| s == searched),
        };
        tracking_newer.then(|| tracked.clone())
    }
}
/// Persist transport facts and the exact script version that will handle them.
/// Returns the PR numbers that produced an occurrence, with the head each reviews.
fn observe(
    db: &mut Store,
    def: &Definition,
    recipe: &scripts::Resolved,
    snapshot: &Value,
    hints: &HashMap<String, PushHint>,
    at: u64,
) -> Result<HashMap<String, String>> {
    let Some(review_scope) = recipe.scope.as_ref() else {
        return Ok(HashMap::new());
    };
    // Membership does not depend on push selection: toggling pushes must not
    // reset it and replay existing requests.
    let scope = serde_json::to_string(&GithubReview {
        pushed: false,
        commented: false,
        ..review_scope.clone()
    })?;
    let trigger_name = trigger_name(recipe);
    let tx = db.transaction()?;
    let old = tx.reviews().baseline(&def.id, trigger_name)?;
    let previous: Option<Value> = old
        .filter(|(s, _)| *s == scope)
        .map(|(_, s)| serde_json::from_str(&s))
        .transpose()?;
    let mut fired = HashMap::new();
    if previous.as_ref() == Some(snapshot) {
        return Ok(fired);
    }
    for (number, row) in snapshot.as_object().ok_or("Invalid review snapshot")? {
        let old = previous.as_ref().map(|v| &v[number]);
        let initial = previous.is_none();
        let assigned = review_scope.assigned
            && row["assigned"] == true
            && old.is_none_or(|r| r["assigned"] != true);
        let requested = review_scope.review_requested
            && row["requested"] == true
            && old.is_none_or(|r| r["requested"] != true);
        if (assigned || requested) && (!initial || review_scope.include_existing) {
            let kind = if requested {
                "pr.review_requested"
            } else {
                "pr.assigned_to_me"
            };
            let mut pr = event_pr(review_scope, number, &row["pr"]);
            let mut payload = json!({"kind":kind,"number":number.parse::<u64>()?,"assigned":assigned,"reviewRequested":requested,"initial":initial,
                "subscription":review_scope,"recipe":{"script":recipe.script.name,"hash":recipe.script.hash,"source":recipe.source,"handler":trigger_name}});
            if let Some(hint) = hints.get(number) {
                if let Some(head) = hint.review_head(&pr["headSha"], pr["fetchedAt"].as_u64()) {
                    pr["headSha"] = json!(head);
                }
                // A head a push occurrence already sent for re-review.
                payload["pushReviewed"] = json!(
                    hint.new_head.is_none()
                        && hint.fired.is_some()
                        && pr["headSha"] == json!(hint.fired)
                );
            }
            payload["pr"] = pr;
            tx.reviews().append_event(
                &Uuid::new_v4().to_string(),
                &def.id,
                def.revision,
                &payload.to_string(),
                at,
            )?;
            if let Some(head) = payload["pr"]["headSha"].as_str() {
                fired.insert(number.clone(), head.to_owned());
            }
        }
    }
    tx.reviews()
        .save_baseline(&def.id, trigger_name, &scope, &snapshot.to_string())?;
    tx.commit()?;
    Ok(fired)
}
/// Comments have their own baseline; membership and push choices cannot reset it.
fn observe_comments(
    db: &mut Store,
    def: &Definition,
    recipe: &scripts::Resolved,
    snapshot: &Value,
    at: u64,
) -> Result<()> {
    let scope = recipe.scope.as_ref().ok_or("Missing comment scope")?;
    let key = format!("{}#commented", trigger_name(recipe));
    let identity = json!([
        "commented",
        scope.host,
        scope.owner,
        scope.repo,
        scope.login
    ])
    .to_string();
    let tx = db.transaction()?;
    let previous: Option<Value> = tx
        .reviews()
        .baseline(&def.id, &key)?
        .filter(|(s, _)| *s == identity)
        .map(|(_, s)| serde_json::from_str(&s))
        .transpose()?;
    for (number, row) in snapshot.as_object().ok_or("Invalid comment snapshot")? {
        let old = previous.as_ref().and_then(|p| p.get(number));
        let initial = old.is_none();
        if initial && !scope.include_existing {
            continue;
        }
        for (id, comment) in row["comments"].as_object().ok_or("Invalid comment list")? {
            if old.is_some_and(|p| p["comments"].get(id).is_some()) {
                continue;
            }
            let payload = json!({"kind":"pr.commented","number":number.parse::<u64>()?,
                "pr":event_pr(scope, number, &row["pr"]),"comment":comment,"initial":initial,
                "assigned":false,"reviewRequested":false,"subscription":scope,
                "recipe":{"script":recipe.script.name,"hash":recipe.script.hash,"source":recipe.source,"handler":trigger_name(recipe)}});
            tx.reviews().append_event(
                &Uuid::new_v4().to_string(),
                &def.id,
                def.revision,
                &payload.to_string(),
                at,
            )?;
        }
    }
    tx.reviews()
        .save_baseline(&def.id, &key, &identity, &snapshot.to_string())?;
    tx.commit()?;
    Ok(())
}
/// Head SHAs a push baseline remembers per PR. A head seen before never counts
/// as a push again, so a lagging session cannot move it backwards and forwards.
const SEEN_HEADS: usize = 20;
/// Push detection is scoped by repository and account only, so editing the
/// membership choices keeps its history.
fn push_scope(scope: &GithubReview) -> String {
    json!(["pushed", scope.host, scope.owner, scope.repo, scope.login]).to_string()
}
fn push_baseline(
    tx: &agentworks_database::inbox::Transaction<'_>,
    def: &Definition,
    recipe: &scripts::Resolved,
) -> Result<Option<Value>> {
    let Some(review_scope) = recipe.scope.as_ref() else {
        return Ok(None);
    };
    let key = format!("{}#pushed", trigger_name(recipe));
    let scope = push_scope(review_scope);
    Ok(tx
        .reviews()
        .baseline(&def.id, &key)?
        .filter(|(s, _)| *s == scope)
        .map(|(_, s)| serde_json::from_str(&s))
        .transpose()?)
}
/// One PR's push decision against its previous baseline row.
struct PushStep {
    row: Value,
    /// A head tracking reports that differs from the recorded one and was never seen.
    candidate: Option<String>,
    /// `(before, head, checkedOut)` when this poll records a push.
    push: Option<(String, String, Value)>,
}
/// A new head is recorded once every current tracking session reports it, or,
/// if some still disagree, once it has been the freshest for `window` ms.
/// `covered` is the head a membership occurrence reviews this poll: it becomes
/// the recorded head, and it and any pending head count as seen, so neither is
/// reported as a push later.
fn push_step(
    old: Option<&Value>,
    row: &Value,
    at: u64,
    window: u64,
    covered: Option<&str>,
) -> PushStep {
    let consume = covered.is_some();
    let heads = row["heads"].as_object().cloned().unwrap_or_default();
    let agreed = (heads.len() == 1)
        .then(|| heads.keys().next().cloned())
        .flatten();
    let freshest = agreed
        .clone()
        .or_else(|| row["freshest"].as_str().map(str::to_owned));
    let mut pr = row["pr"].clone();
    let Some(old) = old.filter(|o| o.is_object()) else {
        // Newly linked, a first poll or a new scope: a baseline, never a push.
        let seen: Vec<_> = freshest.iter().collect();
        return PushStep {
            row: json!({"pr":pr,"head":freshest,"seen":seen,"pending":null,"fired":null}),
            candidate: None,
            push: None,
        };
    };
    for field in ["title", "author", "headBranch", "baseBranch"] {
        if pr[field].is_null() && !old["pr"][field].is_null() {
            pr[field] = old["pr"][field].clone();
        }
    }
    let before = old["head"].as_str().map(str::to_owned);
    let mut seen: Vec<String> = old["seen"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|s| s.as_str().map(str::to_owned))
        .collect();
    let mut fired = old["fired"].clone();
    let candidate = freshest.filter(|h| Some(h) != before.as_ref() && !seen.contains(h));
    let (mut head, mut pending, push) = match &candidate {
        None => (before.clone(), Value::Null, None),
        Some(h) => {
            let since = old["pending"]
                .as_object()
                .filter(|p| p["head"] == json!(h))
                .and_then(|p| p["since"].as_u64())
                .unwrap_or(at);
            if consume || agreed.is_some() || at.saturating_sub(since) >= window {
                fired = json!(h);
                let push = before
                    .clone()
                    .filter(|_| !consume)
                    .map(|b| (b, h.clone(), heads.get(h).cloned().unwrap_or(json!([]))));
                (Some(h.clone()), Value::Null, push)
            } else {
                (before.clone(), json!({"head":h,"since":since}), None)
            }
        }
    };
    if let Some(covered) = covered {
        if let Some(candidate) = &candidate
            && !seen.contains(candidate)
        {
            seen.push(candidate.clone());
        }
        head = Some(covered.to_owned());
        pending = Value::Null;
        fired = json!(covered);
    }
    if let Some(head) = &head
        && !seen.contains(head)
    {
        seen.push(head.clone());
    }
    let excess = seen.len().saturating_sub(SEEN_HEADS);
    seen.drain(..excess);
    PushStep {
        row: json!({"pr":pr,"head":head,"seen":seen,"pending":pending,"fired":fired}),
        candidate,
        push,
    }
}
/// How long a new head may wait for lagging sessions before it is recorded:
/// one polling interval, by when each of them has normally refreshed.
fn push_window(app: &App, scope: &GithubReview) -> u64 {
    crate::github::poll_interval(app, &scope.host) + 60_000
}
/// Read-only push state for PRs whose membership may fire this poll.
fn push_hints(
    db: &mut Store,
    def: &Definition,
    recipe: &scripts::Resolved,
    linked: &Value,
    at: u64,
    window: u64,
) -> Result<HashMap<String, PushHint>> {
    let tx = db.transaction()?;
    let previous = push_baseline(&tx, def, recipe)?;
    let mut hints = HashMap::new();
    for (number, row) in linked.as_object().ok_or("Invalid linked PR snapshot")? {
        let old = previous.as_ref().map(|v| &v[number]);
        let step = push_step(old, row, at, window, None);
        hints.insert(
            number.clone(),
            PushHint {
                new_head: step.candidate,
                head: old.and_then(|o| o["head"].as_str()).map(str::to_owned),
                seen: old
                    .and_then(|o| o["seen"].as_array())
                    .into_iter()
                    .flatten()
                    .filter_map(|s| s.as_str().map(str::to_owned))
                    .collect(),
                observed_at: row["freshestAt"].as_u64(),
                fired: old.and_then(|o| o["fired"].as_str()).map(str::to_owned),
            },
        );
    }
    Ok(hints)
}
/// Records head changes on linked PRs in their own baseline, independent of
/// membership. `covered` holds PRs whose membership occurrence this poll
/// already reviews the new head.
fn observe_pushes(
    db: &mut Store,
    def: &Definition,
    recipe: &scripts::Resolved,
    linked: &Value,
    covered: &HashMap<String, String>,
    at: u64,
    window: u64,
) -> Result<()> {
    let trigger_name = trigger_name(recipe);
    let Some(review_scope) = recipe.scope.as_ref() else {
        return Ok(());
    };
    let tx = db.transaction()?;
    let previous = push_baseline(&tx, def, recipe)?;
    let mut baseline = serde_json::Map::new();
    for (number, row) in linked.as_object().ok_or("Invalid linked PR snapshot")? {
        let old = previous.as_ref().map(|v| &v[number]);
        let step = push_step(
            old,
            row,
            at,
            window,
            covered.get(number).map(String::as_str),
        );
        if let Some((before, head, checked_out)) = step.push {
            let mut pr = event_pr(review_scope, number, &step.row["pr"]);
            pr["headSha"] = json!(head);
            let payload = json!({"kind":"pr.pushed","number":number.parse::<u64>()?,"pr":pr,"assigned":false,"reviewRequested":false,"initial":false,
                "before":before,"checkedOut":checked_out,
                "subscription":review_scope,"recipe":{"script":recipe.script.name,"hash":recipe.script.hash,"source":recipe.source,"handler":trigger_name}});
            tx.reviews().append_event(
                &Uuid::new_v4().to_string(),
                &def.id,
                def.revision,
                &payload.to_string(),
                at,
            )?;
        }
        baseline.insert(number.clone(), step.row);
    }
    let baseline = Value::Object(baseline);
    if previous.as_ref() != Some(&baseline) {
        tx.reviews().save_baseline(
            &def.id,
            &format!("{trigger_name}#pushed"),
            &push_scope(review_scope),
            &baseline.to_string(),
        )?;
    }
    tx.commit()?;
    Ok(())
}
/// Open PRs in the subscription's repository that a live session of this
/// automation's project tracks, from local tracking baselines and the PR pool
/// only: background tracking, and octobot hints when a stream is connected,
/// keep those current.
///
/// Per PR: `heads`, each head reported by a current session (one that can read
/// GitHub and refreshed within three polling intervals) with the sessions
/// whose checkout is at it, and `freshest`, the head most recently observed.
async fn linked_heads(
    app: &App,
    def: &Definition,
    scope: &GithubReview,
    at: u64,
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
    // A failing refresh leaves the last good baseline marked ready; one that
    // has not refreshed for several of its intervals is not current.
    let logins: Vec<String> = app
        .catalog
        .lock()
        .unwrap()
        .data
        .github
        .connections
        .iter()
        .filter(|c| c.host.eq_ignore_ascii_case(&scope.host))
        .map(|c| c.login.clone())
        .collect();
    let interval = logins
        .iter()
        .map(|login| crate::github::fresh_for(app, &scope.host, login, []))
        .chain([crate::github::poll_interval(app, &scope.host)])
        .max()
        .unwrap_or(crate::github::DEFAULT_POLL_MS);
    let current_after = at.saturating_sub(3 * interval) as i64;
    #[derive(Default)]
    struct Linked {
        material: Value,
        heads: std::collections::BTreeMap<String, std::collections::BTreeSet<String>>,
        freshest: Option<(i64, String)>,
    }
    let valid_sha = |v: &Value| {
        v.as_str()
            .filter(|s| matches!(s.len(), 40 | 64) && s.bytes().all(|c| c.is_ascii_hexdigit()))
            .map(str::to_owned)
    };
    let mut linked: std::collections::BTreeMap<u64, Linked> = Default::default();
    for (id, snapshot, status, observed) in &tracked {
        if !live.contains(id) {
            continue;
        }
        let Ok(Value::Object(prs)) = serde_json::from_str::<Value>(snapshot) else {
            continue;
        };
        let current = status == "ready" && *observed >= current_after;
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
            match valid_sha(&material["headSha"]).filter(|_| current) {
                Some(sha) => {
                    let at_head = entry.heads.entry(sha.clone()).or_default();
                    if material["headMatches"] == true {
                        at_head.insert(id.clone());
                    }
                    if entry.freshest.as_ref().is_none_or(|(t, _)| observed > t) {
                        entry.freshest = Some((*observed, sha));
                    }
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
    let numbers: Vec<u64> = linked.keys().copied().collect();
    let pooled = crate::github::pooled_prs(app, &repo, &numbers).await;
    let mut rows = serde_json::Map::new();
    for (number, entry) in linked {
        // Stable fields only, so an unchanged PR leaves the baseline alone.
        let field = |k: &str| pooled.get(&number).map_or(Value::Null, |p| p[k].clone());
        let m = &entry.material;
        rows.insert(
            number.to_string(),
            json!({"pr":{"kind":"pullRequest","number":number,"url":m["url"],"state":m["state"],"draft":m["draft"],
                "title":field("title"),"author":field("author"),"headBranch":field("headBranch"),"baseBranch":field("baseBranch")},
                "heads":entry.heads,"freshestAt":entry.freshest.as_ref().map(|(at, _)| *at),"freshest":entry.freshest.map(|(_, sha)| sha)}),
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
                    if recipe.schedule.is_some() {
                        continue;
                    }
                    let Some(scope) = recipe.scope.as_ref() else {
                        continue;
                    };
                    let name = trigger_name(&recipe).to_owned();
                    // Membership and pushes fail independently: pushes need no search.
                    let membership = if scope.assigned || scope.review_requested {
                        Some(crate::github::review_requests(app, scope).await)
                    } else {
                        None
                    };
                    let linked = if scope.pushed || scope.commented {
                        Some(linked_heads(app, &def, scope, now()).await)
                    } else {
                        None
                    };
                    let comments = if scope.commented {
                        match &linked {
                            Some(Ok(linked)) => {
                                Some(crate::github::comments(app, scope, linked).await)
                            }
                            Some(Err(e)) => Some(Err(e.clone())),
                            None => None,
                        }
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
                    let window = push_window(app, scope);
                    let hints = match &linked {
                        Some(Ok(linked)) => push_hints(
                            &mut app.store.lock().unwrap(),
                            &def,
                            &recipe,
                            linked,
                            now(),
                            window,
                        )?,
                        _ => HashMap::new(),
                    };
                    let mut fired = HashMap::new();
                    match membership {
                        Some(Ok(snapshot)) => {
                            fired = observe(
                                &mut app.store.lock().unwrap(),
                                &def,
                                &recipe,
                                &snapshot,
                                &hints,
                                now(),
                            )?
                        }
                        Some(Err(e)) => errors.push(format!("{name}: {e}")),
                        None => {}
                    }
                    match comments {
                        Some(Ok(snapshot)) => observe_comments(
                            &mut app.store.lock().unwrap(),
                            &def,
                            &recipe,
                            &snapshot,
                            now(),
                        )?,
                        Some(Err(e)) => errors.push(format!("{name} comments: {e}")),
                        None => {}
                    }
                    match linked.filter(|_| scope.pushed) {
                        Some(Ok(linked)) => observe_pushes(
                            &mut app.store.lock().unwrap(),
                            &def,
                            &recipe,
                            &linked,
                            &fired,
                            now(),
                            window,
                        )?,
                        Some(Err(e)) => errors.push(format!("{name} pushes: {e}")),
                        None => {}
                    }
                }
            }
        }
        // Read every undecided event's cache before taking lifecycle locks.
        // Even cache-only reads can wait behind a dashboard network refresh.
        // Prepared actions replay their saved decision without touching GitHub.
        let pending = app
            .store
            .lock()
            .unwrap()
            .pending_review_events(&def.id, def.revision)?;
        let mut contexts = HashMap::new();
        if author_permits(app, &def).is_ok() {
            for (id, payload) in &pending {
                if !app.store.lock().unwrap().review_prepared(id)? {
                    contexts.insert(id.clone(), event_pr_context(app, &def, payload, true).await);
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
        for (id, mut payload) in pending {
            match contexts.remove(&id) {
                Some(Ok(context)) => payload["prContext"] = context,
                Some(Err(error)) => {
                    finish(
                        app,
                        &id,
                        "skipped",
                        &format!("PR snapshot failed: {error}"),
                        None,
                    )?;
                    continue;
                }
                None => {}
            }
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
/// Enqueue an occurrence with pinned code before advancing the time cursor.
/// A crash between those writes repeats the same ID, never the script's effects.
pub(super) fn queue_scheduled(
    app: &App,
    def: &Definition,
    request: &str,
) -> mail::Result<(String, bool)> {
    let recipe = scripts::resolve(
        &app.store.lock().unwrap(),
        &app.scripts.engine(),
        trigger(def).ok_or_else(|| invalid("Missing script binding"))?,
    )
    .map_err(|e| invalid(&e))?;
    if recipe.schedule.is_none() {
        return Err(invalid("This script has no time-based trigger"));
    }
    let hash = agentworks_starlark::engine::content_hash(&format!(
        "{}:{}:{request}",
        def.id, def.revision
    ));
    let id = format!("time-{}", &hash[..32]);
    let payload = json!({"kind":"schedule","scheduledFor":request.strip_prefix("schedule:").and_then(|s|s.parse::<i64>().ok()),
        "subscription":recipe.scope,"recipe":{"script":recipe.script.name,"hash":recipe.script.hash,"source":recipe.source,"handler":trigger_name(&recipe)}});
    let inserted = app
        .store
        .lock()
        .unwrap()
        .queue_script_occurrence(&id, &def.id, def.revision, &payload, now())
        .map_err(storage)?;
    Ok((id, !inserted))
}

fn event_recipe(app: &App, def: &Definition, payload: &Value) -> Result<scripts::Resolved> {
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
    Ok(recipe)
}
async fn event_pr_context(
    app: &App,
    def: &Definition,
    payload: &Value,
    allow_refresh: bool,
) -> Result<Value> {
    let recipe = event_recipe(app, def, payload)?;
    let Some(scope) = &recipe.scope else {
        return Ok(json!({"stale":false,"complete":true,"rows":[]}));
    };
    let refresh = recipe.schedule.is_some()
        && recipe.script.automation_trigger.as_ref().unwrap()["refreshGithubIfStale"] == true;
    crate::github::automation_pulls(
        app,
        &scope.host,
        &scope.login,
        &scope.owner,
        &scope.repo,
        allow_refresh && refresh,
    )
    .await
    .map_err(|(_, message)| message.into())
}
fn scheduled_sessions(app: &App, def: &Definition, prs: &mut Value) -> Result<Vec<Value>> {
    let everywhere = def
        .created_by
        .as_ref()
        .and_then(|author| app.sessions.lock().unwrap().get(&author.id).cloned())
        .is_some_and(|session| mail::orchestrates(app, &session));
    let mut sessions = std::collections::BTreeMap::<String, Value>::new();
    for row in prs["rows"].as_array_mut().into_iter().flatten() {
        let repository = &row["repository"];
        let identity = json!({"host":repository["host"],"owner":repository["owner"],"repo":repository["name"],"number":row["pr"]["number"]});
        let query = crate::github::SessionQuery {
            host: identity["host"].as_str().ok_or("Missing PR host")?.into(),
            owner: identity["owner"].as_str().ok_or("Missing PR owner")?.into(),
            repo: identity["repo"]
                .as_str()
                .ok_or("Missing PR repository")?
                .into(),
            number: identity["number"].as_u64().ok_or("Missing PR number")?,
        };
        let matches = crate::github::matching_sessions(app, &query).map_err(|(_, e)| e)?;
        let mut refs = Vec::new();
        for found in matches {
            let session = &found["session"];
            if session["archived"] == true
                || (!everywhere && session["projectId"].as_str() != def.project_id.as_deref())
            {
                continue;
            }
            let id = session["id"].as_str().ok_or("Missing session ID")?;
            refs.push(json!({"id":id,"uri":mail::session_uri(id)}));
            let entry = sessions.entry(id.into()).or_insert_with(|| json!({"id":id,"uri":mail::session_uri(id),"title":session["title"],"archived":false,"status":session["status"],"projectId":session["projectId"],"hostId":session["hostId"],"pullRequests":[]}));
            entry["pullRequests"]
                .as_array_mut()
                .unwrap()
                .push(identity.clone());
        }
        row["sessions"] = json!(refs);
    }
    let sessions: Vec<_> = sessions.into_values().collect();
    if serde_json::to_vec(&sessions)?.len() > 8 * 1024 {
        prs["complete"] = json!(false);
        prs["sessionsComplete"] = json!(false);
        for row in prs["rows"].as_array_mut().into_iter().flatten() {
            row["sessions"] = json!([]);
        }
        return Ok(Vec::new());
    }
    prs["sessionsComplete"] = json!(true);
    Ok(sessions)
}

fn build_script_context(
    app: &App,
    def: &Definition,
    id: &str,
    payload: &Value,
    recipe: &scripts::Resolved,
    state: Value,
    mut prs: Value,
) -> Result<Value> {
    let sessions = if payload["kind"] == "schedule" {
        scheduled_sessions(app, def, &mut prs)?
    } else {
        let pr = &payload["pr"];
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
        rows.into_iter()
            .filter(|r| r["session"]["projectId"].as_str() == def.project_id.as_deref())
            .map(|r| {
                let s = &r["session"];
                json!({"id":s["id"],"title":s["title"],"archived":s["archived"],"status":s["status"],"provider":s["provider"],"cwd":s["cwd"],"hostId":s["hostId"],"projectId":s["projectId"],"pullRequests":[{"host":pr["host"],"owner":pr["owner"],"repo":pr["repo"],"number":pr["number"]}]})
            })
            .collect()
    };
    let mut ctx = json!({"workflow":id,"owner":def.created_by.as_ref().map(|a|a.id.as_str()).unwrap_or("human"),"state":state,"parameters":trigger(def).unwrap().parameters,"instructions":def.prompt,"settings":{"provider":def.provider,"cwd":def.cwd,"projectId":def.project_id,"hostId":def.host_id,"model":def.model,"modelProvider":def.model_provider,"title":def.name},"sessions":sessions,"prs":prs});
    let descriptor = recipe.script.automation_trigger.as_ref().unwrap();
    if descriptor["settings"].is_object() {
        ctx["settings"] = descriptor["settings"].clone();
    }
    if let Some(instructions) = descriptor["instructions"].as_str() {
        ctx["instructions"] = json!(instructions);
    }
    Ok(ctx)
}

async fn evaluate_script(
    app: &App,
    def: &Definition,
    id: &str,
    recipe: &scripts::Resolved,
    ctx: Value,
    event: Value,
) -> std::result::Result<(Value, Vec<String>), (String, Vec<String>)> {
    let engine = app.scripts.engine();
    let script = recipe.script.clone();
    let app_exec = app.clone();
    let def_exec = def.clone();
    let id_exec = id.to_owned();
    let failures = std::sync::Arc::new(std::sync::Mutex::new(Vec::<String>::new()));
    let failures_cb = failures.clone();
    let (call_result, prints) = tokio::task::spawn_blocking(move || {
        engine.call_with_exec(&script, &ctx, &event, move |req| {
            let mut list = failures_cb.lock().unwrap();
            run_inline_exec(&app_exec, &def_exec, &id_exec, req, &mut list)
        })
    })
    .await
    .map_err(|e| (e.to_string(), Vec::new()))?;
    if !prints.is_empty() {
        let entries: Vec<(&str, &str)> = prints.iter().map(|line| ("print", line.as_str())).collect();
        let _ = app.store.lock().unwrap().append_automation_run_logs(
            &def.id,
            &format!("event:{id}"),
            now() as i64,
            &entries,
        );
    }
    let exec_failures = failures.lock().unwrap().clone();
    match call_result {
        Ok((value, _)) => Ok((value, exec_failures)),
        Err(e) => {
            let msg = e.to_string();
            super::log_run(
                app,
                &def.id,
                &format!("event:{id}"),
                "error",
                &format!("Script evaluation failed: {msg}"),
            );
            Err((msg, exec_failures))
        }
    }
}

fn validate_and_prepare_effects(
    app: &App,
    def: &Definition,
    kind: &str,
    payload: &Value,
    value: &Value,
) -> Result<Vec<scripts::Effect>> {
    let mut effects = scripts::effects(value)?;
    // Whatever the script says, a push is never sent back to a session whose
    // checkout already has the new head: that is usually the one that pushed.
    if kind == "pr.pushed" {
        let checked_out = payload["checkedOut"]
            .as_array()
            .cloned()
            .unwrap_or_default();
        let before = effects.len();
        effects.retain(|e| {
            e.kind != "queue_input"
                || e.target
                    .as_deref()
                    .is_none_or(|t| !checked_out.contains(&json!(t)))
        });
        if effects.len() < before && effects.is_empty() {
            return Err("The only target already has the pushed head checked out".into());
        }
    }
    // Validate every proposed effect before accepting any of them.
    for effect in &mut effects {
        validate_effect(app, def, effect)?;
        if effect.kind == "queue_input" {
            // Persist the resolved recipient with the decision before any effect.
            // A retry must never redirect an already queued message to a replacement slot.
            effect.target = Some(
                super::delivery_target(app, def, effect.target.as_deref().unwrap())
                    .map_err(|(_, e)| e)?
                    .id
                    .clone(),
            );
        }
    }
    Ok(effects)
}

async fn decide(
    app: &App,
    def: &Definition,
    id: &str,
    payload: &Value,
) -> std::result::Result<(), (String, bool)> {
    let recipe = event_recipe(app, def, payload).map_err(|e| (e.to_string(), false))?;
    let prs = match payload.get("prContext") {
        Some(context) => context.clone(),
        None => {
            return Err((
                "Missing PR snapshot prepared outside lifecycle locks".into(),
                false,
            ));
        }
    };
    let ctx = build_script_context(app, def, id, payload, &recipe, json!({}), prs)
        .map_err(|e| (e.to_string(), false))?;
    // Occurrences recorded before pushes existed carry no kind.
    let kind = payload["kind"]
        .as_str()
        .unwrap_or(if payload["reviewRequested"] == true {
            "pr.review_requested"
        } else {
            "pr.assigned_to_me"
        });
    let mut data = if kind == "schedule" {
        json!({"scheduledFor":payload["scheduledFor"]})
    } else {
        json!({"pr":payload["pr"],"assigned":payload["assigned"],"reviewRequested":payload["reviewRequested"],"initial":payload["initial"],"subscription":payload["subscription"]})
    };
    if kind == "pr.commented" {
        data["comment"] = payload["comment"].clone();
    }
    if kind == "pr.pushed" {
        data["before"] = payload["before"].clone();
        data["checkedOut"] = payload["checkedOut"].clone();
    } else if payload["pushReviewed"] == true {
        data["pushReviewed"] = json!(true);
    }
    let event = json!({"id":id,"kind":kind,"data":data});
    let pr_context = ctx["prs"].clone();
    let (value, exec_failures) = evaluate_script(app, def, id, &recipe, ctx, event)
        .await
        .map_err(|(e, failures)| (e, !failures.is_empty()))?;
    let has_exec_failure = !exec_failures.is_empty();
    let effects = validate_and_prepare_effects(app, def, kind, payload, &value)
        .map_err(|e| (e.to_string(), has_exec_failure))?;
    let actions = effects
        .iter()
        .map(|effect| {
            Ok::<_, serde_json::Error>((effect.key.clone(), serde_json::to_string(effect)?))
        })
        .collect::<std::result::Result<Vec<_>, _>>()
        .map_err(|e| (e.to_string(), has_exec_failure))?;
    let short_hash = &recipe.script.hash[..recipe.script.hash.len().min(12)];
    super::log_run(
        app,
        &def.id,
        &format!("event:{id}"),
        "script",
        &format!(
            "Evaluated {}@{short_hash}: {} action(s)",
            recipe.script.name,
            effects.len()
        ),
    );
    let decision = json!({"script":recipe.script.name,"hash":recipe.script.hash,"state":value["state"],"prContext":pr_context,"actions":effects,"execFailures":exec_failures});
    app.store
        .lock()
        .unwrap()
        .prepare_review_actions(id, &actions, &decision.to_string())
        .map_err(|e| (e.to_string(), has_exec_failure))
}
fn validate_effect(
    app: &App,
    def: &Definition,
    effect: &scripts::Effect,
) -> std::result::Result<(), String> {
    if effect.kind == "queue_input" {
        super::delivery_target(app, def, effect.target.as_deref().ok_or("Missing target")?)
            .map_err(|(_, e)| e)?;
    }
    if effect.kind == "start_session" {
        let settings: scripts::Settings =
            serde_json::from_value(effect.settings.clone().ok_or("Missing settings")?)
                .map_err(|e| e.to_string())?;
        if settings.provider == "script" {
            return Err("start_session requires a harness provider".into());
        }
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

const MAX_EXEC_OUTPUT_BYTES: usize = 16 * 1024;
const DEFAULT_EXEC_TIMEOUT_SECS: i64 = 300;

fn read_capped_sync(stream: Option<impl std::io::Read>, limit: usize) -> String {
    let Some(mut stream) = stream else {
        return String::new();
    };
    let mut buf = Vec::new();
    let mut truncated = false;
    let mut chunk = [0u8; 4096];
    loop {
        match stream.read(&mut chunk) {
            Ok(0) | Err(_) => break,
            Ok(n) => {
                if buf.len() < limit {
                    let take = (limit - buf.len()).min(n);
                    buf.extend_from_slice(&chunk[..take]);
                    if take < n {
                        truncated = true;
                    }
                } else {
                    truncated = true;
                }
            }
        }
    }
    let mut text = String::from_utf8_lossy(&buf).into_owned();
    if truncated {
        if !text.is_empty() && !text.ends_with('\n') {
            text.push('\n');
        }
        text.push_str("[output truncated]");
    }
    text
}

fn log_exec_stream(app: &App, automation_id: &str, event_id: &str, kind: &str, text: &str) {
    let entries: Vec<(&str, &str)> = text
        .lines()
        .filter(|line| !line.is_empty())
        .map(|line| (kind, line))
        .collect();
    if !entries.is_empty() {
        let _ = app.store.lock().unwrap().append_automation_run_logs(
            automation_id,
            &format!("event:{event_id}"),
            now() as i64,
            &entries,
        );
    }
}

fn run_inline_exec(
    app: &App,
    def: &Definition,
    id: &str,
    req: agentworks_starlark::engine::ExecRequest,
    failures: &mut Vec<String>,
) -> std::result::Result<agentworks_starlark::engine::ExecResponse, String> {
    use agentworks_starlark::engine::ExecResponse;
    use std::process::{Command, Stdio};
    if def.host_id != "local" {
        return Err("exec only runs on the local host".into());
    }
    let cwd_raw = req.cwd.as_deref().unwrap_or(&def.cwd);
    let cwd = crate::checked_cwd(app, cwd_raw).map_err(|(_, e)| e)?;
    let timeout_secs = req
        .timeout_seconds
        .unwrap_or(DEFAULT_EXEC_TIMEOUT_SECS)
        .clamp(1, 3600) as u64;
    super::log_run(
        app,
        &def.id,
        &format!("event:{id}"),
        "exec",
        &format!(
            "Running {} with {} argument(s) (cwd {}, timeout {timeout_secs}s)",
            req.argv[0],
            req.argv.len().saturating_sub(1),
            cwd.display()
        ),
    );
    let mut command = Command::new(&req.argv[0]);
    command
        .args(&req.argv[1..])
        .current_dir(&cwd)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    // A timed-out command may have children that inherited the output pipes.
    // Give it a process group so timeout cleanup closes those pipes as well.
    #[cfg(unix)]
    command.process_group(0);
    let mut child = match command.spawn() {
        Ok(child) => child,
        Err(err) => {
            let msg = err.to_string();
            let summary = format!("Failed to start {}: {msg}", req.argv[0]);
            super::log_run(app, &def.id, &format!("event:{id}"), "error", &summary);
            failures.push(summary);
            return Ok(ExecResponse {
                code: None,
                stdout: String::new(),
                stderr: msg,
                timed_out: false,
            });
        }
    };
    let stdout_pipe = child.stdout.take();
    let stderr_pipe = child.stderr.take();
    let stdout_thread =
        std::thread::spawn(move || read_capped_sync(stdout_pipe, MAX_EXEC_OUTPUT_BYTES));
    let stderr_thread =
        std::thread::spawn(move || read_capped_sync(stderr_pipe, MAX_EXEC_OUTPUT_BYTES));
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(timeout_secs);
    let mut timed_out = false;
    let status = loop {
        match child.try_wait() {
            Ok(Some(status)) => break Ok(status),
            Ok(None) => {
                if std::time::Instant::now() >= deadline {
                    timed_out = true;
                    #[cfg(unix)]
                    {
                        // The child has not exited yet, so its process group
                        // leader is still alive and its PID cannot be reused.
                        if unsafe {
                            libc::killpg(child.id() as libc::pid_t, libc::SIGKILL)
                        } != 0
                        {
                            let _ = child.kill();
                        }
                    }
                    #[cfg(not(unix))]
                    let _ = child.kill();
                    break child.wait();
                }
                std::thread::sleep(std::time::Duration::from_millis(20));
            }
            Err(err) => break Err(err),
        }
    };
    let stdout = stdout_thread.join().unwrap_or_default();
    let stderr = stderr_thread.join().unwrap_or_default();
    log_exec_stream(app, &def.id, id, "stdout", &stdout);
    log_exec_stream(app, &def.id, id, "stderr", &stderr);
    let (ok, code, summary) = if timed_out {
        (
            false,
            None,
            format!("Program {} timed out after {timeout_secs}s", req.argv[0]),
        )
    } else {
        match status {
            Ok(status) => {
                let code = status.code();
                if status.success() {
                    (
                        true,
                        code,
                        format!("Program {} exited with code 0", req.argv[0]),
                    )
                } else if let Some(code) = code {
                    (
                        false,
                        Some(code),
                        format!("Program {} exited with code {code}", req.argv[0]),
                    )
                } else {
                    (
                        false,
                        None,
                        format!("Program {} terminated by signal", req.argv[0]),
                    )
                }
            }
            Err(err) => (
                false,
                None,
                format!("Failed waiting for {}: {err}", req.argv[0]),
            ),
        }
    };
    super::log_run(
        app,
        &def.id,
        &format!("event:{id}"),
        if ok { "exec" } else { "error" },
        &summary,
    );
    if !ok {
        failures.push(summary);
    }
    Ok(ExecResponse {
        code,
        stdout,
        stderr,
        timed_out,
    })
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
    let scope: Option<GithubReview> = serde_json::from_value(payload["subscription"].clone())?;
    if let Some(scope) = &scope
        && !app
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
    if !prepared && let Err((e, had_exec_failure)) = decide(app, def, id, payload).await {
        return finish(
            app,
            id,
            if had_exec_failure { "failed" } else { "skipped" },
            &format!("Script decision failed: {e}"),
            None,
        );
    }
    let (actions, decision) = {
        let store = app.store.lock().unwrap();
        (
            store.review_actions::<scripts::Effect>(id)?,
            store.review_decision(id)?.unwrap_or_default(),
        )
    };
    let exec_failure = decision["execFailures"]
        .as_array()
        .and_then(|arr| arr.first())
        .and_then(|v| v.as_str())
        .map(str::to_owned);
    let mut target: Option<String> = None;
    let mut count = 0usize;
    for (key, effect, status, previous_target) in actions {
        if status == "completed" {
            target = previous_target.or(target);
            count += 1;
            continue;
        }
        if effect.kind == "skip" {
            let detail = effect.detail.as_deref().unwrap_or("Skipped by script");
            super::log_run(
                app,
                &def.id,
                &format!("event:{id}"),
                "action",
                &format!("skip ({key}): {detail}"),
            );
            return finish(
                app,
                id,
                if exec_failure.is_some() {
                    "failed"
                } else {
                    "skipped"
                },
                exec_failure.as_deref().unwrap_or(detail),
                target.as_deref(),
            );
        }
        match perform(app, def, id, &key, &effect).await {
            Ok(session) => {
                app.store
                    .lock()
                    .unwrap()
                    .complete_review_action(id, &key, &session)?;
                let summary = match effect.kind.as_str() {
                    "queue_input" => format!("send_message ({key}) -> session {session}"),
                    "start_session" => format!("start_session ({key}) -> session {session}"),
                    other => format!("{other} ({key}) -> {session}"),
                };
                super::log_run(app, &def.id, &format!("event:{id}"), "action", &summary);
                target = Some(session);
                count += 1;
            }
            Err(error) => {
                super::log_run(
                    app,
                    &def.id,
                    &format!("event:{id}"),
                    "error",
                    &format!(
                        "action {key} ({}) failed{}: {}",
                        effect.kind,
                        if error.retry { " (will retry)" } else { "" },
                        error.reason
                    ),
                );
                if error.retry {
                    app.store.lock().unwrap().review_retry_detail(
                        id,
                        &format!("Dispatch will retry: {}", error.reason),
                    )?;
                    return Ok(());
                }
                return finish(
                    app,
                    id,
                    if exec_failure.is_some() {
                        "failed"
                    } else {
                        "skipped"
                    },
                    exec_failure.as_deref().unwrap_or(&error.reason),
                    target.as_deref(),
                );
            }
        }
    }
    if let Some(reason) = exec_failure {
        return finish(app, id, "failed", &reason, target.as_deref());
    }
    finish(
        app,
        id,
        "completed",
        &format!("Script dispatched {count} action(s)"),
        target.as_deref(),
    )
}
#[derive(Debug)]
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
        let s = super::delivery_target(app, def, effect.target.as_deref().ok_or("Missing target")?)
            .map_err(|(status, reason)| EffectFailure {
                reason,
                retry: status.is_server_error(),
            })?;
        let target = s.id.as_str();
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
        super::observe(&mut store, def, &recipe, value, &HashMap::new(), at).unwrap();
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
        super::observe(db, def, &recipe(def), value, &HashMap::new(), at).map(drop)
    }
    #[tokio::test]
    async fn comment_occurrences_baseline_edits_restarts_and_dispatch() {
        let f = crate::github_tracking::tests::Fixture::new().await;
        let def = configure_with(
            &f,
            json!({"assigned":false,"reviewRequested":false,"commented":true}),
        );
        attach(&f.app, &f.s.id, 17);
        let recipe = recipe_with(
            &def,
            &json!({"assigned":false,"reviewRequested":false,"commented":true}),
        );
        let mut snapshot = json!({"17":{"pr":{"number":17,"state":"OPEN","headSha":"a".repeat(40)},"comments":{"conversation:1":{"id":1,"kind":"conversation","body":"Old comment","author":"reviewer"}}}});
        {
            let mut store = f.app.store.lock().unwrap();
            observe_comments(&mut store, &def, &recipe, &snapshot, 1).unwrap();
            assert!(events(store.test_connection()).is_empty());
            snapshot["17"]["comments"]["conversation:1"]["body"] = json!("Edited comment");
            observe_comments(&mut store, &def, &recipe, &snapshot, 2).unwrap();
            assert!(events(store.test_connection()).is_empty());
            snapshot["17"]["comments"]["inline:2"] = json!({"id":2,"kind":"inline","body":"Please fix the race","author":"reviewer","url":"https://github.com/team/repo/pull/17#discussion_r2"});
            observe_comments(&mut store, &def, &recipe, &snapshot, 3).unwrap();
            // Re-resolving the recipe preserves the persisted baseline.
            let restored = recipe_with(&def, &json!({"commented":true}));
            observe_comments(&mut store, &def, &restored, &snapshot, 4).unwrap();
            assert_eq!(events(store.test_connection()).len(), 1);
        }
        let rows = events(f.app.store.lock().unwrap().test_connection());
        assert_eq!(rows[0].1["kind"], "pr.commented");
        assert_eq!(rows[0].1["comment"]["body"], "Please fix the race");
        dispatch_with_snapshot(&f.app, &def, &rows[0].0, &rows[0].1)
            .await
            .unwrap();
        assert!(
            f.s.data.lock().unwrap().input_queue.items[0]
                .text
                .contains("Please fix the race")
        );
        snapshot["17"]["comments"]["conversation:3"] = json!({"id":3,"kind":"conversation","body":"My reply","author":"FiXtUrE"});
        {
            let mut store = f.app.store.lock().unwrap();
            observe_comments(&mut store, &def, &recipe, &snapshot, 5).unwrap();
        }
        let rows = events(f.app.store.lock().unwrap().test_connection());
        let own = rows.iter().find(|(_, p)| p["comment"]["id"] == 3).unwrap();
        // The normal observer lowercases login; the handler must also tolerate
        // a mixed-case subscription in an event snapshot.
        let mut mixed_case = own.1.clone();
        mixed_case["subscription"]["login"] = json!("Fixture");
        dispatch_with_snapshot(&f.app, &def, &own.0, &mixed_case).await.unwrap();
        assert_eq!(f.s.data.lock().unwrap().input_queue.items.len(), 1);
        // Opting into existing comments applies when a PR is first observed.
        let backlog = recipe_with(&def, &json!({"commented":true,"includeExisting":true}));
        snapshot["18"] = snapshot["17"].clone();
        snapshot["18"]["pr"]["number"] = json!(18);
        let mut store = f.app.store.lock().unwrap();
        observe_comments(&mut store, &def, &backlog, &snapshot, 6).unwrap();
        let rows = events(store.test_connection());
        assert_eq!(rows.iter().filter(|(_, p)| p["number"] == 18 && p["initial"] == true).count(), 3);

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
            assert!(events(store.test_connection()).is_empty()); // baseline does not sweep backlog
            observe(&mut store, &def, &snapshot(17, true, true, "b"), 2).unwrap();
            assert!(events(store.test_connection()).is_empty()); // pushes are not new requests
            observe(&mut store, &def, &snapshot(17, true, false, "b"), 3).unwrap();
        }
        {
            let mut store = crate::store::Store::open(&path).unwrap();
            observe(&mut store, &def, &snapshot(17, true, true, "b"), 4).unwrap();
            let rows = events(store.test_connection());
            assert_eq!(rows.len(), 1);
            assert_eq!(rows[0].1["reviewRequested"], true);
            assert_eq!(rows[0].1["assigned"], false);
            observe(&mut store, &def, &snapshot(17, true, true, "b"), 5).unwrap();
            assert_eq!(events(store.test_connection()).len(), 1);
            // An invalid/failed observation cannot erase membership.
            assert!(observe(&mut store, &def, &Value::Null, 6).is_err());
            observe(&mut store, &def, &snapshot(17, true, true, "b"), 7).unwrap();
            assert_eq!(events(store.test_connection()).len(), 1);
            observe(&mut store, &def, &json!({}), 8).unwrap();
            observe(&mut store, &def, &snapshot(17, true, true, "c"), 9).unwrap();
            assert_eq!(events(store.test_connection()).len(), 2); // removed then re-added
            def.id = "include-existing".into();
            let mut backlog = recipe(&def);
            backlog.scope.as_mut().unwrap().include_existing = true;
            super::observe(
                &mut store,
                &def,
                &backlog,
                &snapshot(18, true, true, "d"),
                &HashMap::new(),
                10,
            )
            .unwrap();
            assert_eq!(events(store.test_connection()).len(), 3);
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
        let (id, payload) = events(f.app.store.lock().unwrap().test_connection()).remove(0);
        f.s.data.lock().unwrap().status = "idle".into();
        dispatch_with_snapshot(&f.app, &def, &id, &payload)
            .await
            .unwrap();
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
        dispatch_with_snapshot(&f.app, &def, &id, &payload)
            .await
            .unwrap();
        assert_eq!(f.s.data.lock().unwrap().input_queue.items.len(), 1);
        observe_app(&f.app, &def, &json!({}), 3);
        observe_app(&f.app, &def, &snapshot(17, true, true, &"b".repeat(40)), 4);
        let (id, payload) = events(f.app.store.lock().unwrap().test_connection()).remove(1);
        {
            let mut d = f.s.data.lock().unwrap();
            d.status = "running".into();
            d.input_queue.ready = false;
        }
        dispatch_with_snapshot(&f.app, &def, &id, &payload)
            .await
            .unwrap();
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
        let (id, payload) = events(f.app.store.lock().unwrap().test_connection()).remove(0);
        dispatch_with_snapshot(&f.app, &def, &id, &payload)
            .await
            .unwrap();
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
        let (id, payload) = events(f.app.store.lock().unwrap().test_connection()).remove(1);
        dispatch_with_snapshot(&f.app, &def, &id, &payload)
            .await
            .unwrap();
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
        let (id, payload) = events(f.app.store.lock().unwrap().test_connection()).remove(0);
        dispatch_with_snapshot(&f.app, &def, &id, &payload)
            .await
            .unwrap();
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
        dispatch_with_snapshot(&f.app, &def, &id, &payload)
            .await
            .unwrap();
        assert_eq!(f.app.sessions.lock().unwrap().len(), n);
        // Another PR starts while this review is still alive.
        observe_app(&f.app, &def, &json!({}), 3);
        observe_app(&f.app, &def, &snapshot(18, true, false, &sha), 4);
        let (id, payload) = events(f.app.store.lock().unwrap().test_connection()).remove(1);
        dispatch_with_snapshot(&f.app, &def, &id, &payload)
            .await
            .unwrap();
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
            events(f.app.store.lock().unwrap().test_connection()).len(),
            1
        );
    }
    #[tokio::test]
    async fn background_ticks_preserve_baseline_on_failure_and_share_cached_membership() {
        let mut f = crate::github_tracking::tests::Fixture::new().await;
        let def = configure(&f);
        attach(&f.app, &f.s.id, 17);
        let scope = recipe(&def).scope.unwrap();
        f.app
            .github
            .seed_review_requests(&scope, snapshot(17, true, true, &"a".repeat(40)))
            .await;
        tick(&f.app).await.unwrap();
        assert!(events(f.app.store.lock().unwrap().test_connection()).is_empty());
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
            .seed_review_requests(&scope, snapshot(17, true, true, &"a".repeat(40)))
            .await;
        tick(&f.app).await.unwrap();
        assert!(events(f.app.store.lock().unwrap().test_connection()).is_empty());
        f.app
            .github
            .seed_review_requests(&scope, snapshot(17, true, false, &"a".repeat(40)))
            .await;
        tick(&f.app).await.unwrap();
        f.app
            .github
            .seed_review_requests(&scope, snapshot(17, true, true, &"b".repeat(40)))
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
        let (id, payload) = events(f.app.store.lock().unwrap().test_connection()).remove(0);
        dispatch_with_snapshot(&f.app, &def, &id, &payload)
            .await
            .unwrap();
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
        let (id, payload) = events(f.app.store.lock().unwrap().test_connection()).remove(1);
        dispatch_with_snapshot(&f.app, &def, &id, &payload)
            .await
            .unwrap();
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
    async fn dispatch_with_snapshot(
        app: &App,
        def: &Definition,
        id: &str,
        payload: &Value,
    ) -> Result<()> {
        let mut payload = payload.clone();
        if payload.get("prContext").is_none() && !app.store.lock().unwrap().review_prepared(id)? {
            payload["prContext"] = event_pr_context(app, def, &payload, false).await?;
        }
        dispatch(app, def, id, &payload).await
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
    async fn prepared_snapshot_dispatch_does_not_wait_for_the_github_hub() {
        let f = crate::github_tracking::tests::Fixture::new().await;
        let def = configure(&f);
        observe_app(&f.app, &def, &json!({}), 1);
        observe_app(&f.app, &def, &snapshot(17, true, true, "a"), 2);
        let (id, mut payload) = events(f.app.store.lock().unwrap().test_connection()).remove(0);
        payload["prContext"] = event_pr_context(&f.app, &def, &payload, false)
            .await
            .unwrap();
        let _communication = f.app.communication_lock.lock().await;
        let _run = f.app.run_lock.lock().await;
        tokio::time::timeout(
            std::time::Duration::from_secs(1),
            f.app
                .github
                .with_cache_locked(dispatch(&f.app, &def, &id, &payload)),
        )
        .await
        .expect("dispatch waited on GitHub while holding lifecycle locks")
        .unwrap();
    }

    #[tokio::test]
    async fn weekday_script_scans_cached_prs_and_messages_the_orchestrator_once() {
        let f = crate::github_tracking::tests::Fixture::new().await;
        configure(&f);
        f.app
            .store
            .lock()
            .unwrap()
            .delete_automation("review", None)
            .unwrap();
        attach(&f.app, &f.s.id, 17);
        let Json(orchestrator) = create_session(
            State(f.app.clone()),
            Json(Create {
                provider: "demo".into(),
                cwd: f.s.cwd().to_string_lossy().into_owned(),
                ..Default::default()
            }),
        )
        .await
        .unwrap();
        let orchestrator = crate::session(&f.app, orchestrator["id"].as_str().unwrap()).unwrap();
        f.app.catalog.lock().unwrap().data.orchestrator = Some(orchestrator.id.clone());
        f.app
            .store
            .lock()
            .unwrap()
            .save_access(&orchestrator.id, &mail::Role::Coordinator.access())
            .unwrap();
        // Another repository and project, discovered through the orchestrator's scope.
        f.app
            .catalog
            .lock()
            .unwrap()
            .data
            .projects
            .push(serde_json::from_value(json!({"id":"q","name":"Other project"})).unwrap());
        let Json(second) = create_session(
            State(f.app.clone()),
            Json(Create {
                provider: "demo".into(),
                cwd: f.s.cwd().to_string_lossy().into_owned(),
                project_id: Some("q".into()),
                ..Default::default()
            }),
        )
        .await
        .unwrap();
        let second_id = second["id"].as_str().unwrap();
        f.app.catalog.lock().unwrap().data.github.links.insert(
            second_id.into(),
            vec![crate::github::Link {
                host: "github.com".into(),
                owner: "team".into(),
                repo: "other".into(),
                number: 18,
                kind: "pullRequest".into(),
            }],
        );
        let source = agentworks_starlark::PR_STATUS_DAILY_SCRIPT
            .replace("\"codex\"", "\"demo\"")
            .replace(
                "\"/path/to/repo\"",
                &json!(f.s.cwd().to_string_lossy()).to_string(),
            )
            .replace("YOUR_PROJECT_ID", "p")
            .replace("YOUR_GITHUB_LOGIN", "fixture")
            .replace("America/Chicago", "UTC");
        let actor = mail::Actor::of(&orchestrator);
        let made = crate::automations::agent(&f.app,&actor,"create_automation",json!({"requestId":"morning","project":"p","source":source,"scriptName":"morning.star"})).await.unwrap();
        let id = made["id"].as_str().unwrap();
        assert_eq!(made["scriptSchedule"]["at"], "08:00");
        assert!(made["nextRun"].is_number());
        let row = |repo, number| json!({"repository":{"host":"github.com","owner":"team","name":repo},"pr":{"number":number,"state":"OPEN","url":format!("https://github.com/team/{repo}/pull/{number}"),"title":"Example PR"},"authored":true,"assigned":false,"reviewRequested":false});
        f.app
            .github
            .seed_browser(
                "github.com",
                "fixture",
                json!([row("repo", 17), row("other", 18)]),
            )
            .await;
        let slot = "2026-12-02T08:00:00Z"
            .parse::<jiff::Timestamp>()
            .unwrap()
            .as_millisecond();
        f.app
            .store
            .lock()
            .unwrap()
            .arm_schedule(id, slot - 60_000)
            .unwrap();
        super::super::dispatch(&f.app, id, slot).await.unwrap();
        super::super::dispatch(&f.app, id, slot + 1000)
            .await
            .unwrap();
        assert_eq!(
            events(f.app.store.lock().unwrap().test_connection()).len(),
            1
        );
        tick(&f.app).await.unwrap();
        tick(&f.app).await.unwrap();
        {
            let data = orchestrator.data.lock().unwrap();
            assert_eq!(data.input_queue.items.len(), 1);
            let prompt = &data.input_queue.items[0].text;
            assert!(prompt.contains("/repo/pull/17") && prompt.contains("/other/pull/18"));
            assert!(prompt.contains(&f.s.id) && prompt.contains(second_id));
        }
        let runs = f.app.store.lock().unwrap().automation_runs(id).unwrap();
        assert_eq!(runs.len(), 1);
        assert_eq!(runs[0]["status"], "completed");
        assert_eq!(runs[0]["scheduledFor"], slot);
        // Manual runs use the same event ledger and replay request IDs.
        let first = crate::automations::start(&f.app, id.into(), "manual".into(), None, "Test")
            .await
            .unwrap()
            .0;
        let again = crate::automations::start(&f.app, id.into(), "manual".into(), None, "Test")
            .await
            .unwrap()
            .0;
        assert_eq!(first["eventId"], again["eventId"]);
        assert_eq!(again["duplicate"], true);
        let mut changed = f.app.store.lock().unwrap().automation(id).unwrap().unwrap();
        changed.revision += 1;
        f.app
            .store
            .lock()
            .unwrap()
            .save_automation(&changed, None, None)
            .unwrap();
        let revised = crate::automations::start(&f.app, id.into(), "manual".into(), None, "Test")
            .await
            .unwrap()
            .0;
        assert_ne!(first["eventId"], revised["eventId"]);
        assert_eq!(revised["duplicate"], false);
    }

    #[tokio::test]
    async fn script_receives_and_persists_the_pr_snapshot_used_for_its_decision() {
        let f = crate::github_tracking::tests::Fixture::new().await;
        let def = configure(&f);
        attach(&f.app, &f.s.id, 17);
        save_recipe(
            &f.app,
            &custom_source(
                "    if ctx.prs[\"stale\"]:\n        return [skip(\"PR cache is stale\")]\n    return [queue_input(ctx.sessions[0], \"Cached PRs: \" + str(len(ctx.prs[\"rows\"])))]",
                "[\"pr.review_requested\"]",
            ),
        );
        observe_app(&f.app, &def, &json!({}), 1);
        observe_app(&f.app, &def, &snapshot(17, true, true, &"a".repeat(40)), 2);
        let (id, mut payload) = events(f.app.store.lock().unwrap().test_connection()).remove(0);
        payload["prContext"] = json!({"rows":[{"pr":{"number":17}}],"fetchedAt":123,"stale":false,"complete":true,"error":null});
        dispatch_with_snapshot(&f.app, &def, &id, &payload)
            .await
            .unwrap();
        assert_eq!(
            f.s.data.lock().unwrap().input_queue.items[0].text,
            "Cached PRs: 1"
        );
        let action: String = f
            .app
            .store
            .lock()
            .unwrap()
            .test_connection()
            .query_row(
                "SELECT action FROM automation_events WHERE id=?1",
                [&id],
                |r| r.get(0),
            )
            .unwrap();
        let decision: Value = serde_json::from_str(&action).unwrap();
        assert_eq!(decision["prContext"], payload["prContext"]);
        // Replaying an accepted decision cannot substitute a later cache snapshot.
        payload["prContext"]["stale"] = json!(true);
        dispatch_with_snapshot(&f.app, &def, &id, &payload)
            .await
            .unwrap();
        assert_eq!(f.s.data.lock().unwrap().input_queue.items.len(), 1);
    }

    #[tokio::test]
    async fn script_messages_queue_on_the_current_orchestrator() {
        let f = crate::github_tracking::tests::Fixture::new().await;
        let def = configure(&f);
        let Json(created) = create_session(
            State(f.app.clone()),
            Json(Create {
                provider: "demo".into(),
                cwd: def.cwd.clone(),
                ..Default::default()
            }),
        )
        .await
        .unwrap();
        let target_id = created["id"].as_str().unwrap();
        f.app.catalog.lock().unwrap().data.orchestrator = Some(target_id.into());
        let effect: scripts::Effect = serde_json::from_value(json!({"kind":"queue_input","key":"notify","target":"orchestrator","prompt":"PR needs a status report"})).unwrap();
        validate_effect(&f.app, &def, &effect).unwrap();
        perform(&f.app, &def, "event", "notify", &effect)
            .await
            .unwrap();
        perform(&f.app, &def, "event", "notify", &effect)
            .await
            .unwrap();
        let target = crate::session(&f.app, target_id).unwrap();
        assert_eq!(target.data.lock().unwrap().input_queue.items.len(), 1);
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
        assert!(events(f.app.store.lock().unwrap().test_connection()).is_empty()); // subscription is script-owned
        observe_app(&f.app, &def, &snapshot(17, true, true, &"a".repeat(40)), 3);
        let (id, payload) = events(f.app.store.lock().unwrap().test_connection()).remove(0);
        // Editing the recipe affects future events, not an already observed one.
        save_recipe(
            &f.app,
            &custom_source(
                "    return [skip(\"Custom policy: leave this PR alone\")]",
                "[\"pr.review_requested\"]",
            ),
        );
        dispatch_with_snapshot(&f.app, &def, &id, &payload)
            .await
            .unwrap();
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
        dispatch_with_snapshot(&f.app, &def, &id, &payload)
            .await
            .unwrap();
        assert_eq!(f.s.data.lock().unwrap().input_queue.items.len(), 2);
        observe_app(&f.app, &def, &json!({}), 4);
        observe_app(&f.app, &def, &snapshot(17, true, true, &"b".repeat(40)), 5);
        let (id, payload) = events(f.app.store.lock().unwrap().test_connection()).remove(1);
        dispatch_with_snapshot(&f.app, &def, &id, &payload)
            .await
            .unwrap();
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
        let (id, payload) = events(f.app.store.lock().unwrap().test_connection()).remove(0);
        dispatch_with_snapshot(&f.app, &def, &id, &payload)
            .await
            .unwrap();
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
        let (id, payload) = events(f.app.store.lock().unwrap().test_connection()).remove(0);
        dispatch_with_snapshot(&f.app, &def, &id, &payload)
            .await
            .unwrap();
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
        .scope
        .unwrap();
        f.app.github.seed_review_requests(&scope, json!({})).await;
        tick(&f.app).await.unwrap();
        assert!(events(f.app.store.lock().unwrap().test_connection()).is_empty());
        f.app
            .github
            .seed_review_requests(&scope, snapshot(17, false, true, &"a".repeat(40)))
            .await;
        tick(&f.app).await.unwrap();
        let rows = events(f.app.store.lock().unwrap().test_connection());
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].1["recipe"]["handler"], "review-again");
        assert_eq!(f.s.data.lock().unwrap().input_queue.items.len(), 1);
        f.app
            .github
            .seed_review_requests(&scope, snapshot(17, true, true, &"a".repeat(40)))
            .await;
        tick(&f.app).await.unwrap();
        assert_eq!(
            events(f.app.store.lock().unwrap().test_connection()).len(),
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
    /// One scheduler poll for this automation, as `tick` runs it: push hints,
    /// then membership (when `membership` is given), then pushes.
    async fn poll(
        f: &crate::github_tracking::tests::Fixture,
        def: &Definition,
        membership: Option<&Value>,
        at: u64,
    ) {
        let recipe = {
            let store = f.app.store.lock().unwrap();
            scripts::resolve(&store, &f.app.scripts.engine(), trigger(def).unwrap()).unwrap()
        };
        let scope = recipe.scope.as_ref().unwrap();
        assert!(scope.pushed);
        let window = push_window(&f.app, scope);
        let linked = linked_heads(&f.app, def, scope, at).await.unwrap();
        let mut store = f.app.store.lock().unwrap();
        let hints = push_hints(&mut store, def, &recipe, &linked, at, window).unwrap();
        let fired = match membership {
            Some(rows) => super::observe(&mut store, def, &recipe, rows, &hints, at).unwrap(),
            None => HashMap::new(),
        };
        super::observe_pushes(&mut store, def, &recipe, &linked, &fired, at, window).unwrap();
    }
    async fn observe_pushes(f: &crate::github_tracking::tests::Fixture, def: &Definition, at: u64) {
        poll(f, def, None, at).await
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
        dispatch_with_snapshot(&f.app, &def, &id, &payload)
            .await
            .unwrap();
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
        dispatch_with_snapshot(&f.app, &def, &id, &payload)
            .await
            .unwrap();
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
        dispatch_with_snapshot(&f.app, &def, &id, &payload)
            .await
            .unwrap();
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
        // A pre-push handler that reviews every event in every matching session.
        let def = configure_with(&f, pushes_only());
        let source = r#"load("@agentworks//workflow.star", "WorkflowContext", "Event", "Action", "queue_input", "review_prompt", "sessions_for_pr")
def review(ctx: WorkflowContext, event: Event) -> list[Action]:
    return [queue_input(s, review_prompt(event.data["pr"], "Review."), key = "q" + str(i)) for i, s in enumerate(sessions_for_pr(ctx.sessions, event.data["pr"]))]
agent.register_github_trigger(review, host="github.com", repo="team/repo", account="fixture", events=["pr.pushed"], settings={"provider":"demo","cwd":"/","projectId":"p","hostId":"local"}, instructions="Review.")
"#;
        let recipe =
            scripts::resolve_source(&f.app.scripts.engine(), trigger(&def).unwrap(), source)
                .unwrap();
        let event = |id: &str, checked_out: Value| {
            let payload = json!({"kind":"pr.pushed","number":17,"pr":{"host":"github.com","owner":"team","repo":"repo","number":17,"url":"https://github.com/team/repo/pull/17","headSha":"b".repeat(40)},
                "before":"a".repeat(40),"checkedOut":checked_out,"subscription":recipe.scope,"recipe":{"script":recipe.script.name,"hash":recipe.script.hash,"source":source,"handler":"default"}});
            let mut store = f.app.store.lock().unwrap();
            let tx = store.transaction().unwrap();
            tx.reviews()
                .append_event(id, &def.id, def.revision, &payload.to_string(), 1)
                .unwrap();
            tx.commit().unwrap();
            payload
        };
        let author = f.s.id.clone();
        attach(&f.app, &author, 17);
        f.s.data.lock().unwrap().status = "idle".into();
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
        // The only matching session pushed: nothing is queued.
        let payload = event("alone", json!([author]));
        dispatch_with_snapshot(&f.app, &def, "alone", &payload)
            .await
            .unwrap();
        assert_eq!(queued(&author), 0);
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
        // With a reviewer too, only the pusher's prompt is dropped.
        let reviewer = second_session(&f).await;
        attach(&f.app, &reviewer, 17);
        f.app.catalog.lock().unwrap().data.github.links.insert(
            author.clone(),
            vec![crate::github::Link {
                host: "github.com".into(),
                owner: "team".into(),
                repo: "repo".into(),
                kind: "pullRequest".into(),
                number: 17,
            }],
        );
        let payload = event("both", json!([author]));
        dispatch_with_snapshot(&f.app, &def, "both", &payload)
            .await
            .unwrap();
        assert_eq!((queued(&author), queued(&reviewer)), (0, 1));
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
        // Ticks use the real clock, so tracking must look current.
        let at = now() as i64;
        track(&f, &me, 17, &"a".repeat(40), "ready", at, false);
        tick(&f.app).await.unwrap();
        track(&f, &me, 17, &"b".repeat(40), "ready", at + 1, false);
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
            super::observe(
                &mut db,
                &def,
                &recipe_with(&def, &existing),
                &rows,
                &HashMap::new(),
                1
            )
            .unwrap()
            .len(),
            1
        );
        assert!(
            super::observe(
                &mut db,
                &def,
                &recipe_with(&def, &with_pushes),
                &rows,
                &HashMap::new(),
                2
            )
            .unwrap()
            .is_empty()
        );
        assert_eq!(events(db.test_connection()).len(), 1);
        drop(db);
        let _ = std::fs::remove_file(&path);
    }
    #[tokio::test]
    async fn a_session_that_stopped_refreshing_does_not_block_pushes() {
        let f = crate::github_tracking::tests::Fixture::new().await;
        let def = configure_with(&f, pushes_only());
        let (a, b) = ("a".repeat(40), "b".repeat(40));
        let author = f.s.id.clone();
        let reviewer = second_session(&f).await;
        seed_author(&f, "octocat").await;
        track(&f, &author, 17, &a, "ready", 1, true);
        track(&f, &reviewer, 17, &a, "ready", 1, false);
        observe_pushes(&f, &def, 1).await;
        // The reviewer's refreshes fail from here on, leaving its row "ready"
        // at the old head; three polling intervals later it no longer counts.
        let later = 3 * crate::github::DEFAULT_POLL_MS + 10;
        track(&f, &author, 17, &b, "ready", later as i64, true);
        observe_pushes(&f, &def, later).await;
        let (_, payload) = pushes(&f).remove(0);
        assert_eq!(payload["pr"]["headSha"], json!(b));
        assert_eq!(payload["checkedOut"], json!([author]));
    }
    #[tokio::test]
    async fn a_head_still_disputed_after_one_interval_is_recorded() {
        let f = crate::github_tracking::tests::Fixture::new().await;
        let def = configure_with(&f, pushes_only());
        let (a, b) = ("a".repeat(40), "b".repeat(40));
        let author = f.s.id.clone();
        let reviewer = second_session(&f).await;
        seed_author(&f, "octocat").await;
        track(&f, &author, 17, &a, "ready", 1, true);
        track(&f, &reviewer, 17, &a, "ready", 1, false);
        observe_pushes(&f, &def, 1).await;
        // The author's tracking (another account, say) has not caught up.
        track(&f, &reviewer, 17, &b, "ready", 2, false);
        let window = crate::github::DEFAULT_POLL_MS + 60_000;
        observe_pushes(&f, &def, 2).await;
        observe_pushes(&f, &def, 1 + window).await;
        assert!(pushes(&f).is_empty());
        observe_pushes(&f, &def, 2 + window).await;
        let (_, payload) = pushes(&f).remove(0);
        assert_eq!(
            (payload["before"].clone(), payload["pr"]["headSha"].clone()),
            (json!(a), json!(b))
        );
        assert_eq!(payload["checkedOut"], json!([]));
        // Once recorded, the lagging session catching up changes nothing.
        track(&f, &author, 17, &b, "ready", 3 + window as i64, true);
        observe_pushes(&f, &def, 3 + window).await;
        assert_eq!(pushes(&f).len(), 1);
    }
    #[tokio::test]
    async fn a_review_re_requested_after_a_push_is_not_sent_twice() {
        let f = crate::github_tracking::tests::Fixture::new().await;
        let def = configure_with(&f, json!({"assigned":false,"pushed":true}));
        let (a, b, c) = ("a".repeat(40), "b".repeat(40), "c".repeat(40));
        let me = f.s.id.clone();
        attach(&f.app, &me, 17);
        seed_author(&f, "octocat").await;
        let none = json!({});
        track(&f, &me, 17, &a, "ready", 1, false);
        poll(&f, &def, Some(&none), 1).await;
        // The author pushes: the session is prompted to re-review b.
        track(&f, &me, 17, &b, "ready", 2, false);
        poll(&f, &def, Some(&none), 2).await;
        let (id, payload) = pushes(&f).remove(0);
        f.s.data.lock().unwrap().status = "idle".into();
        dispatch_with_snapshot(&f.app, &def, &id, &payload)
            .await
            .unwrap();
        // Then re-requests review of that same head, while the cached search
        // still reports the head before the push: it reviews b, already sent,
        // so it is skipped.
        poll(&f, &def, Some(&snapshot(17, false, true, &a)), 3).await;
        let all = events(f.app.store.lock().unwrap().test_connection());
        let (id, request) = all.last().unwrap().clone();
        assert_eq!(
            (request["kind"].clone(), request["pushReviewed"].clone()),
            (json!("pr.review_requested"), json!(true))
        );
        assert_eq!(request["pr"]["headSha"], json!(b));
        dispatch_with_snapshot(&f.app, &def, &id, &request)
            .await
            .unwrap();
        assert_eq!(f.s.data.lock().unwrap().input_queue.items.len(), 1);
        // A push and a request in the same poll: one occurrence, reviewing the
        // newer head tracking saw rather than the cached search's.
        poll(&f, &def, Some(&none), 4).await;
        track(&f, &me, 17, &c, "ready", 5, false);
        poll(&f, &def, Some(&snapshot(17, false, true, &b)), 5).await;
        let all = events(f.app.store.lock().unwrap().test_connection());
        let (_, request) = all.last().unwrap();
        assert_eq!(request["kind"], "pr.review_requested");
        assert_eq!(request["pr"]["headSha"], json!(c));
        assert_eq!(request["pushReviewed"], false);
        assert_eq!(pushes(&f).len(), 1);
        // The request covered c, so it is not reported as a push later.
        poll(&f, &def, Some(&snapshot(17, false, true, &b)), 6).await;
        assert_eq!(pushes(&f).len(), 1);
        // A search ahead of tracking keeps its head: tracking never saw it.
        let d = "d".repeat(40);
        poll(&f, &def, Some(&none), 7).await;
        poll(&f, &def, Some(&snapshot(17, false, true, &d)), 8).await;
        let all = events(f.app.store.lock().unwrap().test_connection());
        let (_, request) = all.last().unwrap();
        assert_eq!(request["pr"]["headSha"], json!(d));
        assert_eq!(request["pushReviewed"], false);
    }
    #[tokio::test]
    async fn search_and_tracking_heads_are_ordered_by_when_they_were_observed() {
        let f = crate::github_tracking::tests::Fixture::new().await;
        let def = configure_with(&f, json!({"assigned":false,"pushed":true}));
        let sha = |c: &str| c.repeat(40);
        let author = f.s.id.clone();
        let reviewer = second_session(&f).await;
        seed_author(&f, "octocat").await;
        let none = json!({});
        let requested = |head: &str, fetched: u64| json!({"17":{"assigned":false,"requested":true,"pr":{"number":17,"headSha":head,"fetchedAt":fetched}}});
        let last = || {
            events(f.app.store.lock().unwrap().test_connection())
                .pop()
                .unwrap()
                .1
        };
        track(&f, &author, 17, &sha("a"), "ready", 1, true);
        track(&f, &reviewer, 17, &sha("a"), "ready", 1, false);
        poll(&f, &def, Some(&none), 1).await;
        // Tracking has c pending (the sessions disagree), observed at 10.
        track(&f, &reviewer, 17, &sha("c"), "ready", 10, false);
        poll(&f, &def, Some(&none), 10).await;
        // A search fetched later reports d, which tracking never saw: d is newer.
        poll(&f, &def, Some(&requested(&sha("d"), 20)), 20).await;
        assert_eq!(last()["pr"]["headSha"], json!(sha("d")));
        // The request covered d and the pending c: neither is a push later.
        track(&f, &author, 17, &sha("d"), "ready", 30, true);
        track(&f, &reviewer, 17, &sha("d"), "ready", 30, false);
        poll(&f, &def, Some(&none), 30).await;
        track(&f, &reviewer, 17, &sha("c"), "ready", 31, false);
        track(&f, &author, 17, &sha("c"), "ready", 31, true);
        poll(
            &f,
            &def,
            Some(&none),
            31 + 2 * crate::github::DEFAULT_POLL_MS,
        )
        .await;
        assert!(pushes(&f).is_empty());
        // Tracking has e pending, observed at 40; a search fetched earlier
        // reports f, also unseen: tracking's e is the newer observation.
        track(&f, &reviewer, 17, &sha("e"), "ready", 40, false);
        poll(&f, &def, Some(&none), 40).await;
        poll(&f, &def, Some(&requested(&sha("f"), 35)), 41).await;
        assert_eq!(last()["pr"]["headSha"], json!(sha("e")));
        assert!(pushes(&f).is_empty());
    }
    #[tokio::test]
    async fn editing_membership_choices_keeps_push_history() {
        let f = crate::github_tracking::tests::Fixture::new().await;
        let def = configure_with(&f, pushes_only());
        let recipe = |extra: Value| recipe_with(&def, &extra);
        let a = recipe(pushes_only());
        let b = recipe(
            json!({"assigned":true,"reviewRequested":true,"includeExisting":true,"pushed":true}),
        );
        assert_eq!(push_scope(a.scope.as_ref().unwrap()), push_scope(b.scope.as_ref().unwrap()));
        let other = recipe(json!({"pushed":true,"account":"someone-else"}));
        assert_ne!(push_scope(a.scope.as_ref().unwrap()), push_scope(other.scope.as_ref().unwrap()));
    }
    #[test]
    fn existing_subscriptions_keep_their_baseline_scope() {
        let scope: GithubReview = serde_json::from_value(json!({"host":"github.com","owner":"team","repo":"repo","login":"fixture","assigned":true,"reviewRequested":true,"includeExisting":false})).unwrap();
        assert!(!serde_json::to_string(&scope).unwrap().contains("pushed"));
    }

    #[tokio::test]
    async fn script_prints_and_actions_log_to_isolated_per_run_log() {
        let f = crate::github_tracking::tests::Fixture::new().await;
        let mut def = definition();
        def.cwd = f.s.cwd().to_string_lossy().into_owned();
        f.app
            .catalog
            .lock()
            .unwrap()
            .data
            .projects
            .push(serde_json::from_value(json!({"id":"p","name":"Reviews"})).unwrap());
        f.app.catalog.lock().unwrap().data.github.connections.push(
            serde_json::from_value(json!({"host":"github.com","login":"fixture","enabled":true}))
                .unwrap(),
        );
        crate::input_queue::initialize(&f.app).unwrap();
        let source = format!(
            r#"load("@agentworks//workflow.star", "WorkflowContext", "Event", "Action", "skip")

SETTINGS = {{"provider":"demo","cwd":{cwd:?},"projectId":"p","hostId":"local","title":"Script logs"}}

def on_tick(ctx: WorkflowContext, event: Event) -> list[Action]:
    print("tick scheduledFor=" + str(event.data.get("scheduledFor")))
    print("prs complete=" + str(ctx.prs.get("complete")))
    return [skip("clean run " + str(event.data.get("scheduledFor")))]

agent.register_schedule(
    on_tick,
    at = "08:00",
    time_zone = "UTC",
    days = [1, 2, 3, 4, 5],
    host = "github.com",
    account = "fixture",
    settings = SETTINGS,
    instructions = "Test print logging",
)
"#,
            cwd = def.cwd
        );
        let recipe = scripts::resolve_source(
            &f.app.scripts.engine(),
            trigger(&def).unwrap(),
            &source,
        )
        .unwrap();
        def.script_hash = Some(recipe.script.hash.clone());
        def.script_schedule = recipe.schedule.clone();
        f.app
            .store
            .lock()
            .unwrap()
            .save_automation_source(&def, None, None, Some(&source))
            .unwrap();

        let (id1, _) = queue_scheduled(&f.app, &def, "schedule:1000").unwrap();
        let (id2, _) = queue_scheduled(&f.app, &def, "schedule:2000").unwrap();
        let pending = f
            .app
            .store
            .lock()
            .unwrap()
            .pending_review_events(&def.id, def.revision)
            .unwrap();
        for (id, mut payload) in pending {
            payload["prContext"] = json!({"stale":false,"complete":true,"rows":[]});
            dispatch(&f.app, &def, &id, &payload).await.unwrap();
        }

        let log1 = f
            .app
            .store
            .lock()
            .unwrap()
            .automation_run_log(&def.id, &format!("event:{id1}"))
            .unwrap();
        let log2 = f
            .app
            .store
            .lock()
            .unwrap()
            .automation_run_log(&def.id, &format!("event:{id2}"))
            .unwrap();
        let text1: Vec<String> = log1
            .iter()
            .map(|e| format!("[{}] {}", e["kind"].as_str().unwrap(), e["message"].as_str().unwrap()))
            .collect();
        let text2: Vec<String> = log2
            .iter()
            .map(|e| format!("[{}] {}", e["kind"].as_str().unwrap(), e["message"].as_str().unwrap()))
            .collect();
        assert!(text1.iter().any(|l| l == "[print] tick scheduledFor=1000"));
        assert!(text1.iter().any(|l| l == "[print] prs complete=True"));
        assert!(text1.iter().any(|l| l.starts_with("[script] Evaluated ")));
        assert!(text1.iter().any(|l| l.contains("[action] skip") && l.contains("clean run 1000")));
        assert!(text1.iter().any(|l| l == "[status] skipped: clean run 1000"));
        assert!(!text1.iter().any(|l| l.contains("2000")));
        assert!(text2.iter().any(|l| l == "[print] tick scheduledFor=2000"));
        assert!(!text2.iter().any(|l| l.contains("1000")));
    }

    #[tokio::test]
    async fn exec_program_captures_output_delivers_result_object_and_marks_failures() {
        let f = crate::github_tracking::tests::Fixture::new().await;
        let cwd = f.s.cwd().to_string_lossy().into_owned();
        {
            let mut catalog = f.app.catalog.lock().unwrap();
            catalog
                .data
                .projects
                .push(serde_json::from_value(json!({"id":"p","name":"Disk"})).unwrap());
            catalog.data.orchestrator = Some(f.s.id.clone());
        }
        f.s.data.lock().unwrap().project_id = None;
        crate::input_queue::initialize(&f.app).unwrap();

        // Standalone scheduled script: no GitHub connection and no harness provider required.
        let ok_source = format!(
            r#"load("@agentworks//workflow.star", "WorkflowContext", "Event", "Action", "exec")

SETTINGS = {{"cwd":{cwd:?},"projectId":"p","hostId":"local","title":"Clean ok"}}

def on_tick(ctx: WorkflowContext, event: Event) -> list[Action]:
    res = exec(["/bin/sh", "-c", "echo freed 12MB; echo warn >&2"])
    print("code=" + str(res.code))
    print("stdout=" + res.stdout.strip())
    print("stderr=" + res.stderr.strip())
    return []

agent.register_schedule(
    on_tick,
    at = "03:00",
    time_zone = "UTC",
    days = [1, 2, 3, 4, 5, 6, 7],
    settings = SETTINGS,
)
"#,
            cwd = cwd
        );
        let mut def: Definition = serde_json::from_value(json!({
            "id": "disk-ok",
            "name": "Clean ok",
            "provider": "script",
            "model": null,
            "cwd": cwd,
            "locationId": "l",
            "hostId": "local",
            "projectId": "p",
            "prompt": "",
            "enabled": true,
            "created": 1,
            "updated": 1,
            "revision": 1,
            "workflow": {"version":1,"trigger":{"kind":"script","script":"disk_ok.star","parameters":{}},"steps":[]}
        }))
        .unwrap();
        let recipe = scripts::resolve_source(&f.app.scripts.engine(), trigger(&def).unwrap(), &ok_source).unwrap();
        assert!(recipe.scope.is_none());
        def.script_hash = Some(recipe.script.hash.clone());
        def.script_schedule = recipe.schedule.clone();
        f.app
            .store
            .lock()
            .unwrap()
            .save_automation_source(&def, None, None, Some(&ok_source))
            .unwrap();

        let (id_ok, _) = queue_scheduled(&f.app, &def, "schedule:1000").unwrap();
        let (_, mut payload_ok) = f
            .app
            .store
            .lock()
            .unwrap()
            .pending_review_events(&def.id, def.revision)
            .unwrap()
            .into_iter()
            .next()
            .unwrap();
        payload_ok["prContext"] = event_pr_context(&f.app, &def, &payload_ok, false).await.unwrap();
        dispatch(&f.app, &def, &id_ok, &payload_ok).await.unwrap();

        let runs_ok = f.app.store.lock().unwrap().automation_runs(&def.id).unwrap();
        assert_eq!(runs_ok[0]["status"], "completed");
        assert!(runs_ok[0]["sessionId"].is_null());
        let logs_ok: Vec<String> = f
            .app
            .store
            .lock()
            .unwrap()
            .automation_run_log(&def.id, &format!("event:{id_ok}"))
            .unwrap()
            .into_iter()
            .map(|e| format!("[{}] {}", e["kind"].as_str().unwrap(), e["message"].as_str().unwrap()))
            .collect();
        assert!(logs_ok.iter().any(|l| l == "[stdout] freed 12MB"));
        assert!(logs_ok.iter().any(|l| l == "[stderr] warn"));
        assert!(logs_ok.iter().any(|l| l == "[print] code=0"));
        assert!(logs_ok.iter().any(|l| l == "[print] stdout=freed 12MB"));
        assert!(logs_ok.iter().any(|l| l == "[print] stderr=warn"));

        // Non-zero exit marks run failed while still letting script inspect result and notify orchestrator.
        let fail_source = format!(
            r#"load("@agentworks//workflow.star", "WorkflowContext", "Event", "Action", "exec", "send_message")

SETTINGS = {{"cwd":{cwd:?},"projectId":"p","hostId":"local","title":"Clean fail"}}

def on_tick(ctx: WorkflowContext, event: Event) -> list[Action]:
    res = exec(["/bin/sh", "-c", "echo bad >&2; exit 7"])
    if res.code != 0:
        return [send_message("orchestrator", "clean failed (" + str(res.code) + "): " + res.stderr.strip())]
    return []

agent.register_schedule(
    on_tick,
    at = "03:00",
    time_zone = "UTC",
    days = [1, 2, 3, 4, 5, 6, 7],
    settings = SETTINGS,
)
"#,
            cwd = cwd
        );
        let mut def_fail = def.clone();
        def_fail.id = "disk-fail".into();
        def_fail.workflow = Some(Workflow {
            version: 1,
            trigger: Trigger::Script(scripts::ScriptTrigger {
                script: "disk_fail.star".into(),
                handler: "default".into(),
                parameters: Default::default(),
            }),
            steps: Vec::new(),
        });
        let recipe_fail = scripts::resolve_source(&f.app.scripts.engine(), trigger(&def_fail).unwrap(), &fail_source).unwrap();
        def_fail.script_hash = Some(recipe_fail.script.hash.clone());
        f.app
            .store
            .lock()
            .unwrap()
            .save_automation_source(&def_fail, None, None, Some(&fail_source))
            .unwrap();
        let (id_fail, _) = queue_scheduled(&f.app, &def_fail, "schedule:2000").unwrap();
        let (_, mut payload_fail) = f
            .app
            .store
            .lock()
            .unwrap()
            .pending_review_events(&def_fail.id, def_fail.revision)
            .unwrap()
            .into_iter()
            .next()
            .unwrap();
        payload_fail["prContext"] = json!({"stale":false,"complete":true,"rows":[]});
        dispatch(&f.app, &def_fail, &id_fail, &payload_fail).await.unwrap();

        let runs_fail = f.app.store.lock().unwrap().automation_runs(&def_fail.id).unwrap();
        assert_eq!(runs_fail[0]["status"], "failed");
        assert_eq!(f.s.data.lock().unwrap().input_queue.items.len(), 1);
        assert_eq!(
            f.s.data.lock().unwrap().input_queue.items[0].text,
            "clean failed (7): bad"
        );

        // Timeout kills program, delivers timed_out = True, and marks run failed.
        let timeout_source = format!(
            r#"load("@agentworks//workflow.star", "WorkflowContext", "Event", "Action", "exec")

SETTINGS = {{"cwd":{cwd:?},"projectId":"p","hostId":"local","title":"Clean timeout"}}

def on_tick(ctx: WorkflowContext, event: Event) -> list[Action]:
    res = exec(["/bin/sh", "-c", "sleep 5"], timeout_seconds = 1)
    print("timed_out=" + str(res.timed_out) + " code=" + str(res.code))
    return []

agent.register_schedule(
    on_tick,
    at = "03:00",
    time_zone = "UTC",
    days = [1, 2, 3, 4, 5, 6, 7],
    settings = SETTINGS,
)
"#,
            cwd = cwd
        );
        let mut def_timeout = def.clone();
        def_timeout.id = "disk-timeout".into();
        def_timeout.workflow = Some(Workflow {
            version: 1,
            trigger: Trigger::Script(scripts::ScriptTrigger {
                script: "disk_timeout.star".into(),
                handler: "default".into(),
                parameters: Default::default(),
            }),
            steps: Vec::new(),
        });
        let recipe_timeout = scripts::resolve_source(&f.app.scripts.engine(), trigger(&def_timeout).unwrap(), &timeout_source).unwrap();
        def_timeout.script_hash = Some(recipe_timeout.script.hash.clone());
        f.app
            .store
            .lock()
            .unwrap()
            .save_automation_source(&def_timeout, None, None, Some(&timeout_source))
            .unwrap();
        let (id_to, _) = queue_scheduled(&f.app, &def_timeout, "schedule:3000").unwrap();
        let (_, mut payload_to) = f
            .app
            .store
            .lock()
            .unwrap()
            .pending_review_events(&def_timeout.id, def_timeout.revision)
            .unwrap()
            .into_iter()
            .next()
            .unwrap();
        payload_to["prContext"] = json!({"stale":false,"complete":true,"rows":[]});
        dispatch(&f.app, &def_timeout, &id_to, &payload_to).await.unwrap();
        let runs_to = f.app.store.lock().unwrap().automation_runs(&def_timeout.id).unwrap();
        assert_eq!(runs_to[0]["status"], "failed");
        let logs_to: Vec<String> = f
            .app
            .store
            .lock()
            .unwrap()
            .automation_run_log(&def_timeout.id, &format!("event:{id_to}"))
            .unwrap()
            .into_iter()
            .map(|e| format!("[{}] {}", e["kind"].as_str().unwrap(), e["message"].as_str().unwrap()))
            .collect();
        assert!(logs_to.iter().any(|l| l == "[print] timed_out=True code=None"));

        // cwd outside allowed roots is rejected before executing anything.
        let mut failures = Vec::new();
        let rejected = run_inline_exec(
            &f.app,
            &def,
            "bad",
            agentworks_starlark::engine::ExecRequest {
                argv: vec!["/bin/true".into()],
                cwd: Some("/etc".into()),
                timeout_seconds: None,
            },
            &mut failures,
        );
        assert!(rejected.is_err());
    }
}
