//! Explicit per-session permission-mode selection through the harness config API.
use crate::{ApiResult, App, fail, session};
use axum::{
    Json,
    extract::{Path, State},
    http::StatusCode,
};
use serde::Deserialize;
use serde_json::{Value, json};

pub use agentworks_session::permissions::{AntigravityDefault, ClaudeDefault, CodexDefault};

pub fn initial_antigravity_default(
    provider: &str,
    external: bool,
    setting: Option<AntigravityDefault>,
) -> Option<AntigravityDefault> {
    (provider == "antigravity" && !external).then(|| setting.unwrap_or_default())
}
/// Name of the MCP bridge server Agentworks attaches to every session
/// (`crate::mcp::configuration`), and the eager tool-name prefix `agy acp`
/// assigns when tools are registered directly.
const AGENTWORKS_MCP_SERVER: &str = "agentworks";
const ANTIGRAVITY_OWN_TOOL_PREFIX: &str = "mcp_agentworks_";

fn is_antigravity_own_mcp_call(tool_call: &Value) -> bool {
    let Some(name) = tool_call["name"].as_str() else {
        return false;
    };
    if name.starts_with(ANTIGRAVITY_OWN_TOOL_PREFIX) {
        return true;
    }
    // `agy acp` 1.5.26+ loads client-configured MCP servers lazily through
    // `call_mcp_tool` (and `list_resources` / `read_resource`), passing the
    // server name in `rawInput.ServerName`.
    matches!(name, "call_mcp_tool" | "list_resources" | "read_resource")
        && tool_call["rawInput"]["ServerName"].as_str() == Some(AGENTWORKS_MCP_SERVER)
}

/// Option that approves an Antigravity permission request for one of Agentworks'
/// own MCP tools. agy's Auto-mode safety monitor asks before every MCP tool call
/// and `agy acp` ignores `permissions.allow` in settings.json, so the client
/// answers these itself. The tools are already limited by the session's grants.
pub fn own_tool_approval(provider: &str, request: &Value) -> Option<String> {
    if provider != "antigravity" {
        return None;
    }
    if !is_antigravity_own_mcp_call(&request["toolCall"]) {
        return None;
    }
    let options = request["options"].as_array()?;
    ["allow_always", "allow_once"].iter().find_map(|kind| {
        options
            .iter()
            .find(|o| o["kind"] == *kind)
            .and_then(|o| o["optionId"].as_str())
            .map(str::to_owned)
    })
}
pub fn initial_codex_default(
    provider: &str,
    external: bool,
    setting: Option<CodexDefault>,
) -> Option<CodexDefault> {
    (agentworks_runtime::provider::cli_provider(provider) == "codex" && !external)
        .then(|| setting.unwrap_or_default())
}

pub fn initial_claude_default(
    provider: &str,
    external: bool,
    setting: Option<ClaudeDefault>,
) -> Option<ClaudeDefault> {
    (agentworks_runtime::provider::cli_provider(provider) == "claude" && !external)
        .then(|| setting.unwrap_or_default())
}

/// Runs only for a new native session. Await adapter confirmation before
/// publishing readiness or allowing the queued initial prompt to start.
pub async fn apply_initial<F, Fut>(
    mut config: Value,
    provider: &str,
    mode: &str,
    select: F,
) -> Result<Value, agent_client_protocol::Error>
where
    F: FnOnce(String, String) -> Fut,
    Fut: std::future::Future<Output = Result<Value, agent_client_protocol::Error>>,
{
    if !config["options"]
        .as_array()
        .is_some_and(|items| items.iter().any(|o| o["value"] == mode))
    {
        if config.is_null() {
            config = json!({});
        }
        config["defaultFallback"] = json!(format!(
            "{provider} default '{mode}' is not advertised by this adapter. Using the adapter's current permission mode; choose an available mode in Session options."
        ));
        return Ok(config);
    }
    let selected = select(
        config["configId"].as_str().unwrap().to_owned(),
        mode.to_owned(),
    )
    .await?;
    let confirmed = parse(&selected)
        .filter(|value| value["currentValue"] == mode)
        .ok_or_else(|| {
            agent_client_protocol::Error::internal_error().data(format!(
                "Harness did not confirm the {provider} default permission mode; no prompt was sent"
            ))
        })?;
    Ok(confirmed)
}

pub fn parse(config: &Value) -> Option<Value> {
    if !config["configOptions"].as_array().is_some_and(|options| {
        options
            .iter()
            .any(|o| o["category"] == "mode" || o["id"] == "mode")
    }) {
        let modes = &config["modes"];
        let current = modes["currentModeId"].as_str()?;
        let options: Vec<Value> = modes["availableModes"].as_array()?.iter().filter_map(|o| {
            Some(json!({"value":o["id"].as_str()?,"name":o["name"],"description":o["description"]}))
        }).collect();
        return options
            .iter()
            .any(|o| o["value"] == current)
            .then(|| json!({"configId":"mode","currentValue":current,"options":options}));
    }
    let option = config["configOptions"]
        .as_array()?
        .iter()
        .find(|o| o["category"] == "mode" || o["id"] == "mode")?;
    let id = option["id"].as_str()?;
    let current = option["currentValue"].as_str()?;
    let options = crate::session_config::choices(option);
    if !options.iter().any(|o| o["value"] == current) {
        return None;
    }
    Some(json!({"configId":id,"currentValue":current,"options":options}))
}

pub async fn get(State(app): State<App>, Path(id): Path<String>) -> ApiResult {
    let s = session(&app, &id)?;
    let config = s.data.lock().unwrap().permission_modes.clone();
    Ok(Json(config))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Choice {
    mode: String,
}

pub async fn set(
    State(app): State<App>,
    Path(id): Path<String>,
    Json(req): Json<Choice>,
) -> ApiResult {
    let _run = app.run_lock.lock().await;
    crate::service_restart::allow_start(&app)?;
    let s = session(&app, &id)?;
    {
        let mut data = s.data.lock().unwrap();
        if data.status != "idle" {
            return Err(fail(
                StatusCode::CONFLICT,
                "Choose a permission mode while the session is idle",
            ));
        }
        if !data.permission_modes["options"]
            .as_array()
            .is_some_and(|options| options.iter().any(|o| o["value"] == req.mode))
        {
            return Err(fail(
                StatusCode::BAD_REQUEST,
                "Choose one of this session's advertised permission modes",
            ));
        }
        data.status = "configuring".into();
    }
    s.emit("status", json!({"status":"configuring"}));
    if let Err(error) = s.send_command(crate::session_runtime::Command::PermissionMode(req.mode)) {
        s.status("error");
        return Err(error);
    }
    Ok(Json(json!({"accepted":true})))
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn antigravity_own_tools_are_approved_without_asking() {
        let request = |name: &str| json!({"sessionId":"s","toolCall":{"toolCallId":"c","kind":"other","name":name,"title":format!("Run {name}")},"options":[{"optionId":"allow","name":"Allow","kind":"allow_once"},{"optionId":"deny","name":"Deny","kind":"reject_once"}]});
        let lazy_request = |name: &str, server: &str| {
            json!({
                "sessionId": "s",
                "toolCall": {
                    "toolCallId": "c",
                    "kind": "execute",
                    "name": name,
                    "title": "MCP Tool send_message",
                    "status": "pending",
                    "rawInput": {"ServerName": server, "ToolName": "send_message", "Arguments": {}}
                },
                "options": [
                    {"optionId": "allow", "name": "Allow", "kind": "allow_once"},
                    {"optionId": "deny", "name": "Deny", "kind": "reject_once"}
                ]
            })
        };
        assert_eq!(
            own_tool_approval("antigravity", &request("mcp_agentworks_send_message")),
            Some("allow".into())
        );
        for tool in ["call_mcp_tool", "list_resources", "read_resource"] {
            let wire: agent_client_protocol::schema::v1::RequestPermissionRequest =
                serde_json::from_value(lazy_request(tool, "agentworks")).unwrap();
            let roundtrip = serde_json::to_value(&wire).unwrap();
            assert_eq!(
                own_tool_approval("antigravity", &roundtrip),
                Some("allow".into()),
                "{tool}"
            );
            assert_eq!(
                own_tool_approval("antigravity", &lazy_request(tool, "chrome-devtools")),
                None,
                "{tool} other server"
            );
        }
        // Other servers, built-in tools and other harnesses still ask.
        for name in [
            "mcp_chrome-devtools_click",
            "run_command",
            "mcp_agentworksx",
            "call_mcp_tool",
        ] {
            assert_eq!(
                own_tool_approval("antigravity", &request(name)),
                None,
                "{name}"
            );
        }
        assert_eq!(
            own_tool_approval("claude", &request("mcp_agentworks_send_message")),
            None
        );
        assert_eq!(
            own_tool_approval("claude", &lazy_request("call_mcp_tool", "agentworks")),
            None
        );
        // No allow option offered: leave it to the person.
        let mut deny_only = request("mcp_agentworks_read_inbox");
        deny_only["options"] = json!([{"optionId":"deny","kind":"reject_once"}]);
        assert_eq!(own_tool_approval("antigravity", &deny_only), None);
    }
    fn advertised(current: &str) -> Value {
        json!({"configOptions":[{"id":"mode","category":"mode","currentValue":current,"options":[{"value":"default"},{"value":"auto"},{"value":"plan"}]}]})
    }

    fn codex_advertised(current: &str) -> Value {
        json!({"configOptions":[{"id":"mode","category":"mode","currentValue":current,"options":[{"value":"read-only"},{"value":"workspace-write"},{"value":"agent"},{"value":"agent-full-access"}]}]})
    }

    #[test]
    fn codex_default_is_captured_only_at_native_creation() {
        assert_eq!(
            initial_codex_default("codex", false, None),
            Some(CodexDefault::FullAccess)
        );
        assert_eq!(
            initial_codex_default("codex", false, Some(CodexDefault::ReadOnly)),
            Some(CodexDefault::ReadOnly)
        );
        for provider in ["claude", "opencode", "demo"] {
            assert_eq!(initial_codex_default(provider, false, None), None);
        }
        assert_eq!(
            initial_codex_default("codex-rust", false, Some(CodexDefault::Agent)),
            Some(CodexDefault::Agent)
        );
        assert_eq!(initial_codex_default("codex", true, None), None);
        assert_eq!(initial_codex_default("codex-rust", true, None), None);
        let state: crate::SessionData = serde_json::from_value(json!({"status":"suspended","seq":0,"requests":[],"models":null,"available_commands":[],"turn_active":false,"project_id":null,"provider_session_id":"native-saved","permission_modes":{"currentValue":"read-only"}})).unwrap();
        assert!(state.initial_codex_permission_mode.is_none());
        assert_eq!(state.permission_modes["currentValue"], "read-only");
    }

    #[tokio::test]
    async fn codex_defaults_use_acp_ids_and_require_confirmation() {
        for mode in [
            CodexDefault::FullAccess,
            CodexDefault::ReadOnly,
            CodexDefault::WorkspaceWrite,
            CodexDefault::Agent,
        ] {
            let result = apply_initial(
                parse(&codex_advertised("agent")).unwrap(),
                "Codex",
                mode.id(),
                |id, requested| async move {
                    assert_eq!(id, "mode");
                    assert_eq!(requested, mode.id());
                    Ok(codex_advertised(&requested))
                },
            )
            .await
            .unwrap();
            assert_eq!(result["currentValue"], mode.id());
        }
        assert!(
            apply_initial(
                parse(&codex_advertised("agent")).unwrap(),
                "Codex",
                CodexDefault::FullAccess.id(),
                |_, _| async { Ok(codex_advertised("agent")) }
            )
            .await
            .is_err()
        );
        for config in [parse(&advertised("default")).unwrap(), Value::Null] {
            let fallback = apply_initial(
                config.clone(),
                "Codex",
                CodexDefault::FullAccess.id(),
                |_, _| async {
                    panic!("must not request unadvertised full access");
                    #[allow(unreachable_code)]
                    Ok(Value::Null)
                },
            )
            .await
            .unwrap();
            assert_eq!(fallback["currentValue"], config["currentValue"]);
            assert!(
                fallback["defaultFallback"]
                    .as_str()
                    .unwrap()
                    .contains("Codex default 'agent-full-access' is not advertised")
            );
        }
    }

    #[tokio::test]
    async fn antigravity_defaults_to_auto_for_new_native_sessions() {
        assert_eq!(
            initial_antigravity_default("antigravity", false, None),
            Some(AntigravityDefault::Auto)
        );
        assert_eq!(
            initial_antigravity_default("antigravity", false, Some(AntigravityDefault::Plan)),
            Some(AntigravityDefault::Plan)
        );
        assert_eq!(initial_antigravity_default("antigravity", true, None), None);
        for provider in ["claude", "codex", "opencode", "demo"] {
            assert_eq!(initial_antigravity_default(provider, false, None), None);
        }
        // Mode IDs as advertised by `agy acp` session/new.
        let advertised = |current: &str| json!({"modes":{"currentModeId":current,"availableModes":[{"id":"default"},{"id":"accept-edits"},{"id":"auto"},{"id":"plan"}]}});
        for mode in [
            AntigravityDefault::Auto,
            AntigravityDefault::Default,
            AntigravityDefault::AcceptEdits,
            AntigravityDefault::Plan,
        ] {
            let result = apply_initial(
                parse(&advertised("default")).unwrap(),
                "Antigravity",
                mode.id(),
                |_, requested| async move { Ok(advertised(&requested)) },
            )
            .await
            .unwrap();
            assert_eq!(result["currentValue"], mode.id());
        }
    }

    #[test]
    fn defaults_are_only_captured_for_new_claude_sessions() {
        assert_eq!(
            initial_claude_default("claude", false, None),
            Some(ClaudeDefault::Auto)
        );
        assert_eq!(
            initial_claude_default("claude", false, Some(ClaudeDefault::Plan)),
            Some(ClaudeDefault::Plan)
        );
        for provider in ["codex", "opencode", "demo"] {
            assert_eq!(
                initial_claude_default(provider, false, Some(ClaudeDefault::Auto)),
                None
            );
        }
        assert_eq!(
            initial_claude_default("claude-rust", false, Some(ClaudeDefault::Plan)),
            Some(ClaudeDefault::Plan)
        );
        assert_eq!(
            initial_claude_default("claude", true, Some(ClaudeDefault::Auto)),
            None
        );
        // Existing saved state without this field never acquires today's default.
        let state: crate::SessionData = serde_json::from_value(json!({"status":"suspended","seq":0,"requests":[],"models":null,"available_commands":[],"turn_active":false,"project_id":null,"provider_session_id":"native-saved"})).unwrap();
        assert!(state.initial_claude_permission_mode.is_none());
    }

    #[tokio::test]
    async fn new_claude_waits_for_auto_acceptance_before_initial_prompt() {
        let (request_tx, request_rx) = tokio::sync::oneshot::channel();
        let (accept_tx, accept_rx) = tokio::sync::oneshot::channel();
        let (prompt_tx, mut prompt_rx) = tokio::sync::oneshot::channel();
        let initialization = tokio::spawn(async move {
            let config = apply_initial(
                parse(&advertised("default")).unwrap(),
                "Claude",
                ClaudeDefault::Auto.id(),
                |id, mode| async move {
                    request_tx.send((id, mode)).unwrap();
                    Ok(accept_rx.await.unwrap())
                },
            )
            .await?;
            prompt_tx.send(config["currentValue"].clone()).unwrap();
            Ok::<_, agent_client_protocol::Error>(())
        });
        assert_eq!(request_rx.await.unwrap(), ("mode".into(), "auto".into()));
        assert!(matches!(
            prompt_rx.try_recv(),
            Err(tokio::sync::oneshot::error::TryRecvError::Empty)
        ));
        accept_tx.send(advertised("auto")).unwrap();
        initialization.await.unwrap().unwrap();
        assert_eq!(prompt_rx.await.unwrap(), "auto");
    }

    #[tokio::test]
    async fn unsupported_default_keeps_adapter_mode_without_selection() {
        for config in [parse(&advertised("default")).unwrap(), Value::Null] {
            let result = apply_initial(
                config.clone(),
                "Claude",
                ClaudeDefault::AcceptEdits.id(),
                |_, _| async {
                    panic!("unsupported mode must never be requested");
                    #[allow(unreachable_code)]
                    Ok(Value::Null)
                },
            )
            .await
            .unwrap();
            assert_eq!(result["currentValue"], config["currentValue"]);
            assert!(
                result["defaultFallback"]
                    .as_str()
                    .unwrap()
                    .contains("not advertised")
            );
        }
    }

    #[tokio::test]
    async fn rejected_or_unconfirmed_mode_stops_initialization() {
        let config = parse(&advertised("default")).unwrap();
        assert!(
            apply_initial(
                config.clone(),
                "Claude",
                ClaudeDefault::Auto.id(),
                |_, _| async { Err(agent_client_protocol::Error::invalid_params()) }
            )
            .await
            .is_err()
        );
        for response in [advertised("default"), json!({})] {
            assert!(
                apply_initial(
                    config.clone(),
                    "Claude",
                    ClaudeDefault::Auto.id(),
                    |_, _| async { Ok(response) }
                )
                .await
                .is_err()
            );
        }
    }

    #[test]
    fn keeps_advertised_modes_and_actual_fallback() {
        let config = json!({"configOptions":[{"id":"model","category":"model","currentValue":"x","options":[{"value":"x"}]},{"id":"mode","category":"mode","currentValue":"acceptEdits","options":[{"value":"default"},{"value":"auto"},{"value":"acceptEdits"}]}]});
        let parsed = parse(&config).unwrap();
        assert_eq!(parsed["currentValue"], "acceptEdits");
        assert_eq!(parsed["options"].as_array().unwrap().len(), 3);
        assert!(parse(&json!({"configOptions":[{"id":"mode","currentValue":"invented","options":[{"value":"auto"}]}]})).is_none());
        assert!(parse(&json!({"configOptions":[]})).is_none());
    }
}
