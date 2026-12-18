//! Human-invoked Starlark functions. Application effects use existing validators.
use crate::{ApiResult, App, Create, fail};
use agentworks_database::action_receipts;
use agentworks_starlark::engine::{Capability, action_form, content_hash};
use axum::{
    Json,
    extract::{Path, State},
    http::StatusCode,
};
use serde::Deserialize;
use serde_json::{Value, json};
use std::sync::{Arc, Mutex};

#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct Invocation {
    request_id: String,
    hash: String,
    #[serde(default = "empty")]
    settings: Value,
    project_id: Option<String>,
    session_id: Option<String>,
    pr: Option<Value>,
}
fn empty() -> Value {
    json!({})
}
fn bad(error: impl ToString) -> (StatusCode, String) {
    fail(StatusCode::BAD_REQUEST, error.to_string())
}

pub async fn run(
    State(app): State<App>,
    Path((name, action)): Path<(String, String)>,
    Json(input): Json<Invocation>,
) -> ApiResult {
    if input.request_id.is_empty()
        || input.request_id.len() > 100
        || input.request_id.chars().any(char::is_control)
    {
        return Err(bad("Supply an action request ID up to 100 bytes"));
    }
    if action_receipts::request_expired(&input.request_id).map_err(bad)? {
        return Ok(Json(
            json!({"status":"expired","operations":[],"error":"This action's seven-day recovery window expired. Inspect previous sessions before starting a new invocation."}),
        ));
    }
    let engine = app.scripts.engine();
    let source = app
        .store
        .lock()
        .unwrap()
        .scripts()
        .map_err(bad)?
        .into_iter()
        .find(|s| s.name == name && s.enabled)
        .ok_or_else(|| fail(StatusCode::NOT_FOUND, "Action script missing or disabled"))?
        .source;
    if content_hash(&source) != input.hash {
        return Err(fail(
            StatusCode::CONFLICT,
            "Action changed; reload before invoking it",
        ));
    }
    let registered = engine.compile_registered(&name, &source).map_err(bad)?;
    let script = registered
        .handlers
        .iter()
        .find(|h| {
            h.capability == Capability::Action
                && h.action.as_ref().is_some_and(|d| d["name"] == action)
        })
        .ok_or_else(|| fail(StatusCode::NOT_FOUND, "Action not found"))?
        .clone();
    let descriptor = script.action.as_ref().unwrap();
    let settings =
        action_form::parameters(&descriptor["settings"], &input.settings).map_err(bad)?;
    if descriptor["context"] == "pr" && input.pr.is_none() {
        return Err(bad("Select a GitHub PR first"));
    }
    let session = input
        .session_id
        .as_deref()
        .map(|id| crate::session(&app, id).map(|s| s.meta()))
        .transpose()?;
    if input
        .pr
        .as_ref()
        .is_some_and(|p| p.to_string().len() > 16384 || !p.is_object())
    {
        return Err(bad("Invalid selected PR"));
    }
    let context = json!({"state":{},"settings":settings,"project_id":input.project_id,"session":session,"pr":input.pr});
    // Binding excludes live session metadata: a retry is still the same invocation
    // even if the selected session's status changes while effects run.
    let binding=json!({"script":name,"action":action,"hash":input.hash,"settings":settings,"projectId":input.project_id,"sessionId":input.session_id,"pr":input.pr}).to_string();
    if let Some(previous) = app
        .store
        .lock()
        .unwrap()
        .begin_action_run(&input.request_id, &binding)
        .map_err(bad)?
    {
        return Ok(Json(previous));
    }
    let operations = Arc::new(Mutex::new(Vec::<Value>::new()));
    let completed = operations.clone();
    let request = input.request_id.clone();
    let runtime = tokio::runtime::Handle::current();
    let dispatch_app = app.clone();
    let project = input.project_id;
    let result=tokio::task::spawn_blocking(move || {
        let mut used=std::collections::HashSet::new();
        engine.call_action(&script,&context,move |op,mut args| {
            if matches!(op,"create_session"|"queue_input") {
                let key=args["key"].as_str().ok_or("Supply an operation key")?;
                if key.is_empty() || key.len()>64 || !key.bytes().all(|b|b.is_ascii_alphanumeric()||matches!(b,b'_'|b'-')) || !used.insert(format!("{op}:{key}")) {return Err("Use unique operation keys of 1–64 letters, digits, _ or -".into());}
                args["requestId"]=json!(format!("action:{}",&content_hash(&format!("{request}:{op}:{key}"))));
            }
            let result=runtime.block_on(dispatch(&dispatch_app,op,&args,project.as_deref())).map(|Json(value)|value).map_err(|(_,e)|e)?;
            let item=json!({"kind":op,"sessionId":if op=="create_session" { result["id"].clone() } else { args["sessionId"].clone() },"result":result});
            let summary=action_receipts::compact(&json!({"status":"interrupted","operations":[item]})).map_err(|e|e.to_string())?;
            completed.lock().unwrap().push(summary["operations"][0].clone());
            let partial=json!({"status":"interrupted","operations":*completed.lock().unwrap(),"error":"Action is running or was interrupted. Inspect completed operations before invoking it again."});
            dispatch_app.store.lock().unwrap().save_action_run(&request,&partial).map_err(|e|e.to_string())?;
            Ok(result)
        })
    }).await;
    let error = match result {
        Ok(Ok(_)) => None,
        Ok(Err(e)) => Some(e.to_string()),
        Err(e) => Some(e.to_string()),
    };
    let response = json!({"status":if error.is_some(){"failed"}else{"succeeded"},"error":error,"operations":*operations.lock().unwrap()});
    let response = app
        .store
        .lock()
        .unwrap()
        .save_action_run(&input.request_id, &response)
        .map_err(bad)?;
    Ok(Json(response))
}
async fn dispatch(app: &App, op: &str, args: &Value, project: Option<&str>) -> ApiResult {
    match op {
        "create_session" => {
            let mut settings = args["settings"].clone();
            let object = settings
                .as_object_mut()
                .ok_or_else(|| bad("Session settings must be a dict"))?;
            // Never allow scripts to impersonate another creation source.
            object.insert("requestId".into(), args["requestId"].clone());
            object.entry("cwd").or_insert(json!(""));
            object.entry("projectId").or_insert(json!(project));
            let request: Create = serde_json::from_value(settings).map_err(bad)?;
            crate::create_session(State(app.clone()), Json(request)).await
        }
        "attach_pr" => {
            let id = args["sessionId"]
                .as_str()
                .ok_or_else(|| bad("Missing session ID"))?;
            let pr = &args["pr"];
            let link = crate::github::Link {
                host: pr["host"]
                    .as_str()
                    .ok_or_else(|| bad("Missing PR host"))?
                    .into(),
                owner: pr["owner"]
                    .as_str()
                    .ok_or_else(|| bad("Missing PR owner"))?
                    .into(),
                repo: pr["repo"]
                    .as_str()
                    .ok_or_else(|| bad("Missing PR repo"))?
                    .into(),
                number: pr["number"]
                    .as_u64()
                    .ok_or_else(|| bad("Missing PR number"))?,
                kind: "pullRequest".into(),
            };
            crate::github::attach_action_pr(app, id, link).await
        }
        "queue_input" => {
            let id = args["sessionId"]
                .as_str()
                .ok_or_else(|| bad("Missing session ID"))?;
            let text = args["text"]
                .as_str()
                .ok_or_else(|| bad("Missing input text"))?;
            let request = args["requestId"].as_str().unwrap();
            let _run = app.run_lock.lock().await;
            crate::input_queue::enqueue_locked(app, id, text, request, false)
        }
        _ => Err(bad("Unsupported action operation")),
    }
}

/// Expired receipts are removed even when no more actions are invoked.
pub async fn maintenance(app: App) {
    let mut interval = tokio::time::interval(std::time::Duration::from_secs(3600));
    loop {
        interval.tick().await;
        if let Err(error) = app.store.lock().unwrap().prune_action_runs() {
            eprintln!("Action receipt cleanup failed: {error}");
        }
    }
}
