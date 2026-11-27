//! Agentworks patch (vendor/GOOSE-SOURCES.md): reports the compaction lifecycle.
//!
//! Upstream compaction (`oi_kit_agent::compaction`) only shows text notices. This
//! wrapper observes the operation's results and emits system notifications whose
//! `compaction` data the ACP server sends as `compaction_update`s. It changes no
//! effects except giving a new in-band request message its id early, so the
//! request's id can name the compaction from start to harvest.

use std::sync::Arc;

use anyhow::Result;
use async_trait::async_trait;
use oi_kit_context_management::TokenEstimator;
use serde_json::{json, Value};

use crate::agents::state_machine::{
    Command, CompactionOperation, ConversationEffect, Emitter, GooseEffect, MachineSession,
    Operation, OperationResult,
};
use crate::conversation::message::{Message, SystemNotificationType};
use crate::conversation::Conversation;
use crate::session::Session;

const NAME: &str = "compaction";

fn is_request(message: &Message) -> bool {
    message.metadata.operation_note(NAME, "request").is_some()
}

fn is_manual(message: &Message) -> bool {
    message
        .metadata
        .operation_note(NAME, "manual")
        .and_then(Value::as_bool)
        .unwrap_or(false)
}

fn new_id() -> String {
    format!("msg_{}", uuid::Uuid::new_v4())
}

fn error_text(message: &Message) -> Option<String> {
    message
        .content
        .iter()
        .find_map(|content| content.as_error())
        .map(|error| error.message.clone())
}

pub struct AgentworksCompactionReporter {
    inner: CompactionOperation,
    estimator: Arc<dyn TokenEstimator>,
}

impl AgentworksCompactionReporter {
    pub fn new(inner: CompactionOperation, estimator: Arc<dyn TokenEstimator>) -> Self {
        Self { inner, estimator }
    }

    async fn tokens(&self, messages: &[Message]) -> i64 {
        self.estimator.count_chat_tokens("", messages).await as i64
    }

    async fn context_tokens(&self, session: &Session, conversation: &Conversation) -> i64 {
        match session.reported_context_tokens() {
            Some(reported) if reported > 0 => reported,
            _ => self.tokens(&conversation.agent_visible_messages()).await,
        }
    }

    fn notify(emit: &Emitter, msg: &str, compaction: Value) {
        emit.message(Message::assistant().with_system_notification_with_data(
            SystemNotificationType::InlineMessage,
            msg,
            json!({ "compaction": compaction }),
        ));
    }

    async fn observe(
        &self,
        session: &Session,
        before: &Conversation,
        result: &mut OperationResult<GooseEffect>,
        emit: &Emitter,
        command: bool,
    ) {
        let OperationResult::Applied(step) = result else {
            return;
        };
        let request = before
            .messages()
            .iter()
            .rev()
            .find(|message| message.is_agent_visible() && is_request(message));
        let trigger = |manual: bool| if manual { "manual" } else { "auto" };

        // In-band start: the summary is requested from the next inference.
        let mut started = None;
        for effect in step.effects.iter_mut() {
            if let GooseEffect::Conversation(ConversationEffect::AppendMessage(message)) = effect {
                if is_request(message) {
                    let id = message.id.get_or_insert_with(new_id).clone();
                    started = Some((id, is_manual(message)));
                }
            }
        }
        if let Some((id, manual)) = started {
            let pre = self.context_tokens(session, before).await;
            Self::notify(
                emit,
                "Compaction started",
                json!({"id": id, "status": "in_progress", "trigger": trigger(manual),
                    "preTokens": pre}),
            );
            return;
        }

        let compacted = step.effects.iter().find_map(|effect| match effect {
            GooseEffect::CompactConversation(conversation) => Some(conversation),
            _ => None,
        });
        let failure = step.effects.iter().find_map(|effect| match effect {
            GooseEffect::Conversation(ConversationEffect::AppendMessage(message)) => {
                error_text(message)
            }
            _ => None,
        });
        let manual = request.map_or(command, is_manual);
        let id = match request.and_then(|message| message.id.clone()) {
            Some(id) => id,
            None if compacted.is_none() && failure.is_none() => return,
            // Standalone compaction starts and finishes within this step.
            None => {
                let id = new_id();
                let pre = self.context_tokens(session, before).await;
                Self::notify(
                    emit,
                    "Compaction started",
                    json!({"id": id, "status": "in_progress", "trigger": trigger(manual),
                        "preTokens": pre}),
                );
                id
            }
        };

        if let Some(compacted) = compacted {
            let summary = compacted
                .messages()
                .iter()
                .rev()
                .find(|message| message.is_compaction_summary() && message.is_agent_visible())
                .map(Message::as_concat_text);
            let pre = self.context_tokens(session, before).await;
            let post = self.tokens(&compacted.agent_visible_messages()).await;
            Self::notify(
                emit,
                "Compaction complete",
                json!({"id": id, "status": "completed", "trigger": trigger(manual),
                    "preTokens": pre, "postTokens": post, "summary": summary}),
            );
        } else {
            // A failed summary, or a request left over from an interrupted turn.
            let error = failure.unwrap_or_else(|| "Compaction was interrupted".to_string());
            Self::notify(
                emit,
                "Compaction failed",
                json!({"id": id, "status": "failed", "trigger": trigger(manual),
                    "error": error}),
            );
        }
    }
}

#[async_trait]
impl Operation<Session, GooseEffect> for AgentworksCompactionReporter {
    fn name(&self) -> &'static str {
        Operation::<Session, GooseEffect>::name(&self.inner)
    }

    async fn finalize_cancellation(
        &self,
        session: &Session,
        conversation: &Conversation,
        emit: &Emitter,
    ) -> Vec<GooseEffect> {
        self.inner
            .finalize_cancellation(session, conversation, emit)
            .await
    }

    async fn commands(&self, session: &Session) -> Result<Vec<Command<'_, Session, GooseEffect>>> {
        let commands = Operation::<Session, GooseEffect>::commands(&self.inner, session).await?;
        Ok(commands
            .into_iter()
            .map(|inner| {
                let (name, aliases, description, input_hint, meta) = (
                    inner.name.clone(),
                    inner.aliases.clone(),
                    inner.description.clone(),
                    inner.input_hint.clone(),
                    inner.meta.clone(),
                );
                let inner = Arc::new(inner);
                let mut command = Command::new(name, description, move |call| {
                    let inner = Arc::clone(&inner);
                    Box::pin(async move {
                        let mut result = inner
                            .run(call.arguments, call.session, call.conversation, call.emit)
                            .await?;
                        self.observe(
                            call.session,
                            call.conversation,
                            &mut result,
                            call.emit,
                            true,
                        )
                        .await;
                        Ok(result)
                    })
                });
                command.aliases = aliases;
                command.input_hint = input_hint;
                command.meta = meta;
                command
            })
            .collect())
    }

    async fn inference_tools(&self, session: &Session) -> Result<Vec<rmcp::model::Tool>> {
        Operation::<Session, GooseEffect>::inference_tools(&self.inner, session).await
    }

    async fn prompt_parts(
        &self,
        session: &Session,
        conversation: &Conversation,
    ) -> Result<Vec<(String, String)>> {
        Operation::<Session, GooseEffect>::prompt_parts(&self.inner, session, conversation).await
    }

    async fn moim_parts(
        &self,
        session: &Session,
        conversation: &Conversation,
    ) -> Result<Vec<String>> {
        Operation::<Session, GooseEffect>::moim_parts(&self.inner, session, conversation).await
    }

    async fn run(
        &self,
        session: &Session,
        conversation: &Conversation,
        emit: &Emitter,
    ) -> Result<OperationResult<GooseEffect>> {
        let mut result = self.inner.run(session, conversation, emit).await?;
        self.observe(session, conversation, &mut result, emit, false)
            .await;
        Ok(result)
    }
}
