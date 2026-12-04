//! Authored/assigned/review-requested open PR membership, fetched only by active dashboard reads.
use super::*;
#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct Polling {
    host: String,
    interval_seconds: u64,
}
pub async fn save_polling(State(app): State<App>, Json(mut input): Json<Polling>) -> ApiResult {
    input.host = input.host.to_ascii_lowercase();
    if !valid_host(&input.host) || !(60..=3600).contains(&input.interval_seconds) {
        return Err(fail(
            StatusCode::BAD_REQUEST,
            "Choose a configured host and a polling interval from 1 to 60 minutes",
        ));
    }
    let hub = app.github.state.lock().await;
    let mut catalog = app.catalog.lock().unwrap();
    let mut config = catalog.data.github.clone();
    if !config.connections.iter().any(|c| c.host == input.host)
        && !hub
            .discovery
            .as_ref()
            .and_then(|(_, result)| result.as_ref().ok())
            .is_some_and(|rows| rows.iter().any(|a| a.host == input.host))
    {
        return Err(fail(
            StatusCode::BAD_REQUEST,
            "Rediscover GitHub accounts or configure this host first",
        ));
    }
    config
        .poll_intervals
        .insert(input.host.clone(), input.interval_seconds);
    catalog.github(config).map_err(|_| {
        fail(
            StatusCode::INSUFFICIENT_STORAGE,
            "Could not save GitHub polling settings",
        )
    })?;
    drop(catalog);
    app.store
        .lock()
        .unwrap()
        .invalidate_host_tracking(&input.host)
        .map_err(|_| {
            fail(
                StatusCode::INSUFFICIENT_STORAGE,
                "Could not reschedule GitHub polling",
            )
        })?;
    Ok(Json(
        json!({"host":input.host,"intervalSeconds":input.interval_seconds}),
    ))
}
fn account_key(connection: &Connection) -> String {
    format!(
        "{}:{}",
        connection.host,
        connection.login.to_ascii_lowercase()
    )
}
// Account-private review state stays on the membership row, outside the shared
// PR status pool: a session refresh must not erase another account's reminder.
pub(super) const PENDING_REVIEW_FIELDS: &str = r#"
 pendingReview: reviews(first:1, author:$login, states:[PENDING]) {
   totalCount nodes { state author { login } comments { totalCount } }
 }
"#;
pub(super) fn pending_reviews(raw: &Value, login: &str) -> Value {
    let mut result = json!({"complete":false,"accounts":[],"fetchedAt":now(),"stale":false});
    let reviews = &raw["pendingReview"];
    let (Some(total), Some(nodes)) = (reviews["totalCount"].as_u64(), reviews["nodes"].as_array())
    else {
        return result;
    };
    if nodes.len() as u64 > total || (total > 0 && nodes.is_empty()) {
        return result;
    }
    let mut comments = 0u64;
    for review in nodes {
        if review["state"] != "PENDING"
            || !review["author"]["login"]
                .as_str()
                .is_some_and(|s| s.eq_ignore_ascii_case(login))
        {
            return result;
        }
        let Some(count) = review["comments"]["totalCount"].as_u64() else {
            return result;
        };
        comments = comments.saturating_add(count);
    }
    result["complete"] = json!(total == nodes.len() as u64);
    if total > 0 {
        result["accounts"] = json!([{"login":login,"commentCount":comments}]);
    }
    result
}
fn merge_pending_reviews(a: &Value, b: &Value) -> Value {
    let mut accounts: std::collections::BTreeMap<String, Value> = std::collections::BTreeMap::new();
    for value in [a, b] {
        for account in value["accounts"].as_array().into_iter().flatten() {
            if let Some(login) = account["login"].as_str() {
                accounts.insert(login.to_ascii_lowercase(), account.clone());
            }
        }
    }
    json!({"complete":a["complete"] == true && b["complete"] == true,
        "stale":a["stale"] == true || b["stale"] == true,
        "fetchedAt":a["fetchedAt"].as_u64().unwrap_or_default().min(b["fetchedAt"].as_u64().unwrap_or_default()),
        "accounts":accounts.into_values().collect::<Vec<_>>()})
}
async fn search(client: &octocrab::Octocrab, connection: &Connection) -> Result<Value, Failure> {
    // Separate searches make authored OR assigned OR review-requested explicit on public and GHE hosts.
    let query = format!(
        r#"query($authored:String!,$assigned:String!,$reviewRequested:String!,$login:String!,$a:String,$b:String,$c:String) {{
      viewer {{ login }}
      authored: search(query:$authored,type:ISSUE,first:100,after:$a) {{ issueCount pageInfo {{ hasNextPage endCursor }} nodes {{ ... on PullRequest {{ {PR_FIELDS} {PENDING_REVIEW_FIELDS} repository {{ name owner {{ login }} }} }} }} }}
      assigned: search(query:$assigned,type:ISSUE,first:100,after:$b) {{ issueCount pageInfo {{ hasNextPage endCursor }} nodes {{ ... on PullRequest {{ {PR_FIELDS} {PENDING_REVIEW_FIELDS} repository {{ name owner {{ login }} }} }} }} }}
      reviewRequested: search(query:$reviewRequested,type:ISSUE,first:100,after:$c) {{ issueCount pageInfo {{ hasNextPage endCursor }} nodes {{ ... on PullRequest {{ {PR_FIELDS} {PENDING_REVIEW_FIELDS} repository {{ name owner {{ login }} }} }} }} }}
    }}"#
    );
    let mut a = Value::Null;
    let mut b = Value::Null;
    let mut c = Value::Null;
    let mut done = [false, false, false];
    let mut rows: HashMap<String, Value> = HashMap::new();
    let mut complete = false;
    for _ in 0..5 {
        let data=graphql(client,&connection.host,query.clone(),json!({"login":connection.login,"authored":format!("is:pr is:open author:{} sort:updated-desc",connection.login),"assigned":format!("is:pr is:open assignee:{} sort:updated-desc",connection.login),"reviewRequested":format!("is:pr is:open review-requested:{} sort:updated-desc",connection.login),"a":a,"b":b,"c":c})).await?;
        if !data["viewer"]["login"]
            .as_str()
            .is_some_and(|s| s.eq_ignore_ascii_case(&connection.login))
        {
            return Err("GitHub search identity does not match the selected account".into());
        }
        for (index, name) in ["authored", "assigned", "reviewRequested"]
            .iter()
            .enumerate()
        {
            if done[index] {
                continue;
            }
            let list = &data[*name];
            let nodes = list["nodes"]
                .as_array()
                .ok_or("GitHub returned an incomplete PR list")?;
            for raw in nodes {
                if raw["state"] != "OPEN" {
                    continue;
                }
                let owner = raw["repository"]["owner"]["login"]
                    .as_str()
                    .filter(|s| valid_name(s))
                    .ok_or("GitHub returned an invalid PR repository")?;
                let repo = raw["repository"]["name"]
                    .as_str()
                    .filter(|s| valid_name(s))
                    .ok_or("GitHub returned an invalid PR repository")?;
                let number = raw["number"]
                    .as_u64()
                    .filter(|n| *n > 0)
                    .ok_or("GitHub returned an invalid PR number")?;
                let key = format!("{owner}/{repo}/{number}").to_ascii_lowercase();
                let row=rows.entry(key).or_insert_with(|| {
                    let mut resource=normalize(raw,"pullRequest",false,None);
                    // Scope the destination to the authenticated host and validated repository.
                    resource["url"]=json!(format!("https://{}/{owner}/{repo}/pull/{number}",connection.host));
                    resource["title"]=json!(raw["title"].as_str().unwrap_or_default().chars().take(256).collect::<String>());
                    json!({"repository":{"host":connection.host,"owner":owner,"name":repo},"pr":resource,"authored":false,"assigned":false,"reviewRequested":false,"login":connection.login,"pendingReviews":pending_reviews(raw,&connection.login)})
                });
                row[*name] = json!(true);
            }
            let more = list["pageInfo"]["hasNextPage"]
                .as_bool()
                .ok_or("GitHub returned incomplete PR pagination")?;
            done[index] = !more;
            if more {
                let next = list["pageInfo"]["endCursor"]
                    .as_str()
                    .filter(|s| !s.is_empty())
                    .ok_or("GitHub omitted a PR page cursor")?;
                let cursor = match index {
                    0 => &mut a,
                    1 => &mut b,
                    _ => &mut c,
                };
                if *cursor == next {
                    return Err("GitHub repeated a PR page cursor".into());
                }
                *cursor = json!(next);
            }
        }
        if done.iter().all(|d| *d) {
            complete = true;
            break;
        }
    }
    let mut rows: Vec<_> = rows.into_values().collect();
    rows.sort_by(|a, b| {
        b["pr"]["updatedAt"]
            .as_str()
            .cmp(&a["pr"]["updatedAt"].as_str())
    });
    Ok(json!({"rows":rows,"complete":complete,"fetchedAt":now()}))
}
/// Read the shared membership cache, optionally refreshing due accounts. The
/// dashboard and automations share cache entries, request serialization and backoff.
pub async fn pulls(State(app): State<App>) -> ApiResult {
    pull_snapshot(&app, None, true).await.map(Json)
}

pub(crate) async fn automation_pulls(
    app: &App,
    host: &str,
    account: &str,
    owner: &str,
    repo: &str,
    refresh_if_stale: bool,
) -> Result<Value, (StatusCode, String)> {
    let snapshot = pull_snapshot(app, Some((host, account)), refresh_if_stale).await?;
    let selected = &snapshot["hosts"][0];
    let cache = &selected["cache"][0];
    let mut rows = Vec::new();
    let mut bytes = 0;
    let mut truncated = false;
    for row in selected["rows"]
        .as_array()
        .into_iter()
        .flatten()
        .filter(|row| {
            row["repository"]["owner"]
                .as_str()
                .is_some_and(|s| owner == "*" || s.eq_ignore_ascii_case(owner))
                && row["repository"]["name"]
                    .as_str()
                    .is_some_and(|s| repo == "*" || s.eq_ignore_ascii_case(repo))
        })
    {
        // Keep the script context within its existing input budget. Detailed
        // checks and presentation badges stay in the shared cache.
        let mut pr = serde_json::Map::new();
        for field in [
            "number",
            "url",
            "title",
            "author",
            "state",
            "draft",
            "headSha",
            "headBranch",
            "baseBranch",
            "updatedAt",
            "reviewDecision",
            "reviewSummary",
        ] {
            pr.insert(field.into(), row["pr"][field].clone());
        }
        pr.insert("checks".into(), json!({"state":row["pr"]["checks"]["state"],"complete":row["pr"]["checks"]["complete"]}));
        let summary = json!({"repository":row["repository"],"pr":pr,"authored":row["authored"],"assigned":row["assigned"],"reviewRequested":row["reviewRequested"],"fetchedAt":row["fetchedAt"],"stale":row["stale"]});
        bytes += summary.to_string().len();
        if bytes > 16 * 1024 {
            truncated = true;
            break;
        }
        rows.push(summary);
    }
    Ok(
        json!({"host":host,"account":account,"repository":format!("{owner}/{repo}"),"rows":rows,
        "fetchedAt":cache["fetchedAt"],"stale":cache["stale"] != false,"complete":cache["complete"] == true && !truncated,"truncated":truncated,
        "retryAt":cache["retryAt"],"error":if selected.is_null(){json!("The selected GitHub account is disabled or unavailable")}else{cache["error"].clone()}}),
    )
}

async fn refresh_membership(
    hub: &mut HubState,
    connection: &Connection,
    ttl: u64,
    interval: u64,
    refresh_if_stale: bool,
    fetch: impl std::future::Future<Output = Result<Value, Failure>>,
) -> Result<(Option<String>, u64), (StatusCode, String)> {
    let key = account_key(connection);
    let due = hub
        .browser
        .get(&key)
        .is_none_or(|(at, _)| at.elapsed().as_millis() >= ttl as u128);
    let mut error = hub.failures.get(&key).map(|(_, message)| message.clone());
    let mut retry_at = hub.failures.get(&key).map_or(0, |(until, _)| *until);
    if refresh_if_stale && due {
        if let Some((until, message)) = hub.failures.get(&key).filter(|(until, _)| *until > now()) {
            error = Some(message.clone());
            retry_at = *until;
        } else {
            let fetched = tokio::time::timeout(Duration::from_secs(50), fetch)
                .await
                .unwrap_or_else(|_| Err("GitHub PR list refresh timed out".into()));
            match fetched {
                Ok(value) => {
                    error = None;
                    retry_at = 0;
                    hub.failures.remove(&key);
                    if hub.browser.len() >= 40 && !hub.browser.contains_key(&key) {
                        hub.browser.clear();
                    }
                    for row in value["rows"].as_array().into_iter().flatten() {
                        let repo: Repository = serde_json::from_value(row["repository"].clone())
                            .map_err(|_| {
                                fail(
                                    StatusCode::BAD_GATEWAY,
                                    "GitHub returned an invalid repository",
                                )
                            })?;
                        remember_prs(
                            hub,
                            &repo,
                            &connection.login,
                            &json!({"resources":[row["pr"]]}),
                        );
                    }
                    hub.browser.insert(key, (Instant::now(), value));
                }
                Err(failure) => {
                    error = Some(failure.message.clone());
                    retry_at = failure.retry_at.max(now() + interval);
                    hub.failures.insert(key, (retry_at, failure.message));
                }
            }
        }
    }
    Ok((error, retry_at))
}

async fn pull_snapshot(
    app: &App,
    scope: Option<(&str, &str)>,
    refresh_if_stale: bool,
) -> Result<Value, (StatusCode, String)> {
    let config = app.catalog.lock().unwrap().data.github.clone();
    let mut hub = app.github.state.lock().await;
    let mut hosts: std::collections::BTreeMap<String, Value> = std::collections::BTreeMap::new();
    for connection in config.connections.iter().filter(|c| {
        c.enabled
            && scope.is_none_or(|(host, account)| {
                c.host.eq_ignore_ascii_case(host) && c.login.eq_ignore_ascii_case(account)
            })
    }) {
        let interval = config
            .poll_intervals
            .get(&connection.host)
            .copied()
            .unwrap_or(300)
            .clamp(60, 3600)
            * 1000;
        let key = account_key(connection);
        let live = octobot::live_interval(&app, &connection.host, &connection.login).is_some();
        let fresh = |hub: &HubState| {
            let listed = hub.browser.get(&key).into_iter().flat_map(|(_, v)| {
                v["rows"].as_array().into_iter().flatten().map(|row| {
                    let repo = serde_json::from_value::<Repository>(row["repository"].clone());
                    repo.ok()
                        .and_then(|repo| {
                            hub.prs
                                .get(&pr_key(&repo, &connection.login, &row["pr"]["number"]))
                        })
                        .map_or(&row["pr"], |(_, pr)| pr)
                })
            });
            fresh_for(&app, &connection.host, &connection.login, listed)
        };
        let ttl = fresh(&hub);
        let (error, retry_at) = refresh_membership(
            &mut hub,
            connection,
            ttl,
            interval,
            refresh_if_stale,
            async {
                let client = client(connection).await?;
                search(&client, connection).await
            },
        )
        .await?;
        let ttl = fresh(&hub);
        let host=hosts.entry(connection.host.clone()).or_insert_with(||json!({"host":connection.host,"intervalMs":ttl,"live":false,"accounts":[],"cache":[],"rows":[],"messages":[],"nextPollAt":u64::MAX}));
        if live {
            host["live"] = json!(true);
        }
        host["accounts"]
            .as_array_mut()
            .unwrap()
            .push(json!(connection.login));
        if let Some(message) = &error {
            host["messages"]
                .as_array_mut()
                .unwrap()
                .push(json!({"login":connection.login,"message":message}));
        }
        let cached = hub.browser.get(&key);
        let mut next = cached
            .map(|(at, _)| now() + ttl.saturating_sub(at.elapsed().as_millis() as u64))
            .unwrap_or(now() + ttl)
            .max(retry_at);
        // Hints patch the cached listing; rereading it costs no GitHub request.
        if live {
            next = next.min(now() + 15_000);
        }
        host["nextPollAt"] = json!(host["nextPollAt"].as_u64().unwrap_or(next).min(next));
        if scope.is_some() {
            host["cache"].as_array_mut().unwrap().push(json!({"login":connection.login,
                "fetchedAt":cached.map(|(_, value)| &value["fetchedAt"]),
                "stale":error.is_some() || cached.is_none_or(|(at, _)| at.elapsed().as_millis() >= ttl as u128),
                "complete":cached.is_some_and(|(_, value)| value["complete"] == true),"error":error,"retryAt":retry_at}));
        }
        if let Some((at, value)) = cached {
            if value["complete"] != true {
                host["messages"].as_array_mut().unwrap().push(json!({"login":connection.login,"message":"Showing up to 500 PRs per category (created, assigned, review requested); more results exist"}));
            }
            for row in value["rows"].as_array().into_iter().flatten() {
                let mut row = row.clone();
                let repo: Repository = serde_json::from_value(row["repository"].clone()).unwrap();
                if let Some((_, pr)) =
                    hub.prs
                        .get(&pr_key(&repo, &connection.login, &row["pr"]["number"]))
                {
                    row["pr"] = pr.clone();
                }
                // A shared status update can close a PR before the next membership search.
                if row["pr"]["state"] != "OPEN" {
                    continue;
                }
                let mut badge = crate::session_badges::pr_badge(&row["pr"], false);
                let stale = error.is_some()
                    || at.elapsed().as_millis()
                        >= if scope.is_some() {
                            ttl as u128
                        } else {
                            2 * ttl as u128
                        };
                if stale {
                    badge.tone = "neutral".into();
                    badge
                        .tooltip
                        .push_str(" · Status unavailable or out of date");
                }
                if row["pendingReviews"].is_null() {
                    row["pendingReviews"] = pending_reviews(&Value::Null, &connection.login);
                }
                row["pendingReviews"]["stale"] = json!(stale);
                if stale {
                    row["pendingReviews"]["complete"] = json!(false);
                }
                row["badge"] = json!(badge);
                row["fetchedAt"] = value["fetchedAt"].clone();
                row["stale"] = json!(stale);
                host["rows"].as_array_mut().unwrap().push(row);
            }
        }
    }
    // A PR visible through several selected identities occupies one row per host.
    for host in hosts.values_mut() {
        let rows = std::mem::take(host["rows"].as_array_mut().unwrap());
        let mut unique: std::collections::BTreeMap<String, Value> =
            std::collections::BTreeMap::new();
        for row in rows {
            let key = json!([
                row["repository"]["owner"],
                row["repository"]["name"],
                row["pr"]["number"]
            ])
            .to_string();
            if let Some(old) = unique.get_mut(&key) {
                let authored = old["authored"] == true || row["authored"] == true;
                let assigned = old["assigned"] == true || row["assigned"] == true;
                let review_requested =
                    old["reviewRequested"] == true || row["reviewRequested"] == true;
                let pending = merge_pending_reviews(&old["pendingReviews"], &row["pendingReviews"]);
                if old["stale"] == true && row["stale"] == false {
                    *old = row;
                }
                old["authored"] = json!(authored);
                old["assigned"] = json!(assigned);
                old["reviewRequested"] = json!(review_requested);
                old["pendingReviews"] = pending;
            } else {
                unique.insert(key, row);
            }
        }
        host["rows"] = json!(unique.into_values().collect::<Vec<_>>());
    }
    Ok(
        json!({"hosts":hosts.into_values().collect::<Vec<_>>(),"defaultIntervalMs":DEFAULT_POLL_MS,"credentialHost":"local",
            "octobot":octobot::alerts(&app),"octobotEnabled":config.octobot.iter().any(|s| s.enabled)}),
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    fn raw(number: u64) -> Value {
        let mut pr = json!({"id":format!("pr-{number}"),"number":number,"title":"<b>PR title</b>","url":"https://ignored.invalid","state":"OPEN","isDraft":false,"headRefName":"feature/topic","headRefOid":"a".repeat(40),"headRepository":{"nameWithOwner":"team/repo"},"baseRefName":"main","author":{"login":"fixture"},"reviewDecision":"APPROVED","repository":{"name":"repo","owner":{"login":"team"}},"commits":{"nodes":[{"commit":{"oid":"a".repeat(40),"statusCheckRollup":{"state":"SUCCESS","contexts":{"pageInfo":{"hasNextPage":false},"nodes":[]}}}}]}});
        pr["pendingReview"] = if number == 1 {
            json!({"totalCount":1,"nodes":[{"state":"PENDING","author":{"login":"fixture"},"comments":{"totalCount":3}}]})
        } else {
            json!({"totalCount":0,"nodes":[]})
        };
        pr
    }
    #[tokio::test]
    async fn automation_refresh_is_opt_in_reuses_fresh_cache_and_respects_backoff() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        let calls = AtomicUsize::new(0);
        let connection = Connection {
            host: "github.com".into(),
            login: "fixture".into(),
            enabled: true,
        };
        let key = account_key(&connection);
        let mut hub = HubState::default();
        let fetch = || async {
            calls.fetch_add(1, Ordering::SeqCst);
            Ok(json!({"rows":[],"complete":true,"fetchedAt":now()}))
        };
        refresh_membership(&mut hub, &connection, 60_000, 60_000, false, fetch())
            .await
            .unwrap();
        assert_eq!(calls.load(Ordering::SeqCst), 0);
        assert!(!hub.browser.contains_key(&key));
        refresh_membership(&mut hub, &connection, 60_000, 60_000, true, fetch())
            .await
            .unwrap();
        assert_eq!(calls.load(Ordering::SeqCst), 1); // cold cache
        refresh_membership(&mut hub, &connection, 60_000, 60_000, true, fetch())
            .await
            .unwrap();
        assert_eq!(calls.load(Ordering::SeqCst), 1); // shared fresh cache
        hub.browser.get_mut(&key).unwrap().0 = Instant::now() - Duration::from_secs(120);
        refresh_membership(&mut hub, &connection, 60_000, 60_000, false, fetch())
            .await
            .unwrap();
        assert_eq!(calls.load(Ordering::SeqCst), 1); // stale, opt-out
        refresh_membership(&mut hub, &connection, 60_000, 60_000, true, fetch())
            .await
            .unwrap();
        assert_eq!(calls.load(Ordering::SeqCst), 2); // stale, opt-in
        hub.browser.get_mut(&key).unwrap().0 = Instant::now() - Duration::from_secs(120);
        let fetched_at = hub.browser[&key].1["fetchedAt"].clone();
        let (error, retry_at) =
            refresh_membership(&mut hub, &connection, 60_000, 60_000, true, async {
                calls.fetch_add(1, Ordering::SeqCst);
                Err("Rate limited".into())
            })
            .await
            .unwrap();
        assert_eq!(error.as_deref(), Some("Rate limited"));
        assert!(retry_at > now());
        assert_eq!(hub.browser[&key].1["fetchedAt"], fetched_at);
        refresh_membership(&mut hub, &connection, 60_000, 60_000, true, fetch())
            .await
            .unwrap();
        assert_eq!(calls.load(Ordering::SeqCst), 3); // backoff prevents another poll
    }

    #[tokio::test]
    async fn automation_snapshot_reports_missing_stale_incomplete_and_scoped_data() {
        let f = crate::github_tracking::tests::Fixture::new().await;
        let connection = Connection {
            host: "github.com".into(),
            login: "fixture".into(),
            enabled: true,
        };
        f.app.catalog.lock().unwrap().data.github.connections = vec![connection.clone()];
        let missing = automation_pulls(&f.app, "github.com", "fixture", "team", "repo", false)
            .await
            .unwrap();
        assert_eq!(missing["stale"], true);
        assert_eq!(missing["complete"], false);
        assert_eq!(missing["fetchedAt"], Value::Null);
        let row = |number, repo| json!({"repository":{"host":"github.com","owner":"team","name":repo},"pr":normalize(&raw(number),"pullRequest",false,None),"authored":true,"assigned":false,"reviewRequested":false});
        {
            let mut hub = f.app.github.state.lock().await;
            hub.browser.insert(account_key(&connection), (Instant::now(),json!({"rows":[row(1,"repo"),row(2,"elsewhere")],"complete":true,"fetchedAt":123})));
        }
        let snapshot = automation_pulls(&f.app, "GITHUB.COM", "FIXTURE", "TEAM", "REPO", false)
            .await
            .unwrap();
        assert_eq!(snapshot["rows"].as_array().unwrap().len(), 1);
        assert_eq!(snapshot["rows"][0]["pr"]["number"], 1);
        assert_eq!(snapshot["fetchedAt"], 123);
        assert_eq!(snapshot["stale"], false);
        assert_eq!(snapshot["complete"], true);
        {
            let mut hub = f.app.github.state.lock().await;
            hub.browser.get_mut(&account_key(&connection)).unwrap().0 =
                Instant::now() - Duration::from_secs(7201);
            hub.failures.insert(
                account_key(&connection),
                (now() + 60_000, "Rate limited".into()),
            );
        }
        let failed = automation_pulls(&f.app, "github.com", "fixture", "team", "repo", true)
            .await
            .unwrap();
        assert_eq!(failed["rows"].as_array().unwrap().len(), 1);
        assert_eq!(failed["stale"], true);
        assert_eq!(failed["error"], "Rate limited");
        assert_eq!(failed["fetchedAt"], 123);
        assert!(failed["retryAt"].as_u64().unwrap() > now());
        {
            let mut hub = f.app.github.state.lock().await;
            hub.failures.clear();
            let many: Vec<_> = (1..200).map(|n| row(n, "repo")).collect();
            hub.browser.insert(
                account_key(&connection),
                (
                    Instant::now(),
                    json!({"rows":many,"complete":true,"fetchedAt":456}),
                ),
            );
        }
        let bounded = automation_pulls(&f.app, "github.com", "fixture", "team", "repo", false)
            .await
            .unwrap();
        assert_eq!(bounded["stale"], false);
        assert_eq!(bounded["truncated"], true);
        assert_eq!(bounded["complete"], false);
        assert!(!bounded["rows"].as_array().unwrap().is_empty());
        assert!(bounded.to_string().len() < 20 * 1024);
        let unavailable = automation_pulls(&f.app, "github.com", "other", "team", "repo", true)
            .await
            .unwrap();
        assert!(unavailable["rows"].as_array().unwrap().is_empty());
        assert_eq!(unavailable["stale"], true);
        assert!(unavailable["error"].is_string());
    }

    #[tokio::test]
    async fn all_categories_are_identity_checked_and_deduplicated_on_all_hosts() {
        let wrong = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        let mode = wrong.clone();
        let submitted = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        let submitted_mode = submitted.clone();
        let router=axum::Router::new().route("/{*path}",axum::routing::post(move |Path(path):Path<String>,Json(body):Json<Value>|{let wrong=mode.load(std::sync::atomic::Ordering::SeqCst);let submitted=submitted_mode.load(std::sync::atomic::Ordering::SeqCst);async move {
            let pr = |number| { let mut value=raw(number); if submitted { value["pendingReview"]=json!({"totalCount":0,"nodes":[]}); } value };
            assert_eq!(body["variables"]["login"],"fixture");assert!(body["query"].as_str().unwrap().contains("author:$login, states:[PENDING]"));
            assert!(matches!(path.as_str(),"graphql"|"api/graphql"));assert_eq!(body["variables"]["authored"],"is:pr is:open author:fixture sort:updated-desc");assert_eq!(body["variables"]["assigned"],"is:pr is:open assignee:fixture sort:updated-desc");assert_eq!(body["variables"]["reviewRequested"],"is:pr is:open review-requested:fixture sort:updated-desc");
            Json(json!({"data":{"viewer":{"login":if wrong {"another"} else {"fixture"}},"authored":{"issueCount":1,"pageInfo":{"hasNextPage":false},"nodes":[pr(1)]},"assigned":{"issueCount":2,"pageInfo":{"hasNextPage":false},"nodes":[pr(1),pr(2)]},"reviewRequested":{"issueCount":2,"pageInfo":{"hasNextPage":false},"nodes":[pr(1),pr(3)]}}}))
        }}));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });
        let client = octocrab::Octocrab::builder()
            .personal_token("fixture-only".to_owned())
            .base_uri(format!("http://{addr}/"))
            .unwrap()
            .build()
            .unwrap();
        for host in ["github.com", "ghe-a.example.com", "ghe-b.example.com"] {
            let connection = Connection {
                host: host.into(),
                login: "fixture".into(),
                enabled: true,
            };
            let value = search(&client, &connection)
                .await
                .unwrap_or_else(|e| panic!("{}", e.message));
            assert_eq!(value["rows"].as_array().unwrap().len(), 3);
            let both = value["rows"]
                .as_array()
                .unwrap()
                .iter()
                .find(|r| r["pr"]["number"] == 1)
                .unwrap();
            assert_eq!(both["authored"], true);
            assert_eq!(both["assigned"], true);
            assert_eq!(both["reviewRequested"], true);
            assert_eq!(
                both["pendingReviews"]["accounts"],
                json!([{"login":"fixture","commentCount":3}])
            );
            assert_eq!(both["pendingReviews"]["complete"], true);
            let requested = value["rows"]
                .as_array()
                .unwrap()
                .iter()
                .find(|r| r["pr"]["number"] == 3)
                .unwrap();
            assert_eq!(requested["reviewRequested"], true);
            assert_eq!(requested["authored"], false);
            assert_eq!(requested["assigned"], false);
            assert_eq!(
                both["pr"]["url"],
                format!("https://{host}/team/repo/pull/1")
            );
        }
        submitted.store(true, std::sync::atomic::Ordering::SeqCst);
        let cleared = search(
            &client,
            &Connection {
                host: "github.com".into(),
                login: "fixture".into(),
                enabled: true,
            },
        )
        .await
        .unwrap_or_else(|e| panic!("{}", e.message));
        assert!(
            cleared["rows"]
                .as_array()
                .unwrap()
                .iter()
                .all(|r| r["pendingReviews"]["accounts"] == json!([])
                    && r["pendingReviews"]["complete"] == true)
        );
        wrong.store(true, std::sync::atomic::Ordering::SeqCst);
        assert!(
            search(
                &client,
                &Connection {
                    host: "github.com".into(),
                    login: "fixture".into(),
                    enabled: true
                }
            )
            .await
            .is_err()
        );
        server.abort();
    }
    #[test]
    fn pending_reviews_are_personal_and_unknown_is_not_a_clear_result() {
        let pending = pending_reviews(&raw(1), "FIXTURE");
        assert_eq!(pending["accounts"][0]["commentCount"], 3);
        assert_eq!(pending["complete"], true);
        assert_eq!(pending_reviews(&raw(1), "someone-else")["complete"], false);
        assert_eq!(pending_reviews(&Value::Null, "fixture")["complete"], false);
        let mut body_only = raw(1);
        body_only["pendingReview"]["nodes"][0]["comments"]["totalCount"] = json!(0);
        assert_eq!(
            pending_reviews(&body_only, "fixture")["accounts"]
                .as_array()
                .unwrap()
                .len(),
            1
        );
        let mut submitted = raw(1);
        submitted["pendingReview"]["nodes"][0]["state"] = json!("COMMENTED");
        assert_eq!(
            pending_reviews(&submitted, "fixture")["accounts"],
            json!([])
        );
        assert_eq!(pending_reviews(&submitted, "fixture")["complete"], false);
    }
    #[tokio::test]
    async fn pending_reminders_survive_account_dedup_pool_overlays_and_outages() {
        let f = crate::github_tracking::tests::Fixture::new().await;
        let repo = Repository {
            host: "github.com".into(),
            owner: "team".into(),
            name: "repo".into(),
        };
        f.app
            .catalog
            .lock()
            .unwrap()
            .data
            .github
            .connections
            .push(Connection {
                host: repo.host.clone(),
                login: "second".into(),
                enabled: true,
            });
        {
            let mut hub = f.app.github.state.lock().await;
            for login in ["fixture", "second"] {
                let connection = Connection {
                    host: repo.host.clone(),
                    login: login.into(),
                    enabled: true,
                };
                let mut reminder = pending_reviews(&raw(1), "fixture");
                reminder["accounts"][0]["login"] = json!(login);
                let pr = normalize(&raw(1), "pullRequest", false, None);
                hub.browser.insert(account_key(&connection),(Instant::now(),json!({"rows":[{"repository":repo,"pr":pr,"authored":true,"assigned":false,"reviewRequested":false,"pendingReviews":reminder}],"complete":true,"fetchedAt":now()})));
                // Session status has no private review data and must not erase it.
                remember_prs(&mut hub, &repo, login, &json!({"resources":[pr]}));
            }
            hub.failures.insert(
                "github.com:fixture".into(),
                (now() + 300000, "Fixture outage".into()),
            );
        }
        let Json(result) = pulls(State(f.app.clone())).await.unwrap();
        let rows = result["hosts"][0]["rows"].as_array().unwrap();
        assert_eq!(rows.len(), 1);
        assert_eq!(
            rows[0]["pendingReviews"]["accounts"]
                .as_array()
                .unwrap()
                .len(),
            2
        );
        assert_eq!(rows[0]["pendingReviews"]["complete"], false);
        assert_eq!(rows[0]["pendingReviews"]["stale"], true);
    }
    #[tokio::test]
    async fn host_cadence_cache_and_shared_pr_records_serve_both_consumers() {
        let f = crate::github_tracking::tests::Fixture::new().await;
        let connection = Connection {
            host: "ghe-a.example.com".into(),
            login: "fixture".into(),
            enabled: true,
        };
        f.app
            .catalog
            .lock()
            .unwrap()
            .data
            .github
            .connections
            .push(connection.clone());
        let _ = save_polling(
            State(f.app.clone()),
            Json(Polling {
                host: connection.host.clone(),
                interval_seconds: 60,
            }),
        )
        .await
        .unwrap();
        assert_eq!(poll_interval(&f.app, "github.com"), 300000);
        assert_eq!(poll_interval(&f.app, &connection.host), 60000);
        {
            let mut hub = f.app.github.state.lock().await;
            for host in ["github.com", "ghe-a.example.com"] {
                let connection = Connection {
                    host: host.into(),
                    login: "fixture".into(),
                    enabled: true,
                };
                let pr = normalize(&raw(1), "pullRequest", false, None);
                hub.browser.insert(account_key(&connection),(Instant::now()-Duration::from_secs(61),json!({"rows":[{"repository":{"host":host,"owner":"team","name":"repo"},"pr":pr,"authored":true,"assigned":false,"login":"fixture"}],"fetchedAt":now()-61000,"complete":true})));
            }
            hub.failures.insert(
                account_key(&connection),
                (now() + 60000, "Fixture rate limit".into()),
            );
        }
        let Json(value) = pulls(State(f.app.clone())).await.unwrap();
        assert_eq!(value["hosts"].as_array().unwrap().len(), 2);
        let public = value["hosts"]
            .as_array()
            .unwrap()
            .iter()
            .find(|h| h["host"] == "github.com")
            .unwrap();
        assert_eq!(public["rows"][0]["badge"]["tone"], "success");
        let internal = value["hosts"]
            .as_array()
            .unwrap()
            .iter()
            .find(|h| h["host"] == "ghe-a.example.com")
            .unwrap();
        assert_eq!(internal["rows"][0]["badge"]["tone"], "neutral");
        assert_eq!(internal["messages"][0]["message"], "Fixture rate limit");
        let mut changed = normalize(&raw(1), "pullRequest", false, None);
        changed["reviewSummary"]["state"] = json!("CHANGES_REQUESTED");
        changed["checks"]["state"] = json!("FAILURE");
        remember_prs(
            &mut *f.app.github.state.lock().await,
            &Repository {
                host: "github.com".into(),
                owner: "team".into(),
                name: "repo".into(),
            },
            "fixture",
            &json!({"resources":[changed]}),
        );
        let Json(value) = pulls(State(f.app.clone())).await.unwrap();
        let public = value["hosts"]
            .as_array()
            .unwrap()
            .iter()
            .find(|h| h["host"] == "github.com")
            .unwrap();
        assert_eq!(public["rows"][0]["badge"]["tone"], "danger");
        let mut snapshot = json!({"resources":[normalize(&raw(1),"pullRequest",false,None)]});
        overlay_prs(
            &*f.app.github.state.lock().await,
            &Repository {
                host: "github.com".into(),
                owner: "team".into(),
                name: "repo".into(),
            },
            "fixture",
            &mut snapshot,
            300000,
        );
        assert_eq!(snapshot["resources"][0]["checks"]["state"], "FAILURE");
        assert!(
            save_polling(
                State(f.app.clone()),
                Json(Polling {
                    host: "github.com".into(),
                    interval_seconds: 5
                })
            )
            .await
            .is_err()
        );
    }
}
