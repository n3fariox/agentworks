//! Persisted session payload. Serde defaults and field names are kept compatible with existing databases.
use crate::{
    continuation,
    lifecycle::Metadata,
    lineage::Lineage,
    origins::{AutomationOrigin, ControlOrigin, InboxTurn},
    permissions::{AntigravityDefault, ClaudeDefault, CodexDefault},
    queue, timeouts,
};
use agentworks_workspace::cleanup::Owned;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::{HashSet, VecDeque};
#[derive(Clone, Serialize, Deserialize)]
pub struct SessionData {
    /// Script-owned badge state: source -> {hash, badges}. Not transcript events.
    #[serde(default, skip_serializing_if = "std::collections::HashMap::is_empty")]
    pub script_badges: std::collections::HashMap<String, Value>,
    #[serde(default)]
    pub badge_revision: u64,
    pub status: String,
    #[serde(default)]
    pub inbox_turn: Option<InboxTurn>,
    #[serde(default)]
    pub lifecycle: Metadata,
    pub seq: u64,
    #[serde(skip)]
    pub events: VecDeque<Value>,
    #[serde(skip)]
    pub live_notices: Vec<Value>,
    #[serde(skip)]
    pub bytes: usize,
    /// No harness is attached, so `events` stays empty and reads go to the store.
    #[serde(skip)]
    pub parked: bool,
    pub requests: HashSet<String>,
    /// Most recent submitted prompt survives the bounded in-memory event window.
    #[serde(default)]
    pub last_prompt: Option<Value>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model_provider: Option<String>,
    /// Original managed Goose history store; never changes after a rebind.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub goose_store_profile: Option<String>,
    /// Desired native binding must be reapplied on every launch.
    #[serde(default)]
    pub goose_override_session_provider: bool,
    /// A newly requested binding has not yet completed verified startup. This
    /// alone distinguishes repairable startup failure from a later runtime error.
    #[serde(default)]
    pub goose_binding_pending: bool,
    /// Desired model is separate from startup inventory responses, which may fail.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub goose_binding_model: Option<String>,
    pub models: Value,
    #[serde(default)]
    pub permission_modes: Value,
    #[serde(default)]
    pub session_config: Value,
    #[serde(default)]
    pub agent_capabilities: Value,
    /// Most recently negotiated ACP version; unknown until initialization succeeds.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub acp_protocol_version: Option<u16>,
    #[serde(default)]
    pub async_tasks: crate::async_tasks::State,
    #[serde(default)]
    pub provider_history_deleted: bool,
    #[serde(default)]
    pub provider_history_delete_pending: bool,
    // Captured at creation, never inferred for restored/imported sessions.
    // A native session ID prevents this default from overriding reconnect state.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub initial_claude_permission_mode: Option<ClaudeDefault>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub initial_codex_permission_mode: Option<CodexDefault>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub initial_antigravity_permission_mode: Option<AntigravityDefault>,
    pub available_commands: Value,
    pub turn_active: bool,
    pub project_id: Option<String>,
    pub provider_session_id: Option<String>,
    #[serde(default)]
    pub external: bool,
    #[serde(default)]
    pub import_pending: bool,
    #[serde(default)]
    pub opencode_host: bool,
    #[serde(default)]
    pub automation: Option<AutomationOrigin>,
    #[serde(default)]
    pub queued_prompt: Option<String>,
    #[serde(default)]
    pub control_origin: Option<ControlOrigin>,
    #[serde(skip)]
    pub storage_error: Option<String>,
    #[serde(default)]
    pub continuation: continuation::State,
    /// L-07 per-session override; None uses the saved default at turn launch.
    #[serde(default)]
    pub timeouts: Option<timeouts::Policy>,
    /// L-05 explicit human queued inputs (distinct from `queued_prompt`).
    #[serde(default)]
    pub input_queue: queue::Queue,
    /// L-08 fork lineage; empty for a session that was not forked.
    #[serde(default)]
    pub lineage: Lineage,
    /// L-08 fork context held until the first prompt hands it to the harness.
    #[serde(default)]
    pub carried_context: Option<String>,
    /// 1:1 pairing between a parent session and its child sidekick sharing one directory.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pair: Option<Pair>,
    /// ACP `additionalDirectories`: extra workspace roots, re-sent on every open request.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub additional_directories: Vec<std::path::PathBuf>,
    /// ACP `promptCapabilities` advertised at the last initialization.
    #[serde(default)]
    pub prompt_capabilities: Value,
    /// C-04b; present only when Agentworks created this session's worktree.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub worktree: Option<Owned>,
    /// Role instructions captured at creation. Re-sent as the ACP system prompt
    /// on every new/load/resume/fork, because harnesses do not persist it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub role: Option<RoleSnapshot>,
    /// Session router decision recorded at creation, if the session was routed.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub routing: Option<RoutingDecision>,
    /// The running turn is a native `/rename`; its reported title is adopted.
    #[serde(skip)]
    pub native_rename: bool,
    /// The startup step in progress, shown until the session is ready.
    #[serde(skip)]
    pub startup: Option<String>,
}

/// 1:1 pairing between a parent session and a child session sharing its directory.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Pair {
    pub partner_id: String,
    pub role: PairRole,
}

/// Side of a 1:1 session pair.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum PairRole {
    Parent,
    Child,
}

/// Recorded decision from the session router at creation time.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RoutingDecision {
    pub mode: String,
    pub approach: String,
    pub provider: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model_provider: Option<String>,
    #[serde(default)]
    pub fallback: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
}

/// The resolved text of a role at the time a session was created. Later edits
/// to the library do not change it.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RoleSnapshot {
    pub id: String,
    pub name: String,
    pub hash: String,
    pub instructions: String,
}

impl SessionData {
    /// Commit a desired managed Goose binding while preserving the first store.
    /// Callers validate endpoint kinds, host access and idle state before saving.
    pub fn bind_goose_provider(
        &mut self,
        target: String,
        model: String,
    ) -> Result<(), &'static str> {
        let original = self
            .model_provider
            .clone()
            .ok_or("No managed provider binding")?;
        self.goose_store_profile.get_or_insert(original);
        self.goose_override_session_provider = true;
        self.goose_binding_pending = true;
        self.goose_binding_model = Some(model.clone());
        self.model_provider = Some(target);
        self.models = serde_json::json!({"configId":"model","currentValue":model,"options":[{"value":model,"name":model}]});
        Ok(())
    }

    /// Startup inventory is not authority for the desired model: initialization
    /// can fail after publishing a stale or empty model list.
    pub fn observe_goose_model(&mut self, models: &Value) {
        if self.goose_override_session_provider
            && !matches!(self.status.as_str(), "starting" | "resuming")
            && let Some(model) = models["currentValue"].as_str().filter(|m| !m.is_empty())
        {
            self.goose_binding_model = Some(model.to_owned());
        }
    }
}

#[cfg(test)]
mod binding_tests {
    use super::*;
    use serde_json::json;

    fn legacy() -> SessionData {
        serde_json::from_value(json!({"status":"idle","seq":0,"requests":[],"models":{"currentValue":"old-model"},"available_commands":[],"turn_active":false,"model_provider":"original","provider_session_id":"native-history"})).unwrap()
    }

    #[test]
    fn binding_survives_save_and_rebind_without_moving_native_history() {
        let mut data = legacy();
        assert!(data.goose_store_profile.is_none());
        assert!(!data.goose_override_session_provider);
        assert!(!data.goose_binding_pending);
        data.bind_goose_provider("second".into(), "second-model".into())
            .unwrap();
        let saved = serde_json::to_value(&data).unwrap();
        let mut restored: SessionData = serde_json::from_value(saved).unwrap();
        assert_eq!(restored.goose_store_profile.as_deref(), Some("original"));
        assert_eq!(
            restored.goose_binding_model.as_deref(),
            Some("second-model")
        );
        assert!(restored.goose_override_session_provider);
        assert!(restored.goose_binding_pending);
        restored
            .bind_goose_provider("third".into(), "third-model".into())
            .unwrap();
        assert_eq!(restored.goose_store_profile.as_deref(), Some("original"));
        assert_eq!(
            restored.provider_session_id.as_deref(),
            Some("native-history")
        );
        assert_eq!(restored.models["currentValue"], "third-model");
        restored.model_provider = None;
        assert!(
            restored
                .bind_goose_provider("target".into(), "m".into())
                .is_err()
        );
    }

    #[test]
    fn startup_failure_cannot_replace_desired_model_but_model_changes_do() {
        let mut data = legacy();
        data.bind_goose_provider("target".into(), "desired".into())
            .unwrap();
        for status in ["starting", "resuming"] {
            data.status = status.into();
            data.observe_goose_model(&json!({"currentValue":"stale-default"}));
            assert_eq!(data.goose_binding_model.as_deref(), Some("desired"));
        }
        data.status = "configuring".into();
        data.observe_goose_model(&json!({"currentValue":"new-choice"}));
        assert_eq!(data.goose_binding_model.as_deref(), Some("new-choice"));
        data.observe_goose_model(&Value::Null);
        assert_eq!(data.goose_binding_model.as_deref(), Some("new-choice"));
        let restored: SessionData =
            serde_json::from_value(serde_json::to_value(&data).unwrap()).unwrap();
        assert_eq!(restored.goose_binding_model.as_deref(), Some("new-choice"));
    }

    #[test]
    fn pair_metadata_defaults_empty_and_round_trips() {
        let mut data = legacy();
        assert!(data.pair.is_none());
        data.pair = Some(Pair {
            partner_id: "child-1".into(),
            role: PairRole::Parent,
        });
        let saved = serde_json::to_value(&data).unwrap();
        assert_eq!(saved["pair"]["partnerId"], "child-1");
        assert_eq!(saved["pair"]["role"], "parent");
        let restored: SessionData = serde_json::from_value(saved).unwrap();
        assert_eq!(restored.pair, data.pair);
    }
}
