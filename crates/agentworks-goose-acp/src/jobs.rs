//! Report Goose background shell jobs as AIR async tasks, and stop them on request.
use super::*;
use goose::agents::agentworks_jobs::{self as jobs, JobEvent, JobInfo, JobState};
use std::collections::HashMap;
use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, Ordering};

const NAME_CHARS: usize = 80;

fn negotiated(p: &Value) -> bool {
    let air = &p["clientCapabilities"]["_meta"]["jetbrains"]["air"];
    air["version"].as_u64().is_some_and(|v| v >= 1)
        && air["capabilities"]
            .as_array()
            .is_some_and(|caps| caps.iter().any(|v| v == "asyncTasks"))
}

fn name(command: &str) -> String {
    let line = command.split_whitespace().collect::<Vec<_>>().join(" ");
    if line.chars().count() <= NAME_CHARS {
        return line;
    }
    let mut short: String = line.chars().take(NAME_CHARS - 1).collect();
    short.push('…');
    short
}

fn spawned(job: &JobInfo) -> Value {
    let mut update = json!({"sessionUpdate":"async_task_spawned","asyncTaskId":job.id,
        "name":name(&job.command),"description":job.command,"taskType":"shell",
        "showInTranscript":false,"canStop":true,
        "outputFilePath":job.output_path.to_string_lossy()});
    if let Some(call) = &job.tool_call_id {
        update["toolCallId"] = json!(call);
    }
    update
}

fn backgrounded(call: &str) -> Value {
    json!({"sessionUpdate":"tool_call_update","toolCallId":call,
        "_meta":{"jetbrains":{"air":{"version":1,"asyncTasks":{"backgrounded":true}}}}})
}

fn finished(job: &JobInfo) -> Value {
    let state = match job.state {
        JobState::Completed => "completed",
        JobState::Failed => "failed",
        JobState::Stopped => "stopped",
        JobState::Running => "running",
    };
    let mut update = json!({"sessionUpdate":"async_task_state_update","asyncTaskId":job.id,
        "state":state,"summary":format!("{} {}", job.id, job.outcome())});
    if let Some(call) = &job.tool_call_id {
        update["toolCallId"] = json!(call);
    }
    update
}

pub(crate) struct Jobs {
    enabled: AtomicBool,
    client: Arc<OnceLock<ConnectionTo<Client>>>,
    /// Updates for jobs whose launching tool call the client has not yet seen finish,
    /// keyed by (session, tool call). Goose's own tool updates travel through the
    /// bridge, so sending these after that call's final update keeps the tool card
    /// before the job that it started.
    held: Mutex<HashMap<(String, String), Vec<Value>>>,
}

impl Jobs {
    pub fn new(client: Arc<OnceLock<ConnectionTo<Client>>>) -> Self {
        Self {
            enabled: AtomicBool::new(false),
            client,
            held: Mutex::default(),
        }
    }

    /// Advertises async tasks back only to a client that asked for them.
    pub fn negotiate(&self, p: &Value, result: &mut Value) {
        let enabled = negotiated(p);
        self.enabled.store(enabled, Ordering::Relaxed);
        if enabled {
            result["_meta"]["jetbrains"] =
                json!({"air":{"version":1,"capabilities":["asyncTasks"]}});
        }
    }

    fn send(&self, session: &str, update: Value) {
        let result = self
            .client
            .get()
            .ok_or_else(|| failure("ACP client is not connected"))
            .and_then(|client| {
                client.send_notification(message(
                    "session/update",
                    json!({"sessionId":session,"update":update}),
                ))
            });
        if let Err(error) = result {
            eprintln!("agentworks Goose background job notification: {error}");
        }
    }

    pub fn observe(&self, event: JobEvent<'_>) {
        if !self.enabled.load(Ordering::Relaxed) {
            return;
        }
        let (job, updates) = match event {
            JobEvent::Started(job) => {
                let mut updates = vec![spawned(job)];
                if let Some(call) = &job.tool_call_id {
                    updates.push(backgrounded(call));
                }
                (job, updates)
            }
            JobEvent::Finished(job) => (job, vec![finished(job)]),
        };
        if let Some(call) = &job.tool_call_id {
            let mut held = self.held.lock().unwrap();
            let key = (job.session_id.clone(), call.clone());
            if let JobEvent::Started(_) = event {
                held.entry(key).or_default().extend(updates);
                return;
            }
            if let Some(waiting) = held.get_mut(&key) {
                waiting.extend(updates);
                return;
            }
        }
        for update in updates {
            self.send(&job.session_id, update);
        }
    }

    /// Called after forwarding each Goose notification: a finished tool call
    /// releases the job updates it was holding.
    pub fn forwarded(&self, params: &Value) {
        let update = &params["update"];
        if update["sessionUpdate"] != "tool_call_update"
            || !matches!(update["status"].as_str(), Some("completed" | "failed"))
        {
            return;
        }
        let (Some(session), Some(call)) =
            (params["sessionId"].as_str(), update["toolCallId"].as_str())
        else {
            return;
        };
        let released = self
            .held
            .lock()
            .unwrap()
            .remove(&(session.to_owned(), call.to_owned()));
        for update in released.into_iter().flatten() {
            self.send(session, update);
        }
    }

    /// `_session/async_task/stop`: stops one job owned by the root session or by one
    /// of its subagents.
    pub async fn stop(&self, sessions: &SessionManager, p: &Value) -> Result<Value> {
        let root = field(p, "sessionId")?;
        let id = field(p, "asyncTaskId")?;
        if !self.enabled.load(Ordering::Relaxed) {
            return Ok(json!({"stopped":false}));
        }
        let Some(job) = jobs::get(id) else {
            return Ok(json!({"stopped":false}));
        };
        let owned = job.session_id == root
            || sessions
                .get_session(&job.session_id, false)
                .await
                .is_ok_and(|session| session.parent_session_id.as_deref() == Some(root));
        if !owned {
            return Ok(json!({"stopped":false}));
        }
        Ok(json!({"stopped":jobs::stop(id)}))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;
    use std::time::Instant;

    fn job(state: JobState, code: Option<i32>) -> JobInfo {
        JobInfo {
            id: "job-1".into(),
            session_id: "root".into(),
            tool_call_id: Some("call-1".into()),
            command: "npm   run\ndev".into(),
            output_path: PathBuf::from("/tmp/job-1.log"),
            state,
            exit_code: code,
            started: Instant::now(),
            ended: None,
        }
    }

    #[test]
    fn negotiation_requires_versioned_async_tasks() {
        let jobs = Jobs::new(Arc::default());
        let mut result = json!({});
        jobs.negotiate(&json!({"clientCapabilities":{}}), &mut result);
        assert!(result.get("_meta").is_none());
        jobs.negotiate(
            &json!({"clientCapabilities":{"_meta":{"jetbrains":{"air":{"version":1,"capabilities":["asyncTasks"]}}}}}),
            &mut result,
        );
        assert_eq!(
            result["_meta"]["jetbrains"]["air"]["capabilities"],
            json!(["asyncTasks"])
        );
    }

    #[test]
    fn job_updates_use_the_air_task_format() {
        let started = spawned(&job(JobState::Running, None));
        assert_eq!(started["sessionUpdate"], "async_task_spawned");
        assert_eq!(started["name"], "npm run dev");
        assert_eq!(started["taskType"], "shell");
        assert_eq!(started["canStop"], true);
        assert_eq!(started["toolCallId"], "call-1");
        assert_eq!(started["outputFilePath"], "/tmp/job-1.log");
        let ended = finished(&job(JobState::Failed, Some(2)));
        assert_eq!(ended["state"], "failed");
        assert_eq!(ended["summary"], "job-1 exited with code 2");
        assert_eq!(finished(&job(JobState::Stopped, None))["state"], "stopped");
        assert_eq!(name(&"x".repeat(200)).chars().count(), NAME_CHARS);
    }

    #[test]
    fn job_updates_wait_for_their_tool_call_to_finish() {
        let jobs = Jobs::new(Arc::default());
        jobs.enabled.store(true, Ordering::Relaxed);
        let running = job(JobState::Running, None);
        jobs.observe(JobEvent::Started(&running));
        jobs.observe(JobEvent::Finished(&job(JobState::Completed, Some(0))));
        let key = ("root".to_owned(), "call-1".to_owned());
        assert_eq!(jobs.held.lock().unwrap()[&key].len(), 3);
        // Another session's call with the same ID releases nothing.
        jobs.forwarded(&json!({"sessionId":"child","update":{"sessionUpdate":"tool_call_update","toolCallId":"call-1","status":"completed"}}));
        assert!(jobs.held.lock().unwrap().contains_key(&key));
        // Without a connected client the release is attempted and logged.
        jobs.forwarded(&json!({"sessionId":"root","update":{"sessionUpdate":"tool_call_update","toolCallId":"call-1","status":"completed"}}));
        assert!(jobs.held.lock().unwrap().is_empty());
    }
}
