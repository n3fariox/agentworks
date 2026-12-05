//! Embedding helpers for foreground subagents. The host owns ACP capability
//! negotiation and child announcements; Goose retains execution and approvals.
use super::*;
use crate::agents::agentworks_subagents::SubagentObserver;
use serde_json::Value;

impl AcpConnection {
    pub fn set_subagent_observer(&self, observer: SubagentObserver) -> anyhow::Result<()> {
        self.services
            .subagent_observer
            .set(observer)
            .map_err(|_| anyhow::anyhow!("Subagent observer already installed"))
    }
}

/// Use the same content/tool conversion as the root, without forwarding child
/// usage or asking for decisions twice. The runner already forwards decisions.
pub fn message_updates(message: &Message) -> Vec<Value> {
    let message = message.user_visible_content();
    let mut updates = Vec::new();
    for content in &message.content {
        let update = match content {
            MessageContent::Text(text) => {
                let chunk = content_chunk_for_message(
                    &message,
                    ContentBlock::Text(TextContent::new(&text.text)),
                );
                match message.role {
                    Role::User => SessionUpdate::UserMessageChunk(chunk),
                    Role::Assistant => SessionUpdate::AgentMessageChunk(chunk),
                }
            }
            MessageContent::Thinking(thinking) => {
                SessionUpdate::AgentThoughtChunk(content_chunk_for_message(
                    &message,
                    ContentBlock::Text(TextContent::new(&thinking.thinking)),
                ))
            }
            MessageContent::Image(image) => {
                let chunk = content_chunk_for_message(
                    &message,
                    ContentBlock::Image(ImageContent::new(&image.data, &image.mime_type)),
                );
                match message.role {
                    Role::User => SessionUpdate::UserMessageChunk(chunk),
                    Role::Assistant => SessionUpdate::AgentMessageChunk(chunk),
                }
            }
            MessageContent::ToolRequest(request) => SessionUpdate::ToolCall(
                build_initial_tool_call_with_message_meta(request, &message, false),
            ),
            MessageContent::ToolResponse(response) => {
                let mut update = ToolCallUpdate::new(
                    response.id.clone(),
                    tool_call_update_fields_from_response(response, None),
                );
                if let Some(meta) = tool_response_meta(response) {
                    update = update.meta(meta);
                }
                SessionUpdate::ToolCallUpdate(update)
            }
            _ => continue,
        };
        if let Ok(update) = serde_json::to_value(update) {
            updates.push(update);
        }
    }
    updates
}

pub fn event_updates(event: &crate::agents::AgentEvent) -> Vec<Value> {
    match event {
        crate::agents::AgentEvent::Message(message) => message_updates(message),
        crate::agents::AgentEvent::McpNotification((id, notification)) => {
            tool_notifications::tool_notification_update(id.clone(), notification.clone())
                .and_then(|update| serde_json::to_value(SessionUpdate::ToolCallUpdate(update)).ok())
                .into_iter()
                .collect()
        }
        _ => Vec::new(),
    }
}
