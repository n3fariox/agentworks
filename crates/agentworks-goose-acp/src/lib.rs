//! ACP compatibility for the pinned Goose runtime.
//! Goose owns execution and storage. We adapt ACP system prompts and exact forks
//! to its public session APIs, retaining all other requests and notifications.
use agent_client_protocol::{
    Agent, ByteStreams, Client, ConnectionTo, Error, Stdio, UntypedMessage,
};
use goose::{
    acp::{
        server::AcpBuiltinSelection,
        server_factory::{AcpServer, AcpServerFactoryConfig},
    },
    agents::GoosePlatform,
    config::paths::Paths,
    conversation::{Conversation, message::MessageContent},
    session::SessionManager,
};
use serde_json::{Value, json};
use std::{
    collections::HashSet,
    ffi::OsStr,
    sync::{Arc, OnceLock},
};
use tokio_util::compat::{TokioAsyncReadCompatExt, TokioAsyncWriteCompatExt};

mod jobs;
mod subagents;
mod usage;

type Result<T> = std::result::Result<T, Error>;
const PROMPT_KEY: &str = "agentworks.acp.systemPrompt";
fn failure(e: impl ToString) -> Error {
    Error::internal_error().data(e.to_string())
}
fn invalid(e: &str) -> Error {
    Error::invalid_params().data(e.to_owned())
}
fn message(method: &str, params: Value) -> UntypedMessage {
    UntypedMessage {
        method: method.into(),
        params,
    }
}
fn field<'a>(p: &'a Value, key: &str) -> Result<&'a str> {
    p[key]
        .as_str()
        .ok_or_else(|| invalid(&format!("Missing {key}")))
}

// Accept append only: the capability must never promise replacement semantics
// while retaining Goose's own base prompt. Missing/empty clears our prior entry.
fn system_prompt(p: &Value) -> Result<Option<String>> {
    let Some(prompt) = p.get("systemPrompt") else {
        return Ok(None);
    };
    if prompt["mode"] != "append" {
        return Err(invalid("Goose supports append system prompts only"));
    }
    let blocks = prompt["content"]
        .as_array()
        .ok_or_else(|| invalid("Invalid system prompt content"))?;
    let mut text = Vec::new();
    for block in blocks {
        if block["type"] != "text" {
            return Err(invalid("Goose system prompts accept text content only"));
        }
        text.push(field(block, "text")?);
    }
    let text = text.join("\n\n");
    Ok((!text.trim().is_empty()).then_some(text))
}

/// Set by Agentworks when Settings → Harnesses → Goose enables tool labels.
pub const TOOL_LABELS_ENV: &str = "AGENTWORKS_GOOSE_TOOL_LABELS";
fn tool_labels(flag: Option<&OsStr>) -> bool {
    flag == Some(OsStr::new("1"))
}
// Goose then asks the session model for a short label per tool call, marked as
// `_meta.goose.generatedTitle`. Chain summaries are skipped: nothing shows them,
// and each would cost another model request.
fn label_tool_calls(p: &mut Value) {
    let meta = &mut p["clientCapabilities"]["_meta"];
    meta["goose"]["toolCallLabelEnrichment"] = json!(true);
    meta["agentworks/toolChainSummaries"] = json!(false);
}

// Opt-in is deliberately narrow: this bridge must never reinterpret a saved
// subscription-provider session unless the managed OpenAI backend requested it.
fn override_model(
    guard: Option<&OsStr>,
    provider: Option<&OsStr>,
    model: Option<&OsStr>,
) -> Result<Option<String>> {
    let Some(guard) = guard else { return Ok(None) };
    // Managed launches explicitly clear inherited opt-in with zero.
    if guard == OsStr::new("0") {
        return Ok(None);
    }
    if guard != OsStr::new("1") {
        return Err(invalid(
            "Invalid managed Goose session provider override flag",
        ));
    }
    if provider != Some(OsStr::new("openai")) {
        return Err(invalid(
            "Managed Goose session provider override requires openai",
        ));
    }
    let model = model
        .and_then(OsStr::to_str)
        .filter(|model| !model.trim().is_empty())
        .ok_or_else(|| invalid("Managed Goose session provider override requires GOOSE_MODEL"))?;
    Ok(Some(model.to_owned()))
}

fn fork_conversation(mut conversation: Conversation, boundary: &Value) -> Result<Conversation> {
    if !boundary.is_null() {
        if boundary["version"] != 1 {
            return Err(invalid("Unsupported fork boundary version"));
        }
        let id = field(boundary, "messageId")?;
        let mut matches = conversation
            .messages()
            .iter()
            .enumerate()
            .filter(|(_, m)| m.id.as_deref() == Some(id));
        let index = matches.next().map(|(i, _)| i).ok_or_else(|| {
            invalid("Fork boundary was not found; refusing to fork newer history")
        })?;
        if matches.next().is_some() {
            return Err(invalid(
                "Fork boundary ID is ambiguous; refusing to fork different history",
            ));
        }
        conversation.messages_mut().truncate(index + 1);
        if conversation.last().unwrap().role != rmcp::model::Role::Assistant {
            return Err(invalid("Fork boundary must be an assistant message"));
        }
        // Native history ends with an assistant reply. Goose's inference-input
        // validator expects a user message at the end, so do not normalize the
        // stored conversation through that validator or discard native metadata.
        let mut pending = HashSet::new();
        for message in conversation.messages() {
            for content in &message.content {
                match content {
                    MessageContent::ToolRequest(request) => {
                        pending.insert(&request.id);
                    }
                    MessageContent::ToolResponse(response) => {
                        pending.remove(&response.id);
                    }
                    _ => {}
                }
            }
        }
        if !pending.is_empty() {
            return Err(invalid("Fork boundary contains unfinished tool calls"));
        }
    }
    Ok(conversation)
}

struct Bridge {
    goose: ConnectionTo<Agent>,
    sessions: SessionManager,
    lifecycle: tokio::sync::Mutex<()>,
    subagents: Arc<subagents::Subagents>,
    jobs: Arc<jobs::Jobs>,
}
impl Bridge {
    async fn rpc(&self, method: &str, params: Value) -> Result<Value> {
        self.goose
            .send_request(message(method, params))
            .block_task()
            .await
    }
    async fn request(&self, method: &str, mut p: Value) -> Result<Value> {
        if method == "initialize" {
            self.subagents.enabled.store(
                p["clientCapabilities"]["subagents"].is_object(),
                std::sync::atomic::Ordering::Relaxed,
            );
            // Goose's older schema drops `session.compaction`; our Goose patch reads this.
            if p["clientCapabilities"]["session"]["compaction"].is_object() {
                p["clientCapabilities"]["_meta"]["agentworks/compaction"] = json!(true);
            }
            if tool_labels(std::env::var_os(TOOL_LABELS_ENV).as_deref()) {
                label_tool_calls(&mut p);
            }
            let request = p.clone();
            let mut result = self.rpc(method, p).await?;
            self.jobs.negotiate(&request, &mut result);
            result["agentCapabilities"]["sessionCapabilities"]["systemPrompt"] = json!({});
            result["agentCapabilities"]["sessionCapabilities"]["fork"] = json!({});
            return Ok(result);
        }
        if method == "_session/async_task/stop" {
            return self.jobs.stop(&self.sessions, &p).await;
        }
        if !matches!(method, "session/new" | "session/load" | "session/fork") {
            return self.rpc(method, p).await;
        }
        let text = system_prompt(&p)?; // Validate before creating or changing native state.
        p.as_object_mut()
            .ok_or_else(|| invalid("Invalid session parameters"))?
            .remove("systemPrompt");
        // The older Goose schema requires this field on load; ACP 3 omits
        // empty server lists on fork requests.
        p.as_object_mut()
            .unwrap()
            .entry("mcpServers")
            .or_insert(json!([]));
        let _lifecycle = self.lifecycle.lock().await;
        if method == "session/fork" {
            return self.fork(p, text).await;
        }
        if method == "session/load" {
            self.apply_provider_override(field(&p, "sessionId")?)
                .await?;
            self.apply_prompt(field(&p, "sessionId")?, text.clone())
                .await?;
        }
        let loading = (method == "session/load")
            .then(|| field(&p, "sessionId").map(str::to_owned))
            .transpose()?;
        let result = self.rpc(method, p).await?;
        if let Some(id) = loading {
            self.subagents.replay(&self.sessions, &id).await?;
        }
        if method == "session/new" {
            self.apply_prompt(field(&result, "sessionId")?, text)
                .await?;
        }
        Ok(result)
    }
    async fn apply_provider_override(&self, id: &str) -> Result<()> {
        let guard = std::env::var_os("AGENTWORKS_GOOSE_OVERRIDE_SESSION_PROVIDER");
        let provider = std::env::var_os("GOOSE_PROVIDER");
        let model = std::env::var_os("GOOSE_MODEL");
        let Some(model) = override_model(guard.as_deref(), provider.as_deref(), model.as_deref())?
        else {
            return Ok(());
        };
        // Resolve from the target provider and current user configuration, never
        // inherit the saved provider's limits or provider-specific parameters.
        // Persist before load: Goose can resume a pending tool turn during load.
        let config = goose::model_config::model_config_from_user_config("openai", &model)
            .map_err(failure)?;
        self.sessions
            .update(id)
            .provider_name("openai")
            .model_config(config)
            .apply()
            .await
            .map_err(failure)
    }
    async fn apply_prompt(&self, id: &str, text: Option<String>) -> Result<()> {
        self.sessions
            .set_system_prompt_extra(id, PROMPT_KEY, text)
            .await
            .map_err(failure)
    }
    async fn fork(&self, mut p: Value, text: Option<String>) -> Result<Value> {
        let cwd = std::path::Path::new(field(&p, "cwd")?);
        if !cwd.is_absolute() || !cwd.is_dir() {
            return Err(invalid("Fork cwd must be an existing absolute directory"));
        }
        let source = self
            .sessions
            .get_session(field(&p, "sessionId")?, true)
            .await
            .map_err(failure)?;
        let boundary = &p["_meta"]["jetbrains"]["air"]["fork"];
        let conversation = source
            .conversation
            .clone()
            .unwrap_or_else(Conversation::empty);
        let conversation = fork_conversation(conversation, boundary)?;
        let child = self
            .sessions
            .copy_session(&source.id, format!("{} (copy)", source.name))
            .await
            .map_err(failure)?;
        // Prepare the durable child before activating it, so provider restoration
        // can never see messages newer than the requested boundary.
        let result = async {
            self.sessions
                .replace_conversation(&child.id, &conversation)
                .await
                .map_err(failure)?;
            self.sessions
                .update(&child.id)
                .parent_session_id(Some(source.id))
                .apply()
                .await
                .map_err(failure)?;
            self.apply_provider_override(&child.id).await?;
            self.apply_prompt(&child.id, text).await?;
            p["sessionId"] = json!(child.id);
            let mut result = self.rpc("session/load", p).await?;
            result["sessionId"] = json!(child.id);
            Ok(result)
        }
        .await;
        if result.is_err() {
            // Do not leave an unusable copy when activation fails.
            let _ = self.sessions.delete_session(&child.id).await;
        }
        result
    }
}

pub async fn run() -> Result<()> {
    let server = AcpServer::new(AcpServerFactoryConfig {
        builtins: AcpBuiltinSelection::from_requested(vec!["developer".into()]),
        config_dir: Paths::config_dir(),
        goose_platform: GoosePlatform::GooseCli,
        additional_source_roots: Vec::new(),
        session_cwd: None,
        enable_scheduler: false,
    });
    let outer: Arc<OnceLock<ConnectionTo<Client>>> = Arc::default();
    let subagents = Arc::new(subagents::Subagents::new(outer.clone()));
    let quota = Arc::new(std::sync::Mutex::new(usage::Quota::default()));
    let observed_quota = quota.clone();
    goose::providers::chatgpt_codex::set_response_observer(Arc::new(move |headers| {
        observed_quota.lock().unwrap().observe(headers);
    }))
    .map_err(failure)?;
    if std::env::var("AGENTWORKS_CODEX_MANAGED").is_ok_and(|v| v == "1") {
        let credentials = outer.clone();
        goose::providers::chatgpt_codex::set_managed_auth(Arc::new(move || {
            let credentials = credentials.clone();
            Box::pin(async move {
                let connection = credentials.get().ok_or_else(|| std::io::Error::other("Agentworks is not connected"))?;
                let value = connection.send_request(UntypedMessage {
                    method: agentworks_runtime::codex_auth::TOKEN_METHOD.into(), params: json!({}),
                }).block_task().await.map_err(|_| std::io::Error::other("Could not obtain a Codex token. Check sign-in and host access in Settings."))?;
                let token: agentworks_runtime::codex_auth::AccessToken = serde_json::from_value(value)?;
                Ok(goose::providers::chatgpt_codex::ManagedToken { access_token: token.access_token, account_id: token.account_id })
            })
        }), std::env::var("AGENTWORKS_CODEX_API_URL").ok()).map_err(failure)?;
    }
    let jobs = Arc::new(jobs::Jobs::new(outer.clone()));
    let observed_jobs = jobs.clone();
    goose::agents::agentworks_jobs::set_observer(Arc::new(move |event| {
        observed_jobs.observe(event);
    }))
    .map_err(failure)?;
    let connection = server.create_connection().await.map_err(failure)?;
    let observed_subagents = subagents.clone();
    connection
        .set_subagent_observer(Arc::new(move |child, event| {
            observed_subagents.observe(child, event);
        }))
        .map_err(failure)?;
    let (client_io, goose_io) = tokio::io::duplex(1024 * 1024);
    let (goose_read, goose_write) = tokio::io::split(goose_io);
    let serving = tokio::spawn(goose::acp::server::serve(
        connection,
        goose_read.compat(),
        goose_write.compat_write(),
    ));
    let (read, write) = tokio::io::split(client_io);
    let requests = outer.clone();
    let notifications = outer.clone();
    let forwarded_jobs = jobs.clone();
    let result = Client
        .builder()
        .on_receive_request(
            async move |request: UntypedMessage, responder, cx| {
                let client = requests
                    .get()
                    .cloned()
                    .ok_or_else(|| failure("ACP client is not connected"))?;
                cx.spawn(async move {
                    responder.respond_with_result(client.send_request(request).block_task().await)
                })
            },
            agent_client_protocol::on_receive_request!(),
        )
        .on_receive_notification(
            async move |mut notification: UntypedMessage, _cx| {
                if notification.method == "session/update"
                    && notification.params["update"]["sessionUpdate"] == "usage_update"
                    && let Some(id) = notification.params["sessionId"].as_str()
                    && let Ok(session) = SessionManager::new(Paths::data_dir())
                        .get_session(id, false)
                        .await
                    && session.provider_name.as_deref() == Some("chatgpt_codex")
                {
                    quota
                        .lock()
                        .unwrap()
                        .attach(&mut notification.params["update"]);
                }
                let params =
                    (notification.method == "session/update").then(|| notification.params.clone());
                notifications
                    .get()
                    .ok_or_else(|| failure("ACP client is not connected"))?
                    .send_notification(notification)?;
                if let Some(params) = params {
                    forwarded_jobs.forwarded(&params);
                }
                Ok(())
            },
            agent_client_protocol::on_receive_notification!(),
        )
        .connect_with(
            ByteStreams::new(write.compat_write(), read.compat()),
            move |goose: ConnectionTo<Agent>| async move {
                let bridge = Arc::new(Bridge {
                    goose,
                    sessions: SessionManager::new(Paths::data_dir()),
                    lifecycle: tokio::sync::Mutex::new(()),
                    subagents,
                    jobs,
                });
                let requests = bridge.clone();
                let notifications = bridge.clone();
                Agent
                    .builder()
                    .name("agentworks-goose-acp")
                    .on_receive_request(
                        async move |request: UntypedMessage, responder, cx| {
                            let bridge = requests.clone();
                            cx.spawn(async move {
                                responder.respond_with_result(
                                    bridge.request(&request.method, request.params).await,
                                )
                            })
                        },
                        agent_client_protocol::on_receive_request!(),
                    )
                    .on_receive_notification(
                        async move |notification: UntypedMessage, _cx| {
                            notifications.goose.send_notification(notification)
                        },
                        agent_client_protocol::on_receive_notification!(),
                    )
                    .connect_with(
                        Stdio::new(),
                        move |client: ConnectionTo<Client>| async move {
                            outer
                                .set(client.clone())
                                .map_err(|_| failure("ACP client connected twice"))?;
                            client.incoming_closed().await;
                            Ok(())
                        },
                    )
                    .await
            },
        )
        .await;
    serving.abort();
    let _ = serving.await;
    goose::agents::agentworks_jobs::kill_all_now();
    result
}

/// Run sign-in in an isolated child, so Goose's global configuration is host-local.
pub async fn login(kind: &str) -> Result<()> {
    match kind {
        "claude-code" => {
            let command = std::env::var_os("CLAUDE_CODE_EXECUTABLE")
                .or_else(|| std::env::var_os("CLAUDE_CODE_COMMAND"))
                .unwrap_or_else(|| "claude".into());
            let mut child = tokio::process::Command::new(command);
            child.args(["auth", "login"]).env_remove("CLAUDECODE");
            for key in [
                "ANTHROPIC_API_KEY",
                "ANTHROPIC_AUTH_TOKEN",
                "CLAUDE_CODE_OAUTH_TOKEN",
                "CLAUDE_CODE_USE_BEDROCK",
                "CLAUDE_CODE_USE_VERTEX",
                "CLAUDE_CODE_USE_FOUNDRY",
            ] {
                child.env_remove(key);
            }
            if !child.status().await.map_err(failure)?.success() {
                return Err(failure("Claude Code login did not complete"));
            }
        }
        _ => return Err(failure("Unknown subscription provider")),
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use goose::conversation::message::Message;

    #[test]
    fn tool_labels_are_opt_in_and_keep_other_client_metadata() {
        assert!(tool_labels(Some(OsStr::new("1"))));
        assert!(!tool_labels(Some(OsStr::new("0"))));
        assert!(!tool_labels(None));
        let mut p = json!({"clientCapabilities":{"_meta":{"terminal_output":true}}});
        label_tool_calls(&mut p);
        assert_eq!(
            p["clientCapabilities"]["_meta"],
            json!({"terminal_output":true,"goose":{"toolCallLabelEnrichment":true},
                "agentworks/toolChainSummaries":false})
        );
    }

    #[test]
    fn provider_override_requires_explicit_openai_opt_in_and_nonempty_model() {
        let parse = |guard: Option<&str>, provider: Option<&str>, model: Option<&str>| {
            override_model(
                guard.map(OsStr::new),
                provider.map(OsStr::new),
                model.map(OsStr::new),
            )
        };
        assert_eq!(parse(None, Some("chatgpt_codex"), None).unwrap(), None);
        assert_eq!(
            parse(Some("1"), Some("openai"), Some("desired-model")).unwrap(),
            Some("desired-model".into())
        );
        assert_eq!(parse(Some("0"), Some("chatgpt_codex"), None).unwrap(), None);
        for guard in ["", "true", "2"] {
            assert!(parse(Some(guard), Some("openai"), Some("model")).is_err());
        }
        for provider in [None, Some(""), Some("chatgpt_codex"), Some("OpenAI")] {
            assert!(parse(Some("1"), provider, Some("model")).is_err());
        }
        for model in [None, Some(""), Some(" \n\t")] {
            assert!(parse(Some("1"), Some("openai"), model).is_err());
        }
    }

    #[test]
    fn system_prompts_validate_modes_and_content_and_clear_when_absent() {
        assert_eq!(system_prompt(&json!({})).unwrap(), None);
        assert_eq!(
            system_prompt(&json!({"systemPrompt":{"mode":"append","content":[]}})).unwrap(),
            None
        );
        assert_eq!(system_prompt(&json!({"systemPrompt":{"mode":"append","content":[{"type":"text","text":"role"},{"type":"text","text":"context"}]}})).unwrap().as_deref(), Some("role\n\ncontext"));
        for prompt in [
            json!({"mode":"override","content":[]}),
            json!({"mode":"future","content":[]}),
            json!({"mode":"append","content":[{"type":"image","data":"x","mimeType":"image/png"}]}),
            json!({"content":[]}),
        ] {
            assert!(system_prompt(&json!({"systemPrompt":prompt})).is_err());
        }
    }

    #[test]
    fn native_fork_selects_exact_message_with_same_second_timestamps() {
        let mut messages = vec![
            Message::user().with_text("first").with_id("u1"),
            Message::assistant().with_text("first reply").with_id("a1"),
            Message::user().with_text("newer").with_id("u2"),
            Message::assistant().with_text("newer reply").with_id("a2"),
        ];
        for m in &mut messages {
            m.created = 100;
        }
        let parent = Conversation::new_unvalidated(messages);
        let child =
            fork_conversation(parent.clone(), &json!({"version":1,"messageId":"a1"})).unwrap();
        assert_eq!(child.len(), 2);
        assert_eq!(child.last().unwrap().id.as_deref(), Some("a1"));
        assert_eq!(parent.len(), 4);
        for boundary in [
            json!({"version":1,"messageId":"missing"}),
            json!({"version":2,"messageId":"a1"}),
            json!({"version":1,"messageId":"u1"}),
        ] {
            assert!(fork_conversation(parent.clone(), &boundary).is_err());
        }
        let mut ambiguous = parent.clone();
        ambiguous.messages_mut()[3].id = Some("a1".into());
        assert!(fork_conversation(ambiguous, &json!({"version":1,"messageId":"a1"})).is_err());
    }
}
