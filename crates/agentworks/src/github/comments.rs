//! Account-scoped, bounded comment snapshots for project-linked PRs.
use super::*;
use crate::automations::GithubReview;

async fn fetch(
    client: &octocrab::Octocrab,
    scope: &GithubReview,
    number: &str,
) -> Result<Value, Failure> {
    let prefix = if is_enterprise_server(&scope.host) {
        "/api/v3"
    } else {
        ""
    };
    let mut comments = serde_json::Map::new();
    for (kind, path) in [
        ("conversation", format!("issues/{number}/comments")),
        ("inline", format!("pulls/{number}/comments")),
        ("review", format!("pulls/{number}/reviews")),
    ] {
        let route = format!("{prefix}/repos/{}/{}/{path}", scope.owner, scope.repo);
        let mut complete = false;
        for page in 1..=6 {
            let rows: Value = client
                .get(&route, Some(&[("per_page", 100), ("page", page)]))
                .await
                .map_err(|e| api_error(&e))?;
            let rows = rows.as_array().ok_or("Incomplete PR comments response")?;
            if page == 6 && !rows.is_empty() {
                return Err("PR comment list exceeds 500 entries; baseline was retained".into());
            }
            for row in rows {
                // Pending reviews are private drafts, not published comments.
                if kind == "review" && row["state"] == "PENDING" {
                    continue;
                }
                let id = row["id"].as_u64().ok_or("Missing PR comment identity")?;
                let body = row["body"].as_str().ok_or("Missing PR comment body")?;
                comments.insert(format!("{kind}:{id}"), json!({"id":id,"kind":kind,"body":body,
                    "author":row["user"]["login"],"url":row["html_url"],"createdAt":row["submitted_at"].as_str().or(row["created_at"].as_str()),
                    "path":row["path"],"line":row["line"],"state":row["state"]}));
            }
            if rows.len() < 100 {
                complete = true;
                break;
            }
        }
        if !complete {
            return Err(
                "PR comment list exceeds the pagination limit; baseline was retained".into(),
            );
        }
    }
    Ok(Value::Object(comments))
}

pub(crate) async fn comments(
    app: &App,
    scope: &GithubReview,
    linked: &Value,
) -> Result<Value, String> {
    let connection = app
        .catalog
        .lock()
        .unwrap()
        .data
        .github
        .connections
        .iter()
        .find(|c| {
            c.enabled
                && c.host.eq_ignore_ascii_case(&scope.host)
                && c.login.eq_ignore_ascii_case(&scope.login)
        })
        .cloned()
        .ok_or("Enable the selected GitHub account first")?;
    let mut hub = app.github.state.lock().await;
    let account = format!("{}:{}", scope.host, scope.login);
    let mut snapshot = serde_json::Map::new();
    for (number, row) in linked.as_object().ok_or("Invalid linked PR snapshot")? {
        let key = json!([scope.host, scope.owner, scope.repo, scope.login, number]).to_string();
        let cached = hub
            .comments
            .get(&key)
            .filter(|(at, _)| at.elapsed().as_millis() < poll_interval(app, &scope.host) as u128);
        let value = if let Some((_, value)) = cached {
            value.clone()
        } else {
            if let Some((_, message)) = hub
                .failures
                .get(&account)
                .filter(|(until, _)| *until > now())
            {
                return Err(message.clone());
            }
            let result = tokio::time::timeout(Duration::from_secs(50), async {
                let client = client(&connection).await?;
                fetch(&client, scope, number).await
            })
            .await
            .unwrap_or_else(|_| Err("PR comment refresh timed out".into()));
            match result {
                Ok(value) => {
                    if hub.comments.len() >= 200 {
                        hub.comments.clear();
                    }
                    hub.comments.insert(key, (Instant::now(), value.clone()));
                    hub.failures.remove(&account);
                    value
                }
                Err(e) => {
                    hub.failures.insert(
                        account,
                        (
                            e.retry_at.max(now() + poll_interval(app, &scope.host)),
                            e.message.clone(),
                        ),
                    );
                    return Err(e.message);
                }
            }
        };
        let mut pr = row["pr"].clone();
        pr["headSha"] = row["freshest"].clone();
        snapshot.insert(number.clone(), json!({"pr":pr,"comments":value}));
    }
    Ok(Value::Object(snapshot))
}

#[cfg(test)]
mod tests {
    use super::*;
    #[tokio::test]
    async fn comments_are_paginated_typed_and_fail_closed_on_all_hosts() {
        use std::sync::{
            Arc,
            atomic::{AtomicUsize, Ordering},
        };
        let broken = Arc::new(AtomicUsize::new(0));
        let flag = broken.clone();
        let router = axum::Router::new().route("/{*path}", axum::routing::get(move |axum::extract::Path(path): axum::extract::Path<String>, axum::extract::Query(params): axum::extract::Query<HashMap<String, String>>| {
            let broken = flag.load(Ordering::SeqCst);
            async move {
                assert!(path.starts_with("repos/team/repo/") || path.starts_with("api/v3/repos/team/repo/"));
                assert_eq!(params["per_page"], "100");
                if broken == 1 { return Json(json!({"message":"incomplete"})); }
                if path.ends_with("reviews") {
                    return Json(json!([{"id":1,"body":"Review","state":"APPROVED"},{"id":2,"body":"Draft","state":"PENDING"}]));
                }
                let page: u64 = params["page"].parse().unwrap();
                let count = if page == 1 || broken == 2 { 100 } else { 1 };
                Json(json!((0..count).map(|i| json!({"id":(page-1)*100+i+1,"body":"Comment","user":{"login":"reviewer"}})).collect::<Vec<_>>()))
            }
        }));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });
        let client = octocrab::Octocrab::builder()
            .personal_token("fixture".to_owned())
            .base_uri(format!("http://{addr}/"))
            .unwrap()
            .build()
            .unwrap();
        let mut scope: GithubReview = serde_json::from_value(json!({"host":"github.com","owner":"team","repo":"repo","login":"fixture","commented":true})).unwrap();
        for host in ["github.com", "tenant.ghe.com", "ghe.example.com"] {
            scope.host = host.into();
            let rows = fetch(&client, &scope, "17")
                .await
                .unwrap_or_else(|e| panic!("{}", e.message));
            assert_eq!(rows.as_object().unwrap().len(), 203);
            assert_eq!(rows["inline:101"]["body"], "Comment");
            assert_eq!(rows["conversation:1"]["author"], "reviewer");
            assert_eq!(rows["review:1"]["state"], "APPROVED");
            assert!(rows.get("review:2").is_none());
        }
        broken.store(1, Ordering::SeqCst);
        assert!(fetch(&client, &scope, "17").await.is_err());
        broken.store(2, Ordering::SeqCst);
        assert!(fetch(&client, &scope, "17").await.is_err());
        server.abort();
    }
}
