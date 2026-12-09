//! Project standard v2 terminal/background entities onto the application's views.
//! Wire entities are retained intact; presentation never decides authorization.
use base64::{Engine, engine::general_purpose::STANDARD};
use serde_json::{Value, json};
use std::collections::{BTreeMap, HashMap};

#[derive(Default)]
pub(crate) struct Entities {
    entities: HashMap<(String, String, String), Value>,
    output: HashMap<(String, String), Vec<u8>>,
    refs: HashMap<(String, String), String>,
    background: HashMap<String, Vec<Value>>,
    jobs: BTreeMap<(String, String), Value>,
    replays: HashMap<String, bool>,
}
fn patch(stored: &mut Value, patch: &Value) {
    if !stored.is_object() {
        *stored = json!({});
    }
    if let Some(fields) = patch.as_object() {
        for (key, value) in fields {
            if key == "_meta" && value.is_object() {
                if !stored[key].is_object() {
                    stored[key] = json!({});
                }
                for (k, v) in value.as_object().unwrap() {
                    if v.is_null() {
                        stored[key].as_object_mut().unwrap().remove(k);
                    } else {
                        stored[key][k] = v.clone();
                    }
                }
            } else {
                stored[key] = value.clone();
            }
        }
    }
}
impl Entities {
    pub fn begin_replay(&mut self, owner: &str) {
        self.replays.insert(owner.into(), false);
    }

    pub fn cancel(&self, owner: &str, job: &str) -> Option<(&'static str, Value)> {
        let item = self.jobs.get(&(owner.into(), job.into()))?;
        if item["canStop"] != true {
            return None;
        }
        let (kind, id) = job.split_once(':')?;
        let (method, field) = match kind {
            "terminal" => ("terminal/cancel", "terminalId"),
            "tool_call" => ("tool_call/cancel", "toolCallId"),
            _ => return None,
        };
        Some((method, json!({"sessionId":owner,field:id})))
    }
    pub fn project(&mut self, params: Value) -> Vec<Value> {
        let Some(owner) = params["sessionId"].as_str().map(str::to_owned) else {
            return vec![params];
        };
        let u = &params["update"];
        let kind = u["sessionUpdate"].as_str().unwrap_or("");
        let mut result = vec![params.clone()];
        if kind == "replay_complete" && self.replays.contains_key(&owner) {
            self.replays.insert(owner.clone(), true);
        }
        if kind == "subagent_update"
            && self.replays.contains_key(&owner)
            && let Some(child) = u["sessionId"].as_str()
        {
            self.replays.insert(child.into(), false);
        }
        if kind == "state_update" && self.replays.get(&owner) == Some(&true) {
            self.replays.remove(&owner);
        }

        if kind == "tool_call_update"
            && let Some(id) = u["toolCallId"].as_str()
        {
            let stored = self
                .entities
                .entry((owner.clone(), "tool_call".into(), id.into()))
                .or_insert(json!({}));
            patch(stored, u);
            if let Some(content) = u["content"].as_array() {
                self.refs
                    .retain(|(session, _), tool| session != &owner || tool != id);
                for terminal in content
                    .iter()
                    .filter(|c| c["type"] == "terminal")
                    .filter_map(|c| c["terminalId"].as_str())
                {
                    self.refs
                        .insert((owner.clone(), terminal.into()), id.into());
                }
            }
        }
        if matches!(kind, "terminal_update" | "terminal_output_chunk")
            && let Some(id) = u["terminalId"].as_str()
        {
            let stored = self
                .entities
                .entry((owner.clone(), "terminal".into(), id.into()))
                .or_insert(json!({}));
            if kind == "terminal_update" {
                patch(stored, u);
            }
            let pending = self.output.entry((owner.clone(), id.into())).or_default();
            let data = if kind == "terminal_output_chunk" {
                u["data"].as_str()
            } else {
                u["output"]["data"].as_str()
            };
            let mut decoded = None;
            if let Some(data) = data.and_then(|d| STANDARD.decode(d).ok()) {
                if kind == "terminal_update" {
                    pending.clear();
                }
                pending.extend(data);
                // Withhold an incomplete trailing code point until the next chunk.
                let text = String::from_utf8_lossy(pending);
                let incomplete = std::str::from_utf8(pending)
                    .err()
                    .filter(|e| e.error_len().is_none())
                    .map(|e| pending.len() - e.valid_up_to())
                    .unwrap_or(0);
                let count = pending.len() - incomplete;
                decoded = Some(if incomplete == 0 {
                    text.into_owned()
                } else {
                    String::from_utf8_lossy(&pending[..count]).into_owned()
                });
                pending.drain(..count);
            } else if kind == "terminal_update" && u.get("output").is_some_and(Value::is_null) {
                pending.clear();
                decoded = Some(String::new());
            }
            let tool = self
                .refs
                .get(&(owner.clone(), id.into()))
                .cloned()
                .unwrap_or_else(|| format!("terminal:{id}"));
            let mut view = json!({"sessionUpdate":"tool_call_update","toolCallId":tool,"acpProtocolVersion":2,"_meta":{}});
            if !self.refs.contains_key(&(owner.clone(), id.into())) {
                view["title"] = stored.get("command").cloned().unwrap_or(json!("Terminal"));
                view["kind"] = json!("execute");
            }
            if let Some(text) = decoded {
                view["_meta"][if kind == "terminal_output_chunk" {
                    "terminal_output_delta"
                } else {
                    "terminal_output"
                }] = json!({"terminal_id":id,"data":text});
            }
            if u.get("exitStatus").is_some_and(Value::is_null) {
                view["_meta"]["terminal_exit"] = Value::Null;
            }
            if let Some(exit) = u.get("exitStatus").filter(|v| v.is_object()) {
                view["_meta"]["terminal_exit"] =
                    json!({"terminal_id":id,"exit_code":exit["exitCode"],"signal":exit["signal"]});
            }
            if data.is_some() || u.get("output").is_some() || u.get("exitStatus").is_some() {
                result.push(json!({"sessionId":owner,"update":view}));
            }
        }
        if kind == "state_update"
            && let Some(items) = u["background"].as_array()
        {
            self.background.insert(owner.clone(), items.clone());
        }
        if matches!(
            kind,
            "state_update" | "tool_call_update" | "terminal_update"
        ) {
            self.sync_jobs(&owner, &mut result);
        }
        result
    }
    fn sync_jobs(&mut self, owner: &str, result: &mut Vec<Value>) {
        if self.replays.contains_key(owner) {
            return;
        }
        let Some(items) = self.background.get(owner) else {
            return;
        };
        let mut current = BTreeMap::new();
        for item in items {
            let Some(kind) = item["type"]
                .as_str()
                .filter(|k| matches!(*k, "terminal" | "tool_call"))
            else {
                continue;
            };
            let Some(id) = item[if kind == "terminal" {
                "terminalId"
            } else {
                "toolCallId"
            }]
            .as_str() else {
                continue;
            };
            let entity = self
                .entities
                .get(&(owner.into(), kind.into(), id.into()))
                .cloned()
                .unwrap_or_default();
            let details = &entity["_meta"]["agentworks.task"];
            let state = if kind == "terminal" {
                if entity["exitStatus"].is_object() {
                    if entity["exitStatus"]["signal"].is_string() {
                        "stopped"
                    } else if entity["exitStatus"]["exitCode"]
                        .as_u64()
                        .is_some_and(|n| n != 0)
                    {
                        "failed"
                    } else {
                        "completed"
                    }
                } else {
                    "running"
                }
            } else {
                match entity["status"].as_str() {
                    Some("completed") => "completed",
                    Some("failed") => "failed",
                    Some("cancelled") => "stopped",
                    _ => "running",
                }
            };
            let state = details["state"]
                .as_str()
                .filter(|s| {
                    matches!(
                        *s,
                        "running" | "paused" | "completed" | "failed" | "stopped"
                    )
                })
                .unwrap_or(state);
            let name = details["name"]
                .as_str()
                .or(entity["title"].as_str())
                .or(entity["command"].as_str())
                .unwrap_or("Background task");
            let mut job = json!({"acpProtocolVersion":2,"asyncTaskId":format!("{kind}:{id}"),"name":name,"state":state,
                "canStop":entity["capabilities"]["cancel"].is_object() && !matches!(state,"completed"|"failed"|"stopped"),"showInTranscript":true});
            for key in [
                "taskType",
                "showInTranscript",
                "toolCallId",
                "outputFilePath",
                "summary",
                "description",
                "usage",
                "lastToolName",
            ] {
                if let Some(v) = details.get(key).filter(|v| !v.is_null()) {
                    job[key] = v.clone();
                }
            }
            if kind == "terminal"
                && job["toolCallId"].is_null()
                && let Some(tool) = self.refs.get(&(owner.into(), id.into()))
            {
                job["toolCallId"] = json!(tool);
            }
            current.insert((owner.into(), format!("{kind}:{id}")), job);
        }
        for (key, old) in self
            .jobs
            .iter()
            .filter(|((session, _), _)| session == owner)
        {
            if !current.contains_key(key)
                && !matches!(
                    old["state"].as_str(),
                    Some("completed" | "failed" | "stopped")
                )
            {
                let mut ended = old.clone();
                ended["state"] = json!("stopped");
                ended["sessionUpdate"] = json!("async_task_state_update");
                result.push(json!({"sessionId":owner,"update":ended}));
            }
        }
        for (key, job) in &current {
            let old = self.jobs.get(key);
            if old == Some(job) {
                continue;
            }
            let mut view = job.clone();
            view["sessionUpdate"] = json!(if old.is_none() {
                "async_task_spawned"
            } else if old.is_some_and(|old| old["state"] != job["state"]) {
                "async_task_state_update"
            } else {
                "async_task_progress"
            });
            result.push(json!({"sessionId":owner,"update":view}));
            if old.is_none() && job["state"] != "running" {
                let mut state = job.clone();
                state["sessionUpdate"] = json!("async_task_state_update");
                result.push(json!({"sessionId":owner,"update":state}));
            }
        }
        self.jobs.retain(|(session, _), _| session != owner);
        self.jobs.extend(current);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    fn event(owner: &str, update: Value) -> Value {
        json!({"sessionId":owner,"update":update})
    }
    #[test]
    fn terminals_preserve_utf8_and_replace_output_without_changing_the_tool_status() {
        let mut entities = Entities::default();
        entities.project(event("root",json!({"sessionUpdate":"tool_call_update","toolCallId":"t","status":"completed","content":[{"type":"terminal","terminalId":"term"}]})));
        let bytes = "🚀".as_bytes();
        for part in [&bytes[..2], &bytes[2..]] {
            let updates = entities.project(event("root",json!({"sessionUpdate":"terminal_output_chunk","terminalId":"term","data":STANDARD.encode(part)})));
            let tool = &updates[1]["update"];
            assert_eq!(tool["toolCallId"], "t");
            assert!(tool.get("status").is_none());
        }
        let updates = entities.project(event("root",json!({"sessionUpdate":"terminal_update","terminalId":"term","output":{"data":STANDARD.encode("new")},"exitStatus":{"exitCode":0}})));
        assert_eq!(
            updates[1]["update"]["_meta"]["terminal_output"]["data"],
            "new"
        );
        assert_eq!(
            updates[1]["update"]["_meta"]["terminal_exit"]["exit_code"],
            0
        );
        let cleared = entities.project(event(
            "root",
            json!({"sessionUpdate":"terminal_update","terminalId":"term","output":null}),
        ));
        assert_eq!(cleared[1]["update"]["_meta"]["terminal_output"]["data"], "");
    }
    #[test]
    fn job_controls_follow_current_capabilities_and_session_ownership() {
        let mut entities = Entities::default();
        entities.project(event("root",json!({"sessionUpdate":"terminal_update","terminalId":"term","command":"build","capabilities":{"cancel":{}}})));
        let updates = entities.project(event("root",json!({"sessionUpdate":"state_update","state":"idle","background":[{"type":"terminal","terminalId":"term"}]})));
        assert_eq!(updates[1]["update"]["sessionUpdate"], "async_task_spawned");
        let (method, target) = entities.cancel("root", "terminal:term").unwrap();
        assert_eq!(method, "terminal/cancel");
        assert_eq!(target, json!({"sessionId":"root","terminalId":"term"}));
        assert!(entities.cancel("other", "terminal:term").is_none());
        // Omitted background leaves the last snapshot intact; repeated snapshots do not spawn again.
        assert_eq!(
            entities
                .project(event(
                    "root",
                    json!({"sessionUpdate":"state_update","state":"idle"})
                ))
                .len(),
            1
        );
        entities.project(event(
            "root",
            json!({"sessionUpdate":"terminal_update","terminalId":"term","capabilities":null}),
        ));
        assert!(entities.cancel("root", "terminal:term").is_none());
        let updates = entities.project(event("root",json!({"sessionUpdate":"terminal_update","terminalId":"term","exitStatus":{"signal":"SIGTERM"}})));
        assert_eq!(updates.last().unwrap()["update"]["state"], "stopped");
        assert_eq!(
            updates.last().unwrap()["update"]["sessionUpdate"],
            "async_task_state_update"
        );
        let updates = entities.project(event(
            "root",
            json!({"sessionUpdate":"state_update","state":"idle","background":[]}),
        ));
        assert_eq!(updates.len(), 1);
        assert!(entities.cancel("root", "terminal:term").is_none());
    }
    #[test]
    fn historical_terminal_exits_do_not_end_live_jobs_and_paused_work_can_stop() {
        let mut entities = Entities::default();
        entities.project(event("root",json!({"sessionUpdate":"terminal_update","terminalId":"t","capabilities":{"cancel":{}}})));
        let live = json!({"sessionUpdate":"state_update","state":"idle","background":[{"type":"terminal","terminalId":"t"}]});
        entities.project(event("root", live.clone()));
        entities.begin_replay("root");
        let historical = entities.project(event(
            "root",
            json!({"sessionUpdate":"terminal_update","terminalId":"t","exitStatus":{"exitCode":0}}),
        ));
        assert!(
            !historical
                .iter()
                .any(|e| e["update"]["sessionUpdate"] == "async_task_state_update")
        );
        entities.project(event("root", json!({"sessionUpdate":"replay_complete"})));
        entities.project(event("root",json!({"sessionUpdate":"terminal_update","terminalId":"t","exitStatus":null,"capabilities":{"cancel":{}}})));
        let snapshot = entities.project(event("root", live));
        assert!(
            !snapshot
                .iter()
                .any(|e| e["update"]["sessionUpdate"] == "async_task_state_update")
        );
        assert!(entities.cancel("root", "terminal:t").is_some());
        let paused = entities.project(event("root",json!({"sessionUpdate":"terminal_update","terminalId":"t","_meta":{"agentworks.task":{"state":"paused"}}})));
        assert_eq!(
            paused.last().unwrap()["update"]["sessionUpdate"],
            "async_task_state_update"
        );
        assert_eq!(paused.last().unwrap()["update"]["state"], "paused");
        assert!(entities.cancel("root", "terminal:t").is_some());
    }

    #[test]
    fn metadata_patches_and_unknown_background_do_not_authorize_controls() {
        let mut entities = Entities::default();
        entities.project(event("root",json!({"sessionUpdate":"tool_call_update","toolCallId":"work","title":"Work","capabilities":{"cancel":{}},"_meta":{"keep":1,"remove":2}})));
        entities.project(event("root",json!({"sessionUpdate":"tool_call_update","toolCallId":"work","_meta":{"remove":null,"new":3}})));
        assert_eq!(
            entities.entities[&("root".into(), "tool_call".into(), "work".into())]["_meta"],
            json!({"keep":1,"new":3})
        );
        let updates = entities.project(event("root",json!({"sessionUpdate":"state_update","state":"idle","background":[{"type":"_future","id":"unknown"},{"type":"tool_call","toolCallId":"work"}]})));
        assert_eq!(updates.len(), 2);
        assert_eq!(
            entities.cancel("root", "tool_call:work").unwrap().0,
            "tool_call/cancel"
        );
        assert!(entities.cancel("root", "_future:unknown").is_none());
    }
}
