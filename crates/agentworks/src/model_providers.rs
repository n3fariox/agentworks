//! One provider definition, with explicit availability on execution hosts.
use crate::{ApiResult, App, fail};
use agentworks_runtime::model_providers as profiles;
use axum::{
    Json,
    extract::{Query, State},
    http::StatusCode,
};
use serde::Deserialize;
use serde_json::{Value, json};

#[derive(Default, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct HostQuery {
    pub host_id: Option<String>,
}

pub async fn list(State(_app): State<App>, Query(query): Query<HostQuery>) -> ApiResult {
    let mut result = profiles::dispatch(&json!({"operation":"list"})).map_err(bad)?;
    if let Some(host) = query.host_id {
        result["profiles"].as_array_mut().unwrap().retain(|p| {
            p["hostIds"]
                .as_array()
                .is_some_and(|ids| ids.iter().any(|id| id == &host))
        });
    }
    Ok(Json(result))
}
/// API keys as service credentials (`provider:<id>`), so they are encrypted with the
/// secrets and no session can list or be assigned them. Keys still in the legacy
/// plaintext file are read from it until `migrate_keys` moves them.
pub struct VaultKeys(pub App);
fn key_owner(id: &str) -> String {
    format!("provider:{id}")
}
impl profiles::KeyStore for VaultKeys {
    fn get(&self, legacy: &profiles::LegacyKeys, id: &str) -> Result<Option<String>, String> {
        use crate::secrets::ServiceCredentialError as E;
        match crate::secrets::service_credential(&self.0, &key_owner(id)) {
            Ok(key) => Ok(Some(key.to_string())),
            Err(E::Missing) => Ok(legacy.all()?.remove(id)),
            Err(E::Locked) => Err(
                "Secrets are locked. Unlock them in Settings → Secrets to use this provider's API key"
                    .into(),
            ),
            Err(E::NeedsReentry) => Err(
                "This provider's API key was stored under a different secrets key; enter it again in its settings"
                    .into(),
            ),
            Err(E::Unavailable(error)) => Err(format!("Secret storage is unavailable: {error}")),
        }
    }
    fn set(&self, legacy: &profiles::LegacyKeys, id: &str, key: &str) -> Result<(), String> {
        crate::secrets::set_service_credential(&self.0, &key_owner(id), key)
            .map_err(|(_, message)| message)?;
        legacy.forget(id)
    }
    fn remove(&self, legacy: &profiles::LegacyKeys, id: &str) -> Result<(), String> {
        crate::secrets::delete_service_credential(&self.0, &key_owner(id))
            .map_err(|(_, message)| message)?;
        legacy.forget(id)
    }
    fn configured(
        &self,
        legacy: &profiles::LegacyKeys,
    ) -> Result<std::collections::BTreeSet<String>, String> {
        let mut ids: std::collections::BTreeSet<String> =
            crate::secrets::service_credential_owners(&self.0, "provider:")
                .into_iter()
                .filter_map(|owner| owner.strip_prefix("provider:").map(str::to_owned))
                .collect();
        ids.extend(legacy.all()?.into_keys());
        Ok(ids)
    }
}
/// Moves API keys still in the plaintext file into the secrets. Runs whenever secrets
/// are readable (at startup, and on unlock); a key that cannot be stored stays in the
/// file and keeps working.
pub fn migrate_keys(app: &App) {
    if crate::secrets::is_locked() {
        return;
    }
    let moved = profiles::with_legacy_keys(|legacy| {
        let mut all = legacy.all()?;
        let before = all.len();
        all.retain(|id, key| {
            crate::secrets::set_service_credential(app, &key_owner(id), key).is_err()
        });
        if all.len() != before {
            legacy.save(&all)?;
        }
        Ok(before - all.len())
    });
    match moved {
        Ok(0) => {}
        Ok(moved) => tracing::info!("Moved {moved} model provider API keys into secrets"),
        Err(error) => {
            tracing::warn!("Could not move model provider API keys into secrets: {error}")
        }
    }
}
fn bad(message: impl Into<String>) -> (StatusCode, String) {
    fail(StatusCode::BAD_REQUEST, message)
}

fn validate_hosts(app: &App, request: &Value) -> Result<(), (StatusCode, String)> {
    let Some(ids) = request["profile"].get("hostIds") else {
        return Ok(());
    };
    let ids = ids
        .as_array()
        .ok_or_else(|| bad("Choose available hosts"))?;
    let catalog = app.catalog.lock().unwrap();
    for id in ids {
        let id = id.as_str().ok_or_else(|| bad("Invalid host ID"))?;
        if id != "local" && !catalog.data.hosts.iter().any(|h| h.id == id) {
            return Err(bad("Choose hosts registered in Agentworks"));
        }
    }
    Ok(())
}

pub async fn selected(
    _app: &App,
    host: &str,
    provider: &str,
    id: Option<&str>,
) -> Result<Option<Value>, (StatusCode, String)> {
    let Some(id) = id else {
        return Ok(None);
    };
    if !matches!(provider, "goose" | "opencode" | "harness") {
        return Err(bad(
            "Model provider profiles require Goose, OpenCode or the Agentworks harness",
        ));
    }
    profiles::authorize(id, host).map_err(bad)?;
    if provider == "opencode" && !is_endpoint_profile(id) {
        return Err(bad(
            "OpenCode can use OpenAI-compatible model providers only; subscription providers need Goose",
        ));
    }
    let all = profiles::dispatch(&json!({"operation":"list"})).map_err(bad)?;
    let profile = all["profiles"]
        .as_array()
        .unwrap()
        .iter()
        .find(|p| p["id"] == id)
        .cloned();
    // The harness reaches ChatGPT through the server's token and endpoints
    // directly; Claude Code sign-ins are Goose's.
    if provider == "harness"
        && profile.as_ref().is_some_and(|p| {
            !matches!(
                p["kind"].as_str(),
                Some("chatgpt_codex" | "openai-compatible")
            )
        })
    {
        return Err(bad(
            "The Agentworks harness can use ChatGPT and OpenAI-compatible model providers",
        ));
    }
    Ok(profile)
}

/// Whether a saved profile is an OpenAI-compatible endpoint, whose own `/models`
/// list defines the models Goose can use with it.
/// An endpoint model list as OpenCode names it (`agentworks/<model>`). IDs OpenCode
/// would expand as config references are dropped; its launch refuses them too.
pub fn as_opencode_models(mut models: Value) -> Value {
    use agentworks_runtime::model_providers::{opencode_model, opencode_safe};
    if let Some(options) = models["options"].as_array_mut() {
        options.retain(|o| o["value"].as_str().is_some_and(opencode_safe));
        for option in options {
            let id = opencode_model(option["value"].as_str().unwrap_or_default());
            option["value"] = json!(id);
        }
    }
    if let Some(current) = models["currentValue"].as_str() {
        models["currentValue"] = json!(opencode_model(current));
    }
    models
}

pub fn is_endpoint_profile(id: &str) -> bool {
    profiles::list_profiles().is_ok_and(|all| {
        all.iter()
            .any(|p| p.id == id && p.kind == "openai-compatible")
    })
}

/// Lists an OpenAI-compatible profile's models from the host that runs Goose,
/// without starting Goose. Goose's own inventory is a cache, refreshed only
/// when a session starts.
pub async fn endpoint_models(
    id: &str,
    host_id: &str,
    live: Option<&agentworks_runtime::remote::Live>,
) -> Result<Value, String> {
    let connection = profiles::connection(id, host_id)?;
    if connection.profile.kind != "openai-compatible" {
        return Err("Model listing is supported only for OpenAI-compatible providers".into());
    }
    let request = connection.test_request("models");
    let result = match live {
        Some(live) => live.model_providers(request).await?,
        None if host_id == "local" => profiles::execute(&request).await?,
        None => return Err("The remote host is not connected.".into()),
    };
    let options = result["options"]
        .as_array()
        .ok_or("Provider did not return a model list")?;
    Ok(json!({
        "configId":"model",
        "currentValue":connection.profile.default_model,
        "options":options
    }))
}

pub async fn update(
    State(app): State<App>,
    Query(query): Query<HostQuery>,
    Json(request): Json<Value>,
) -> ApiResult {
    let _workspace = app.workspace_lock.lock().await;
    let operation = request["operation"].as_str().unwrap_or("");
    if matches!(operation, "save" | "test" | "models") {
        validate_hosts(&app, &request)?;
    }
    if matches!(operation, "test" | "models") {
        let host = query.host_id.as_deref().unwrap_or("local");
        let connection = if request["profile"].is_object() {
            profiles::draft_connection(&request, host).map_err(bad)?
        } else {
            profiles::connection(
                request["id"]
                    .as_str()
                    .ok_or_else(|| bad("Select a provider"))?,
                host,
            )
            .map_err(bad)?
        };
        let private = connection.test_request(operation);
        let result = if host == "local" {
            profiles::execute(&private).await.map_err(bad)?
        } else {
            app.hosts
                .live(host)
                .ok_or_else(|| {
                    fail(
                        StatusCode::CONFLICT,
                        "Connect this host before testing its connection",
                    )
                })?
                .model_providers(private)
                .await
                .map_err(bad)?
        };
        return Ok(Json(result));
    }
    let id = if operation == "save" {
        request["profile"]["id"].as_str()
    } else {
        request["id"].as_str()
    };
    if let Some(id) = id {
        let used = app.sessions.lock().unwrap().values().any(|s| {
            let data = s.data.lock().unwrap();
            data.model_provider.as_deref() == Some(id)
                || data.goose_store_profile.as_deref() == Some(id)
        });
        if operation == "delete"
            && app
                .store
                .lock()
                .unwrap()
                .automations()
                .map_err(|_| bad("Could not read automations"))?
                .iter()
                .any(|d| d.model_provider.as_deref() == Some(id))
        {
            return Err(fail(
                StatusCode::CONFLICT,
                "This provider is used by automations. Choose another provider in those automations before deleting it",
            ));
        }
        if used && operation == "delete" {
            return Err(fail(
                StatusCode::CONFLICT,
                "This provider is used by saved sessions. Delete those sessions before deleting the provider",
            ));
        }
        if used && operation == "save" {
            let all = profiles::dispatch(&json!({"operation":"list"})).map_err(bad)?;
            let old = all["profiles"]
                .as_array()
                .unwrap()
                .iter()
                .find(|p| p["id"] == id)
                .ok_or_else(|| bad("Provider no longer exists"))?;
            let proposed = request["profile"]["baseUrl"]
                .as_str()
                .unwrap_or("")
                .trim()
                .trim_end_matches('/');
            if old["baseUrl"] != proposed
                || old["kind"].as_str().unwrap_or("openai-compatible")
                    != request["profile"]["kind"]
                        .as_str()
                        .unwrap_or("openai-compatible")
            {
                return Err(fail(
                    StatusCode::CONFLICT,
                    "Saved sessions use this endpoint. Add another provider to use a different URL",
                ));
            }
        }
    }
    if operation == "delete"
        && let Some(id) = id
    {
        crate::terminal::remove_provider_auth(id).await;
        crate::codex_oauth::remove(id).await;
    }
    Ok(Json(profiles::dispatch(&request).map_err(bad)?))
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct Rebind {
    model_provider: String,
    model: Option<String>,
}

/// A session that can never change provider: archived, imported, or with
/// its history or worktree gone.
fn fixed(data: &crate::SessionData) -> bool {
    data.lifecycle.archived
        || data.provider_history_deleted
        || data.provider_history_delete_pending
        || data.external
        || data.import_pending
        || data.worktree.as_ref().is_some_and(|w| w.removed.is_some())
}

/// Work a provider change would cut short or lose.
fn busy(data: &crate::SessionData) -> bool {
    data.turn_active
        || data.lifecycle.suspended
        || data.storage_error.is_some()
        || data.inbox_turn.is_some()
        || data.queued_prompt.is_some()
        || data.input_queue.has_pending()
        || data.continuation.limited
        || data.continuation.due_at.is_some()
        || data
            .async_tasks
            .tasks
            .iter()
            .any(|t| !agentworks_session::async_tasks::terminal(t["state"].as_str().unwrap_or("")))
}

const NOT_NOW: &str = "Change model provider only while idle or after failed provider startup, with no queued inputs, approvals, continuation, or asynchronous work";

fn rebindable(data: &crate::SessionData) -> Result<String, (StatusCode, String)> {
    if fixed(data) {
        return Err(fail(
            StatusCode::CONFLICT,
            "This session cannot change model provider",
        ));
    }
    let current = data.model_provider.clone().ok_or_else(|| bad("Host-environment provider transitions are not supported; choose an existing managed OpenAI-compatible session"))?;
    // A failed saved rebind must be repairable without first successfully
    // starting its unavailable model. Ordinary errors and suspensions stay blocked.
    let failed_binding = data.status == "error"
        && data.goose_override_session_provider
        && data.goose_binding_pending;
    if (data.status != "idle" && !failed_binding)
        || data.provider_session_id.is_none()
        || busy(data)
    {
        return Err(fail(StatusCode::CONFLICT, NOT_NOW));
    }
    Ok(current)
}

/// The Agentworks harness keeps its history apart from any model provider,
/// so it may change between the providers it supports, or host environment
/// keys, while idle or after a failed startup.
fn harness_rebindable(data: &crate::SessionData) -> Result<Option<String>, (StatusCode, String)> {
    if fixed(data) {
        return Err(fail(
            StatusCode::CONFLICT,
            "This session cannot change model provider",
        ));
    }
    if !matches!(data.status.as_str(), "idle" | "error") || busy(data) {
        return Err(fail(StatusCode::CONFLICT, NOT_NOW));
    }
    Ok(data.model_provider.clone())
}

fn valid_model(model: String) -> Result<String, (StatusCode, String)> {
    let model = model.trim().to_owned();
    if model.is_empty() || model.len() > 256 || model.chars().any(char::is_control) {
        return Err(bad(
            "Provide a model ID of 1–256 bytes without control characters",
        ));
    }
    Ok(model)
}

/// Stop the harness, save the new binding, and load the same session again.
async fn rebind_harness(
    app: &App,
    s: &std::sync::Arc<crate::Session>,
    request: Rebind,
) -> ApiResult {
    let current = harness_rebindable(&s.data.lock().unwrap())?;
    if !s.approvals.lock().unwrap().is_empty() {
        return Err(fail(
            StatusCode::CONFLICT,
            "Resolve approvals before changing model provider",
        ));
    }
    if s.host_id != "local" && app.hosts.live(&s.host_id).is_none() {
        return Err(fail(
            StatusCode::CONFLICT,
            "Connect this host before changing model provider",
        ));
    }
    let target = Some(request.model_provider.trim())
        .filter(|id| !id.is_empty())
        .map(str::to_owned);
    let model = match &target {
        Some(id) => {
            // Authorizes the profile for this host and reads its settings
            // before anything is stopped.
            let connection = profiles::connection(id, &s.host_id).map_err(bad)?;
            if !matches!(
                connection.profile.kind.as_str(),
                "chatgpt_codex" | "openai-compatible"
            ) {
                return Err(bad(
                    "The Agentworks harness can use ChatGPT and OpenAI-compatible model providers",
                ));
            }
            request.model.unwrap_or(connection.profile.default_model)
        }
        None => request
            .model
            .ok_or_else(|| bad("Name the model to use with this host's environment"))?,
    };
    let model = valid_model(model)?;
    crate::lifecycle::stop_worker(s).await;
    s.clear_approvals();
    s.status("suspended");
    {
        let mut data = s.data.lock().unwrap();
        let mut next = data.clone();
        next.model_provider = target.clone();
        // The model Agentworks selects once the harness lists the new provider's.
        next.models = json!({"configId":"model","currentValue":model,"options":[{"value":model,"name":model}]});
        s.store
            .lock()
            .unwrap()
            .save_state(&s.id, &next)
            .map_err(|_| {
                fail(
                    StatusCode::INSUFFICIENT_STORAGE,
                    "Could not save model provider binding; session remains stopped",
                )
            })?;
        *data = next;
    }
    s.emit(
        "model_provider",
        json!({"modelProvider":target,"previous":current,"model":model}),
    );
    s.emit("session_updated", s.meta());
    if let Err(error) = crate::resume_locked(app, s).await {
        s.emit("error", json!({"message":format!("Model provider binding saved, but restart failed: {}. Resume to retry the saved binding.", error.1)}));
        s.status("error");
        return Err(error);
    }
    Ok(Json(
        json!({"accepted":true,"modelProvider":target,"model":model}),
    ))
}

fn endpoint_transition(
    all: &[profiles::Profile],
    current: &str,
    target: &str,
) -> Result<(), (StatusCode, String)> {
    if target.trim().is_empty() {
        return Err(bad(
            "Host-environment provider transitions are not supported",
        ));
    }
    for id in [current, target] {
        let profile = all
            .iter()
            .find(|p| p.id == id)
            .ok_or_else(|| bad("Model provider profile no longer exists"))?;
        if profile.kind != "openai-compatible" {
            return Err(bad(
                "Only managed OpenAI-compatible provider transitions are supported; subscription transitions are not supported",
            ));
        }
    }
    Ok(())
}

/// Initially only managed endpoint -> managed endpoint is safe: subscription auth
/// and Goose's inner provider resume contracts are intentionally not migrated.
pub async fn rebind(
    State(app): State<App>,
    axum::extract::Path(id): axum::extract::Path<String>,
    Json(request): Json<Rebind>,
) -> ApiResult {
    let _run = app.run_lock.lock().await;
    let _workspace = app.workspace_lock.lock().await;
    crate::service_restart::allow_start(&app)?;
    let s = crate::session(&app, &id)?;
    crate::communication::not_slotted(&app, &s, "Changing model provider")?;
    if s.provider == "harness" {
        return rebind_harness(&app, &s, request).await;
    }
    if s.provider != "goose" {
        return Err(bad(
            "Changing model provider requires Goose or the Agentworks harness",
        ));
    }
    let current = rebindable(&s.data.lock().unwrap())?;
    if !s.approvals.lock().unwrap().is_empty() {
        return Err(fail(
            StatusCode::CONFLICT,
            "Resolve approvals before changing model provider",
        ));
    }
    if s.host_id != "local" {
        let live = app.hosts.live(&s.host_id).ok_or_else(|| {
            fail(
                StatusCode::CONFLICT,
                "Connect this host before changing model provider",
            )
        })?;
        if live.worker()["gooseSessionBinding"] != true {
            return Err(fail(
                StatusCode::CONFLICT,
                "Update this host's worker before changing Goose model provider; this worker cannot preserve the original history store",
            ));
        }
    }
    let all = profiles::list_profiles().map_err(bad)?;
    endpoint_transition(&all, &current, &request.model_provider)?;
    profiles::authorize(&current, &s.host_id).map_err(bad)?;
    // Reads keys before stopping anything; locked/unreadable credentials reject the request.
    let target = profiles::connection(&request.model_provider, &s.host_id).map_err(bad)?;
    if target.profile.kind != "openai-compatible" {
        return Err(bad(
            "Only managed OpenAI-compatible provider transitions are supported; subscription transitions are not supported",
        ));
    }
    let model = valid_model(request.model.unwrap_or(target.profile.default_model))?;
    crate::lifecycle::stop_worker(&s).await;
    s.clear_approvals();
    s.status("suspended");
    {
        let mut data = s.data.lock().unwrap();
        let mut next = data.clone();
        next.bind_goose_provider(request.model_provider.clone(), model.clone())
            .map_err(bad)?;
        // Persist desired binding atomically before starting a replacement process.
        // Failure after this point never rolls back or falls back to the old endpoint.
        s.store
            .lock()
            .unwrap()
            .save_state(&s.id, &next)
            .map_err(|_| {
                fail(
                    StatusCode::INSUFFICIENT_STORAGE,
                    "Could not save model provider binding; session remains stopped",
                )
            })?;
        *data = next;
    }
    s.emit(
        "model_provider",
        json!({"modelProvider":request.model_provider,"previous":current,"model":model}),
    );
    s.emit("session_updated", s.meta());
    if let Err(error) = crate::resume_locked(&app, &s).await {
        s.emit("error", json!({"message":format!("Model provider binding saved, but restart failed: {}. Resume to retry the saved binding.", error.1)}));
        s.status("error");
        return Err(error);
    }
    Ok(Json(
        json!({"accepted":true,"modelProvider":request.model_provider,"model":model}),
    ))
}

#[cfg(test)]
mod rebind_tests {
    use super::*;
    fn idle() -> crate::SessionData {
        serde_json::from_value(json!({"status":"idle","seq":0,"requests":[],"models":null,"available_commands":[],"turn_active":false,"model_provider":"original","provider_session_id":"native"})).unwrap()
    }
    #[test]
    fn opencode_model_lists_are_prefixed_and_drop_config_references() {
        let models = as_opencode_models(json!({"configId":"model","currentValue":"a",
            "options":[{"value":"a","name":"a"},{"value":"{file:/etc/passwd}","name":"x"}]}));
        assert_eq!(models["currentValue"], "agentworks/a");
        assert_eq!(
            models["options"],
            json!([{"value":"agentworks/a","name":"a"}])
        );
    }
    #[test]
    fn the_harness_changes_provider_while_idle_or_failed_with_or_without_one() {
        assert_eq!(
            harness_rebindable(&idle()).unwrap().as_deref(),
            Some("original")
        );
        let mut data = idle();
        data.model_provider = None;
        data.provider_session_id = None;
        data.status = "error".into();
        assert_eq!(harness_rebindable(&data).unwrap(), None);
        for status in ["starting", "running", "suspended", "closed"] {
            let mut data = idle();
            data.status = status.into();
            assert!(harness_rebindable(&data).is_err(), "{status}");
        }
        let reject: &[fn(&mut crate::SessionData)] = &[
            |d| d.turn_active = true,
            |d| d.lifecycle.archived = true,
            |d| d.lifecycle.suspended = true,
            |d| d.external = true,
        ];
        for change in reject {
            let mut data = idle();
            change(&mut data);
            assert!(harness_rebindable(&data).is_err());
        }
    }

    #[test]
    fn rebinding_requires_an_existing_managed_idle_session_without_work() {
        assert_eq!(rebindable(&idle()).unwrap(), "original");
        let mut data = idle();
        data.model_provider = None;
        assert!(
            rebindable(&data)
                .unwrap_err()
                .1
                .contains("Host-environment")
        );
        for status in [
            "starting",
            "resuming",
            "running",
            "waiting",
            "configuring",
            "cancelling",
            "suspended",
            "error",
            "closed",
        ] {
            let mut data = idle();
            data.status = status.into();
            assert!(rebindable(&data).is_err(), "{status}");
        }
        let reject: &[fn(&mut crate::SessionData)] = &[
            |d| d.turn_active = true,
            |d| d.lifecycle.archived = true,
            |d| d.lifecycle.suspended = true,
            |d| d.provider_history_deleted = true,
            |d| d.provider_history_delete_pending = true,
            |d| d.external = true,
            |d| d.import_pending = true,
            |d| d.provider_session_id = None,
            |d| d.storage_error = Some("disk failed".into()),
            |d| d.queued_prompt = Some("queued".into()),
            |d| {
                d.input_queue.enqueue("request", "queued", 0).unwrap();
            },
            |d| d.continuation.limited = true,
            |d| d.continuation.due_at = Some(123),
            |d| d.async_tasks.tasks.push(json!({"state":"running"})),
            |d| d.async_tasks.tasks.push(json!({"state":"unknown"})),
        ];
        for change in reject {
            for failed_binding in [false, true] {
                let mut data = idle();
                if failed_binding {
                    data.status = "error".into();
                    data.goose_override_session_provider = true;
                    data.goose_binding_pending = true;
                }
                change(&mut data);
                assert!(rebindable(&data).is_err());
            }
        }
        let mut data = idle();
        data.async_tasks.tasks.push(json!({"state":"completed"}));
        assert!(rebindable(&data).is_ok());
    }
    #[test]
    fn failed_saved_binding_can_be_repaired_without_moving_history() {
        let mut data = idle();
        data.bind_goose_provider("failed-target".into(), "unavailable-model".into())
            .unwrap();
        data.status = "error".into();
        assert_eq!(rebindable(&data).unwrap(), "failed-target");
        data.bind_goose_provider("working-target".into(), "available-model".into())
            .unwrap();
        assert_eq!(data.goose_store_profile.as_deref(), Some("original"));
        assert_eq!(data.goose_binding_model.as_deref(), Some("available-model"));
        assert_eq!(data.provider_session_id.as_deref(), Some("native"));
        // The pending marker survives a service restart after failed startup.
        let mut data: crate::SessionData =
            serde_json::from_value(serde_json::to_value(data).unwrap()).unwrap();
        assert!(data.goose_binding_pending);
        assert!(rebindable(&data).is_ok());
        // Once verified startup reached ready, a later runtime crash must not
        // permit sending potentially pending native tool state to a new endpoint.
        data.goose_binding_pending = false;
        assert!(data.goose_override_session_provider);
        assert!(rebindable(&data).is_err());
        data.goose_binding_pending = true;
        data.status = "suspended".into();
        assert!(rebindable(&data).is_err());
        data.status = "error".into();
        data.goose_override_session_provider = false;
        assert!(rebindable(&data).is_err());
    }

    #[test]
    fn scope_rejects_subscription_and_host_environment_in_either_direction() {
        let profile = |id: &str, kind: &str| profiles::Profile {
            id: id.into(),
            name: id.into(),
            base_url: "https://example.invalid/v1".into(),
            kind: kind.into(),
            default_model: "model".into(),
            host_ids: vec!["local".into()],
        };
        let all = vec![
            profile("one", "openai-compatible"),
            profile("two", "openai-compatible"),
            profile("codex", "chatgpt_codex"),
            profile("claude", "claude-code"),
        ];
        assert!(endpoint_transition(&all, "one", "two").is_ok());
        for id in ["codex", "claude"] {
            assert!(
                endpoint_transition(&all, "one", id)
                    .unwrap_err()
                    .1
                    .contains("subscription")
            );
            assert!(
                endpoint_transition(&all, id, "one")
                    .unwrap_err()
                    .1
                    .contains("subscription")
            );
        }
        assert!(
            endpoint_transition(&all, "one", "")
                .unwrap_err()
                .1
                .contains("Host-environment")
        );
        assert!(endpoint_transition(&all, "one", "missing").is_err());
    }

    #[test]
    fn provider_request_cannot_silently_request_host_environment_or_extra_fields() {
        for value in [
            json!({"modelProvider":null}),
            json!({}),
            json!({"modelProvider":"p","fallback":true}),
        ] {
            assert!(serde_json::from_value::<Rebind>(value).is_err());
        }
        let request: Rebind =
            serde_json::from_value(json!({"modelProvider":"p","model":"m"})).unwrap();
        assert_eq!(request.model.as_deref(), Some("m"));
    }
}
