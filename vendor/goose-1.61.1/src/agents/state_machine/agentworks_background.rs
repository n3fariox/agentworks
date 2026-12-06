//! Agentworks patch (vendor/GOOSE-SOURCES.md): background subagents and delivery of
//! background results.
//!
//! `delegate` with `background: true` marks its result with `BACKGROUND_META_KEY`
//! instead of the foreground key, so `SubagentOperation` does not wait for it. This
//! module starts those children and lets the parent keep working:
//!
//! - `BackgroundDelivery` (after steering) starts requested children, forwards their
//!   decision requests, and adds finished child outcomes and ended shell jobs to the
//!   conversation as agent-only messages whenever the parent is between model calls.
//! - `BackgroundHold` (before the stop hook) keeps the turn open while children of
//!   this turn still run: when the model would end its turn, it waits for the next
//!   outcome, a steering message or an ended job, then continues the turn with it.
//!
//! Children belong to the turn that started them, like foreground children. Stop
//! cancels them, and a cancelled turn records which ones did not finish. Shell jobs
//! outlive turns; an outcome that arrives while the session is idle is delivered at
//! the start of the next turn.

use std::collections::{HashSet, VecDeque};
use std::num::NonZeroUsize;
use std::sync::{LazyLock, Mutex as StdMutex};
use std::time::Duration;

use anyhow::Result;
use async_trait::async_trait;
use futures::stream::{self, SelectAll, StreamExt};
use futures::FutureExt;
use oi_kit_agent::steer::SteerQueue;
use oi_kit_agent::subagent::{SubagentOutcome, SubagentRunner, SubagentUpdate};
use tokio::sync::Mutex;
use tokio_util::sync::CancellationToken;

use crate::agents::agentworks_jobs::{self as jobs, JobInfo};
use crate::agents::state_machine::{
    applied, ends_turn, last_effective_role, messages_since_kickoff, not_applicable, Emitter,
    GooseEffect, Operation, OperationResult,
};
use crate::agents::subagent_handler::ForegroundSubagentRunner;
use crate::conversation::message::{Message, MessageContent, SystemNotificationType};
use crate::conversation::{Conversation, EffectiveRole};
use crate::session::{Session, SessionType};
use oi_kit_agent::operation::OperationStream;

/// Tool-result metadata that marks a background delegation.
pub(crate) const BACKGROUND_META_KEY: &str = "agentworks_background_subagent";
const OPERATION_NAME: &str = "agentworks_background";
const DELIVERED: &str = "delivered";
const JOB_TAIL_LINES: usize = 20;
const HOLD_POLL: Duration = Duration::from_millis(250);
const ENDED_WITHOUT_OUTCOME: &str = "it ended without an outcome";

/// Background children currently running in this process, so `delegate` can refuse
/// to resume one that has not finished.
static RUNNING: LazyLock<StdMutex<HashSet<String>>> = LazyLock::new(Default::default);

pub(crate) fn is_running(subagent_id: &str) -> bool {
    RUNNING.lock().unwrap().contains(subagent_id)
}

fn set_running(subagent_id: &str, running: bool) {
    let mut set = RUNNING.lock().unwrap();
    if running {
        set.insert(subagent_id.to_string());
    } else {
        set.remove(subagent_id);
    }
}

/// Background delegations requested in this turn, in order.
fn requested(messages: &[Message]) -> Vec<String> {
    let mut ids = Vec::new();
    for message in messages {
        for content in &message.content {
            let MessageContent::ToolResponse(response) = content else {
                continue;
            };
            let Ok(result) = response.tool_result.as_ref() else {
                continue;
            };
            let Some(meta) = result.meta.as_ref() else {
                continue;
            };
            if result.is_error == Some(true)
                || meta.0.get(BACKGROUND_META_KEY) != Some(&serde_json::Value::Bool(true))
            {
                continue;
            }
            if let Some(id) = meta.0.get("subagent_session_id").and_then(|v| v.as_str()) {
                if !ids.iter().any(|known| known == id) {
                    ids.push(id.to_string());
                }
            }
        }
    }
    ids
}

/// Between model calls: the turn's prompt, tool results, or a finished reply. Not
/// while tool calls or decisions are pending, nor after an error.
fn can_deliver(messages: &[Message]) -> Result<bool> {
    let Some(last) = messages.last() else {
        return Ok(false);
    };
    if last.error_kind().is_some() {
        return Ok(false);
    }
    Ok(ends_turn(messages) || last_effective_role(messages)? != EffectiveRole::Assistant)
}

fn tracked(
    subagent_id: String,
    updates: OperationStream<'static, SubagentUpdate>,
) -> OperationStream<'static, (String, SubagentUpdate)> {
    Box::pin(stream::unfold(Some(updates), move |updates| {
        let subagent_id = subagent_id.clone();
        async move {
            let mut updates = updates?;
            let update = updates.next().await.unwrap_or_else(|| {
                SubagentUpdate::Finished(SubagentOutcome::Failed(ENDED_WITHOUT_OUTCOME.into()))
            });
            let rest = match update {
                SubagentUpdate::Finished(_) => None,
                _ => Some(updates),
            };
            Some(((subagent_id, update), rest))
        }
    }))
}

fn inline_notice(text: String) -> Message {
    Message::assistant().with_system_notification(SystemNotificationType::InlineMessage, text)
}

fn subagent_line(subagent_id: &str, outcome: &SubagentOutcome) -> String {
    match outcome {
        SubagentOutcome::Completed(output) => {
            format!("Background subagent {subagent_id} completed: {output}")
        }
        SubagentOutcome::Failed(reason) => {
            format!("Background subagent {subagent_id} failed: {reason}")
        }
        SubagentOutcome::Cancelled => {
            format!("Background subagent {subagent_id} was cancelled before it finished.")
        }
    }
}

fn job_line(job: &JobInfo) -> String {
    let mut line = format!(
        "Background job {} (`{}`) {} after {}. Output file: {}",
        job.id,
        job.command,
        job.outcome(),
        jobs::round_duration(job.runtime()),
        job.output_path.display()
    );
    let tail = jobs::tail(job, JOB_TAIL_LINES);
    if !tail.is_empty() {
        line.push_str(&format!("\nLast output lines:\n{tail}"));
    }
    line
}

fn job_notice(job: &JobInfo) -> String {
    format!("Background job {} {}", job.id, job.outcome())
}

/// One agent-only message carrying every outcome. Its note lists what it delivered.
fn delivery(subagents: &[(String, SubagentOutcome)], ended_jobs: &[JobInfo]) -> Option<Message> {
    if subagents.is_empty() && ended_jobs.is_empty() {
        return None;
    }
    let lines: Vec<String> = subagents
        .iter()
        .map(|(id, outcome)| subagent_line(id, outcome))
        .chain(ended_jobs.iter().map(job_line))
        .collect();
    let mut message = Message::user()
        .with_text(lines.join("\n\n"))
        .with_visibility(false, true);
    let delivered: Vec<&str> = subagents
        .iter()
        .map(|(id, _)| id.as_str())
        .chain(ended_jobs.iter().map(|job| job.id.as_str()))
        .collect();
    message
        .metadata
        .set_operation_note(OPERATION_NAME, DELIVERED, serde_json::json!(delivered));
    Some(message)
}

#[derive(Default)]
struct Running {
    ids: HashSet<String>,
    runs: SelectAll<OperationStream<'static, (String, SubagentUpdate)>>,
    /// Every child this turn has started, finished or not.
    started: HashSet<String>,
    /// Outcomes that arrived while delivery had to wait.
    ready: VecDeque<(String, SubagentOutcome)>,
}

/// State shared by the two operations of one turn.
pub(crate) struct Background {
    runner: ForegroundSubagentRunner,
    max_concurrency: NonZeroUsize,
    steer: SteerQueue,
    running: Mutex<Running>,
}

impl Background {
    pub(crate) fn new(
        runner: ForegroundSubagentRunner,
        max_concurrency: NonZeroUsize,
        steer: SteerQueue,
    ) -> Self {
        Self {
            runner,
            max_concurrency,
            steer,
            running: Mutex::default(),
        }
    }

    /// Children get the turn's token: Stop cancels them with the turn.
    async fn start_requested(
        &self,
        session: &Session,
        messages: &[Message],
        running: &mut Running,
        cancel: &CancellationToken,
    ) {
        if session.session_type == SessionType::SubAgent {
            return;
        }
        for id in requested(messages) {
            if running.ids.len() >= self.max_concurrency.get() {
                break;
            }
            if running.started.contains(&id) {
                continue;
            }
            running.started.insert(id.clone());
            running.ids.insert(id.clone());
            set_running(&id, true);
            let updates = self.runner.start(session, &id, cancel.clone()).await;
            running.runs.push(tracked(id, updates));
        }
    }

    fn finished(
        &self,
        running: &mut Running,
        id: String,
        outcome: SubagentOutcome,
        emit: &Emitter,
    ) {
        running.ids.remove(&id);
        set_running(&id, false);
        self.runner.on_subagent_finished(&id, &outcome, 0, emit);
        running.ready.push_back((id, outcome));
    }

    /// Forwards what children have sent so far without waiting.
    fn poll_ready(&self, running: &mut Running, emit: &Emitter) {
        while let Some(Some((id, update))) = running.runs.next().now_or_never() {
            match update {
                SubagentUpdate::ToParent(message) => {
                    emit.message(message);
                }
                SubagentUpdate::Finished(outcome) => self.finished(running, id, outcome, emit),
                _ => {}
            }
        }
    }

    fn deliver(&self, session: &Session, running: &mut Running, emit: &Emitter) -> Option<Message> {
        let subagents: Vec<_> = running.ready.drain(..).collect();
        let ended_jobs = jobs::take_undelivered(&session.id);
        for job in &ended_jobs {
            emit.message(inline_notice(job_notice(job)));
        }
        delivery(&subagents, &ended_jobs)
    }
}

pub(crate) struct BackgroundDelivery(pub(crate) std::sync::Arc<Background>);
pub(crate) struct BackgroundHold(pub(crate) std::sync::Arc<Background>);

#[async_trait]
impl Operation<Session, GooseEffect> for BackgroundDelivery {
    fn name(&self) -> &'static str {
        OPERATION_NAME
    }

    async fn moim_parts(
        &self,
        session: &Session,
        _conversation: &Conversation,
    ) -> Result<Vec<String>> {
        let running: Vec<String> = jobs::list(&session.id)
            .into_iter()
            .filter(|job| job.state == jobs::JobState::Running)
            .map(|job| {
                format!(
                    "{} `{}` ({})",
                    job.id,
                    job.command,
                    jobs::round_duration(job.runtime())
                )
            })
            .collect();
        if running.is_empty() {
            return Ok(Vec::new());
        }
        Ok(vec![format!(
            "Background jobs still running: {}. You are told when each exits.",
            running.join(", ")
        )])
    }

    async fn finalize_cancellation(
        &self,
        _session: &Session,
        conversation: &Conversation,
        emit: &Emitter,
    ) -> Vec<GooseEffect> {
        let mut running = self.0.running.lock().await;
        self.0.poll_ready(&mut running, emit);
        let mut stopped: Vec<String> = running.ids.drain().collect();
        stopped.sort();
        // Requested but never started (over the concurrency limit) also did not run.
        if let Ok(messages) = messages_since_kickoff(conversation) {
            for id in requested(messages) {
                if !running.started.contains(&id) {
                    stopped.push(id);
                }
            }
        }
        for id in &stopped {
            set_running(id, false);
            running
                .ready
                .push_back((id.clone(), SubagentOutcome::Cancelled));
        }
        // Dropping the streams ends the children; their sessions record the cancellation.
        running.runs = SelectAll::new();
        let subagents: Vec<_> = running.ready.drain(..).collect();
        // Jobs keep running; their outcomes wait for the next turn.
        delivery(&subagents, &[])
            .map(|message| GooseEffect::from(emit.message(message)))
            .into_iter()
            .collect()
    }

    async fn run(
        &self,
        session: &Session,
        conversation: &Conversation,
        emit: &Emitter,
    ) -> Result<OperationResult<GooseEffect>> {
        let messages = messages_since_kickoff(conversation)?;
        let mut running = self.0.running.lock().await;
        self.0
            .start_requested(session, messages, &mut running, emit.cancel_token())
            .await;
        self.0.poll_ready(&mut running, emit);
        if !can_deliver(messages)?
            || (running.ready.is_empty() && !jobs::has_undelivered(&session.id))
        {
            return not_applicable();
        }
        match self.0.deliver(session, &mut running, emit) {
            Some(message) => applied([GooseEffect::from(message)]),
            None => not_applicable(),
        }
    }
}

#[async_trait]
impl Operation<Session, GooseEffect> for BackgroundHold {
    fn name(&self) -> &'static str {
        "agentworks_background_hold"
    }

    async fn run(
        &self,
        session: &Session,
        conversation: &Conversation,
        emit: &Emitter,
    ) -> Result<OperationResult<GooseEffect>> {
        let messages = messages_since_kickoff(conversation)?;
        if !ends_turn(messages) {
            return not_applicable();
        }
        let mut running = self.0.running.lock().await;
        if running.ids.is_empty() {
            return not_applicable();
        }
        loop {
            tokio::select! {
                update = running.runs.next() => match update {
                    Some((_, SubagentUpdate::ToParent(message))) => {
                        emit.message(message);
                    }
                    Some((id, SubagentUpdate::Finished(outcome))) => {
                        self.0.finished(&mut running, id, outcome, emit);
                        self.0.poll_ready(&mut running, emit);
                        break;
                    }
                    Some(_) => {}
                    None => return not_applicable(),
                },
                _ = tokio::time::sleep(HOLD_POLL) => {
                    if !self.0.steer.lock().await.is_empty() {
                        // Steering runs next and adds the message.
                        return applied([]);
                    }
                    if jobs::has_undelivered(&session.id) {
                        break;
                    }
                }
            }
        }
        match self.0.deliver(session, &mut running, emit) {
            Some(message) => applied([GooseEffect::from(message)]),
            None => applied([]),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use rmcp::model::{CallToolResult, ContentBlock, MetaObject};

    fn background_response(id: &str, subagent: &str, background: bool) -> Message {
        let mut meta = MetaObject::new();
        meta.0
            .insert("subagent_session_id".into(), serde_json::json!(subagent));
        meta.0
            .insert(BACKGROUND_META_KEY.into(), serde_json::json!(background));
        Message::user().with_tool_response(
            id,
            Ok(CallToolResult::success(vec![ContentBlock::text("started")]).with_meta(Some(meta))),
        )
    }

    #[test]
    fn only_marked_successful_delegations_are_requested_once() {
        let messages = vec![
            Message::user().with_text("go"),
            background_response("a", "child-a", true),
            background_response("b", "child-b", false),
            background_response("c", "child-a", true),
            background_response("d", "child-d", true),
        ];
        assert_eq!(requested(&messages), vec!["child-a", "child-d"]);
    }

    #[test]
    fn delivery_happens_only_between_model_calls() {
        let prompt = Message::user().with_text("go");
        assert!(can_deliver(std::slice::from_ref(&prompt)).unwrap());
        let reply = Message::assistant().with_text("done");
        assert!(can_deliver(&[prompt.clone(), reply]).unwrap());
        let pending = Message::assistant()
            .with_tool_request("t", Ok(rmcp::model::CallToolRequestParams::new("shell")));
        assert!(!can_deliver(&[prompt.clone(), pending.clone()]).unwrap());
        let tool_result = Message::user().with_tool_response(
            "t",
            Ok(CallToolResult::success(vec![ContentBlock::text("ok")])),
        );
        assert!(can_deliver(&[prompt, pending, tool_result]).unwrap());
    }

    #[test]
    fn delivery_is_agent_only_and_names_what_it_delivered() {
        let mut job = jobs::test_info("s", jobs::JobState::Failed);
        job.exit_code = Some(2);
        let message = delivery(
            &[
                (
                    "child-a".into(),
                    SubagentOutcome::Completed("{\"summary\":\"ok\"}".into()),
                ),
                ("child-b".into(), SubagentOutcome::Cancelled),
            ],
            &[job.clone()],
        )
        .unwrap();
        assert!(!message.is_user_visible());
        assert!(message.is_agent_visible());
        let text = message.as_concat_text();
        assert!(text.contains("Background subagent child-a completed"));
        assert!(text.contains("child-b was cancelled"));
        assert!(text.contains(&format!(
            "Background job {} (`true`) exited with code 2",
            job.id
        )));
        assert_eq!(
            message.metadata.operation_note(OPERATION_NAME, DELIVERED),
            Some(&serde_json::json!(["child-a", "child-b", job.id]))
        );
        assert!(delivery(&[], &[]).is_none());
    }
}
