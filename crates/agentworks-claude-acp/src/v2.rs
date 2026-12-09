//! Native task lifecycle rendered as standard ACP v2 entities and controls.
use super::*;

impl Job {
    pub(super) fn publish_v2(
        &mut self,
        task: &str,
        changes: &[Value],
        cx: &AgentConnection,
    ) -> Result<()> {
        if !self.announced || changes.is_empty() {
            return Ok(());
        }
        let shell = self.task_type == "shell";
        let entity = self
            .entity
            .get_or_insert_with(|| {
                if shell {
                    self.tool.clone().unwrap_or_else(|| format!("task:{task}"))
                } else {
                    format!("task:{task}")
                }
            })
            .clone();
        let ended = terminal(&self.state);
        let mut event = if shell {
            json!({"sessionUpdate":"terminal_update","terminalId":entity,
                "capabilities":if ended || self.stopping || cx.is_replay() {Value::Null} else {json!({"cancel":{}})}})
        } else {
            json!({"sessionUpdate":"tool_call_update","toolCallId":entity,"title":self.name,
                "kind":"other","status":match self.state.as_str() {"completed"=>"completed","failed"=>"failed","stopped"=>"cancelled",_=>"in_progress"},
                "capabilities":if ended || self.stopping || cx.is_replay() {Value::Null} else {json!({"cancel":{}})}})
        };
        // Optional presentation metadata; identity and cancellation use standard fields.
        let mut details = json!({"name":self.name,"taskType":self.task_type,"state":self.state,
            "showInTranscript":self.transcript,"toolCallId":self.tool,"outputFilePath":self.output});
        for change in changes {
            for key in ["summary", "description", "usage", "lastToolName"] {
                if let Some(value) = change.get(key) {
                    details[key] = value.clone();
                }
            }
        }
        event["_meta"] = json!({"agentworks.task":details});
        if shell && ended {
            event["exitStatus"] = if self.state == "stopped" {
                json!({"signal":"SIGTERM"})
            } else {
                json!({})
            };
        }
        update(cx, &self.owner, event)?;
        cx.background(
            &self.owner,
            &format!("task:{task}"),
            if ended {
                None
            } else {
                Some(if shell {
                    json!({"type":"terminal","terminalId":entity})
                } else {
                    json!({"type":"tool_call","toolCallId":entity})
                })
            },
        )
    }
}

impl Bridge {
    pub(super) async fn cancel_entity(
        &self,
        method: &str,
        p: &Value,
        cx: &AgentConnection,
    ) -> Result<Value> {
        let owner = field(p, "sessionId")?;
        let entity = field(
            p,
            if method == "terminal/cancel" {
                "terminalId"
            } else {
                "toolCallId"
            },
        )?;
        // Search only the session that owns the entity, including a native child.
        let sessions = self
            .sessions
            .lock()
            .unwrap()
            .values()
            .cloned()
            .collect::<Vec<_>>();
        let mut target = None;
        for session in sessions {
            let task = {
                let mut state = session.state.lock().unwrap();
                state
                    .jobs
                    .iter_mut()
                    .find(|(_, job)| {
                        job.owner == owner
                            && job.entity.as_deref() == Some(entity)
                            && (job.task_type == "shell") == (method == "terminal/cancel")
                            && job.announced
                            && !job.stopping
                            && !terminal(&job.state)
                    })
                    .map(|(id, job)| {
                        job.stopping = true;
                        id.clone()
                    })
            };
            if let Some(task) = task {
                target = Some((session, task));
                break;
            }
        }
        let (session, task) = target
            .ok_or_else(|| invalid("Entity is unknown, has exited, or cannot be cancelled"))?;
        let result = session.control("stop_task", json!({"task_id":task})).await;
        if let Err(error) = result {
            if let Some(job) = session.state.lock().unwrap().jobs.get_mut(&task) {
                job.stopping = false;
            }
            return Err(error);
        }
        // Acceptance does not prove the native process exited. Its task event or
        // live-task snapshot will flush output, report exit, and remove membership.
        session.with_job(&task, cx, |job| {
            if terminal(&job.state) {
                vec![]
            } else {
                vec![json!({})]
            }
        })?;
        Ok(json!({}))
    }
}
