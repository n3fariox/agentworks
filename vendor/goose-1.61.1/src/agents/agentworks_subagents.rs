//! Optional embedding observer. It never participates in execution or decisions.
use super::AgentEvent;
use crate::session::Session;
use std::sync::Arc;

pub enum SubagentEvent<'a> {
    Started,
    Activity(&'a AgentEvent),
    Finished(&'a str),
}

pub type SubagentObserver = Arc<dyn Fn(&Session, SubagentEvent<'_>) + Send + Sync>;

/// Stored independently of model-visible history for native resume.
pub const STATE_KEY: &str = "agentworks.subagent";
pub(crate) async fn save_state(services: &super::StateMachineServices, id: &str, state: &str) {
    if services.subagent_observer.get().is_some() {
        if let Err(error) = services
            .session_manager
            .set_extension_value(id, STATE_KEY, "1", serde_json::json!(state))
            .await
        {
            tracing::warn!(%error, "Could not save subagent state");
        }
    }
}
