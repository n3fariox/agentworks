//! Translate native foreground children into the ACP child-session stream.
use super::*;
use goose::{
    acp::server::agentworks_subagents::{event_updates, message_updates},
    agents::agentworks_subagents::{STATE_KEY, SubagentEvent},
    conversation::message::Message,
    session::{Session, SessionType},
};
use std::sync::atomic::{AtomicBool, Ordering};

pub(crate) struct Subagents {
    pub enabled: AtomicBool,
    client: Arc<OnceLock<ConnectionTo<Client>>>,
}

fn lifecycle(child: &Session, state: Value) -> Value {
    json!({"sessionUpdate":"subagent_update", "sessionId":child.id,
        "title":child.name, "description":child.recipe.as_ref().and_then(|r| r.prompt.as_deref()),
        "capabilities":{}, "state":state})
}

fn terminal(reason: &str) -> Value {
    json!({"state":"idle","stopReason":reason})
}

fn replay_state(child: &Session) -> Value {
    match child
        .extension_data
        .get_extension_state(STATE_KEY, "1")
        .and_then(Value::as_str)
    {
        Some("end_turn") => terminal("end_turn"),
        Some("error") => terminal("error"),
        Some("cancelled" | "running") => terminal("cancelled"),
        // Older native histories have no recorded outcome. Do not invent one.
        _ => json!({"state":"idle"}),
    }
}

fn needs_decision(message: &Message) -> bool {
    use goose::conversation::message::ActionRequiredData;
    message.content.iter().any(|content| {
        matches!(content,
        MessageContent::ActionRequired(action) if matches!(action.data,
            ActionRequiredData::ToolConfirmation { .. } | ActionRequiredData::Elicitation { .. }))
    })
}

impl Subagents {
    pub fn new(client: Arc<OnceLock<ConnectionTo<Client>>>) -> Self {
        Self {
            enabled: AtomicBool::new(false),
            client,
        }
    }

    fn send(&self, session: &str, update: Value) -> Result<()> {
        self.client
            .get()
            .ok_or_else(|| failure("ACP client is not connected"))?
            .send_notification(message(
                "session/update",
                json!({"sessionId":session,"update":update}),
            ))
    }

    pub fn observe(&self, child: &Session, event: SubagentEvent<'_>) {
        if !self.enabled.load(Ordering::Relaxed) || child.session_type != SessionType::SubAgent {
            return;
        }
        let Some(parent) = child.parent_session_id.as_deref() else {
            return;
        };
        let (state, updates) = match event {
            SubagentEvent::Started => (json!({"state":"running"}), Vec::new()),
            SubagentEvent::Activity(event) => {
                let waiting = matches!(event, goose::agents::AgentEvent::Message(message) if needs_decision(message));
                let updates = event_updates(event);
                if !waiting && updates.is_empty() {
                    return;
                }
                (
                    json!({"state":if waiting {"requires_action"} else {"running"}}),
                    updates,
                )
            }
            SubagentEvent::Finished(reason) => (terminal(reason), Vec::new()),
        };
        // Announce before all activity, including the first event after resume.
        // This also lets the UI recover from a previously dismissed tab.
        let result = self.send(parent, lifecycle(child, state)).and_then(|_| {
            for update in updates {
                self.send(&child.id, update)?;
            }
            Ok(())
        });
        if let Err(error) = result {
            eprintln!("agentworks Goose subagent notification: {error}");
        }
    }

    pub async fn replay(&self, sessions: &SessionManager, parent: &str) -> Result<()> {
        if !self.enabled.load(Ordering::Relaxed) {
            return Ok(());
        }
        let mut children = sessions
            .list_sessions_by_types(&[SessionType::SubAgent])
            .await
            .map_err(failure)?;
        children.retain(|child| child.parent_session_id.as_deref() == Some(parent));
        children.sort_by(|a, b| a.created_at.cmp(&b.created_at).then(a.id.cmp(&b.id)));
        for child in children {
            let child = sessions
                .get_session(&child.id, true)
                .await
                .map_err(failure)?;
            self.send(parent, lifecycle(&child, replay_state(&child)))?;
            if let Some(conversation) = &child.conversation {
                for message in conversation
                    .messages()
                    .iter()
                    .filter(|m| m.is_user_visible())
                {
                    for update in message_updates(message) {
                        self.send(&child.id, update)?;
                    }
                }
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use goose::config::GooseMode;
    use rmcp::model::{CallToolRequestParams, CallToolResult, ContentBlock};

    #[test]
    fn child_tools_and_messages_preserve_standard_acp_content_and_ids() {
        let request = Message::assistant()
            .with_id("child-message")
            .with_tool_request(
                "shell-1",
                Ok(CallToolRequestParams::new("developer__shell")),
            );
        let updates = message_updates(&request);
        assert_eq!(updates[0]["sessionUpdate"], "tool_call");
        assert_eq!(updates[0]["toolCallId"], "shell-1");
        assert_eq!(updates[0]["_meta"]["goose"]["messageId"], "child-message");
        let response = Message::user().with_tool_response(
            "shell-1",
            Ok(CallToolResult::success(vec![ContentBlock::text(
                "CHILD_TOOL_OUTPUT",
            )])),
        );
        let updates = message_updates(&response);
        assert_eq!(updates[0]["sessionUpdate"], "tool_call_update");
        assert_eq!(updates[0]["status"], "completed");
        assert!(updates[0].to_string().contains("CHILD_TOOL_OUTPUT"));
        let text = message_updates(&Message::assistant().with_text("child reply"));
        assert_eq!(text[0]["sessionUpdate"], "agent_message_chunk");
        assert_eq!(text[0]["content"]["text"], "child reply");
    }

    #[tokio::test]
    async fn native_resume_retains_ownership_and_terminal_states() {
        let path = std::env::temp_dir().join(format!(
            "goose-child-state-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let sessions = SessionManager::new(path.clone());
        let child = sessions
            .create_session(
                path.clone(),
                "Researcher".into(),
                SessionType::SubAgent,
                GooseMode::Auto,
            )
            .await
            .unwrap();
        sessions
            .update(&child.id)
            .parent_session_id(Some("root".into()))
            .apply()
            .await
            .unwrap();
        for reason in ["end_turn", "error", "cancelled", "running"] {
            sessions
                .set_extension_value(&child.id, STATE_KEY, "1", json!(reason))
                .await
                .unwrap();
            let loaded = sessions.get_session(&child.id, true).await.unwrap();
            let expected = if reason == "running" {
                "cancelled"
            } else {
                reason
            };
            assert_eq!(replay_state(&loaded), terminal(expected));
            let announcement = lifecycle(&loaded, replay_state(&loaded));
            assert_eq!(announcement["sessionId"], child.id);
            assert_eq!(announcement["title"], "Researcher");
            assert_eq!(loaded.parent_session_id.as_deref(), Some("root"));
        }
        drop(sessions);
        std::fs::remove_dir_all(path).unwrap();
    }
}
