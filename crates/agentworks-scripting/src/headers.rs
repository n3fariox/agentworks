//! Tool card headers from Starlark `register_tool_header` hooks.
//!
//! The caller runs this tracker on its interpreter thread. Each tool's latest
//! title, kind and `rawInput` are summarized into a bounded `ToolCall` record; when
//! that summary changes, the first matching hook that returns text supplies the
//! header. Headers are display only: they are published as unsequenced
//! `tool_header` events, attached to compacted snapshot events, never stored,
//! and rebuilt from the retained event window after a restart. Without a header
//! the browser shows the harness title.

use agentworks_presentation::tool_call::{ToolCall, header, key};
use agentworks_starlark::engine::{Compiled, Engine};
use serde_json::{Value, json};
use std::collections::{HashMap, HashSet};
use std::sync::{Arc, Mutex};
use tokio::sync::broadcast;

/// Tools remembered per session; the oldest are dropped first.
const MAX_TOOLS_PER_SESSION: usize = 1000;

/// `session -> tool key -> (seq, header)`, read by snapshots.
pub type Headers = Arc<Mutex<HashMap<String, HashMap<String, (u64, String)>>>>;

struct Tool {
    seq: u64,
    call: ToolCall,
    evaluated: Option<Value>,
    parent: Option<(String, String)>,
}

/// Evaluates tool header hooks and caches their bounded display text.
///
/// Scheduling and event persistence belong to the caller. Start with [`Self::new`],
/// install hooks with [`Self::reload`], then feed updates with [`Self::update`].
/// Call [`Self::forget`] when a session is removed.
pub struct HeaderTracker {
    engine: Arc<Engine>,
    scripts: Vec<Arc<Compiled>>,
    tools: HashMap<String, HashMap<String, Tool>>,
    senders: HashMap<String, broadcast::Sender<Value>>,
    /// `session -> (provider, cwd)` for re-evaluation after a reload.
    contexts: HashMap<String, (String, String)>,
    /// Script versions whose failure was already logged.
    failed: HashSet<String>,
    headers: Headers,
}

impl HeaderTracker {
    pub fn new(engine: Arc<Engine>, headers: Headers) -> Self {
        HeaderTracker {
            engine,
            scripts: Vec::new(),
            tools: HashMap::new(),
            senders: HashMap::new(),
            contexts: HashMap::new(),
            failed: HashSet::new(),
            headers,
        }
    }

    /// Apply one ACP tool update; returns a `tool_header` event when the header changed.
    #[allow(clippy::too_many_arguments)]
    pub fn update(
        &mut self,
        session: &str,
        provider: &str,
        cwd: &str,
        seq: u64,
        data: &Value,
        tx: Option<&broadcast::Sender<Value>>,
    ) -> Option<Value> {
        let key = key(data)?;
        if let Some(tx) = tx {
            self.senders.insert(session.to_owned(), tx.clone());
        }
        if !self.contexts.contains_key(session) {
            self.contexts
                .insert(session.to_owned(), (provider.to_owned(), cwd.to_owned()));
        }
        let tools = self.tools.entry(session.to_owned()).or_default();
        let tool = tools.entry(key.clone()).or_insert_with(|| Tool {
            seq,
            call: ToolCall {
                title: None,
                kind: None,
                raw_input: Value::Null,
                label: None,
            },
            evaluated: None,
            parent: None,
        });
        tool.seq = tool.seq.max(seq);
        // Output-only updates cannot change the header.
        let label = data["_meta"]["goose"]["generatedTitle"].as_str();
        let describes = ["title", "kind", "rawInput"]
            .iter()
            .any(|field| !data[field].is_null())
            || label.is_some();
        if !describes && tool.evaluated.is_some() {
            return None;
        }
        if let Some(title) = data["title"].as_str() {
            tool.call.title = Some(title.to_owned());
        }
        if let Some(kind) = data["kind"].as_str() {
            tool.call.kind = Some(kind.to_owned());
        }
        if !data["rawInput"].is_null() {
            tool.call.raw_input = data["rawInput"].clone();
        }
        if let Some(label) = label {
            tool.call.label = Some(label.to_owned());
        }
        if let (Some(acp), Some(parent)) = (
            data["acpSessionId"].as_str(),
            data["parentSessionId"].as_str(),
        ) {
            tool.parent = Some((acp.to_owned(), parent.to_owned()));
        }
        if tools.len() > MAX_TOOLS_PER_SESSION
            && let Some(oldest) = tools
                .iter()
                .min_by_key(|(_, t)| t.seq)
                .map(|(k, _)| k.clone())
        {
            tools.remove(&oldest);
            if let Some(headers) = self.headers.lock().unwrap().get_mut(session) {
                headers.remove(&oldest);
            }
        }
        self.evaluate(session, provider, cwd, &key, data["toolCallId"].as_str()?)
    }

    fn evaluate(
        &mut self,
        session: &str,
        provider: &str,
        cwd: &str,
        key: &str,
        tool_call: &str,
    ) -> Option<Value> {
        let tool = self.tools.get_mut(session)?.get_mut(key)?;
        let summary = tool.call.summary();
        let context = json!({"provider": provider, "cwd": cwd.trim_end_matches('/'), "state": {}});
        if tool.evaluated.as_ref() == Some(&json!([context, summary])) {
            return None;
        }
        tool.evaluated = Some(json!([context, summary]));
        let (seq, parent) = (tool.seq, tool.parent.clone());
        let title = summary["title"].as_str().unwrap_or_default();
        let header = self.scripts.iter().find_map(|script| {
            if !script
                .text_pattern
                .as_ref()
                .is_some_and(|pattern| pattern.is_match(title))
            {
                return None;
            }
            match self.engine.call(script, &context, &summary) {
                Ok((value, _)) => {
                    self.engine.publish_badges(script, &value);
                    value["result"].as_str().and_then(header)
                }
                Err(error) => {
                    if self
                        .failed
                        .insert(format!("{}@{}", script.name, script.hash))
                    {
                        eprintln!("Tool header script failed; using the harness title: {error}");
                    }
                    None
                }
            }
        });
        let mut headers = self.headers.lock().unwrap();
        let session_headers = headers.entry(session.to_owned()).or_default();
        let previous = match &header {
            Some(header) => session_headers.insert(key.to_owned(), (seq, header.clone())),
            None => session_headers.remove(key),
        };
        if previous.map(|(_, h)| h) == header {
            return None;
        }
        let mut data = json!({"toolCallId": tool_call, "header": header});
        if let Some((acp, parent)) = parent {
            data["acpSessionId"] = json!(acp);
            data["parentSessionId"] = json!(parent);
        }
        Some(json!({"kind": "tool_header", "seq": seq, "data": data}))
    }

    /// Re-evaluate every remembered tool after the scripts changed and publish changes.
    pub fn reload(&mut self, scripts: Vec<Arc<Compiled>>) {
        self.scripts = scripts;
        let mut pending = Vec::new();
        for (session, tools) in &mut self.tools {
            for (key, tool) in tools.iter_mut() {
                tool.evaluated = None;
                pending.push((session.clone(), key.clone()));
            }
        }
        for (session, key) in pending {
            let Some((provider, cwd)) = self.contexts.get(&session).cloned() else {
                continue;
            };
            let tool_call = key.rsplit('\u{1f}').next().unwrap_or(&key).to_owned();
            if let Some(event) = self.evaluate(&session, &provider, &cwd, &key, &tool_call)
                && let Some(tx) = self.senders.get(&session)
            {
                let _ = tx.send(event);
            }
        }
    }

    pub fn forget(&mut self, session: &str) {
        self.tools.remove(session);
        self.senders.remove(session);
        self.contexts.remove(session);
        self.headers.lock().unwrap().remove(session);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tracker() -> HeaderTracker {
        let engine = Arc::new(Engine::new().unwrap());
        let script = engine
            .compile_registered("tool_header.star", agentworks_starlark::TOOL_HEADER_SCRIPT)
            .unwrap();
        let mut tracker = HeaderTracker::new(engine, Headers::default());
        tracker.scripts = script.handlers.clone();
        tracker
    }

    #[test]
    fn headers_follow_raw_input_and_publish_only_changes() {
        let mut t = tracker();
        let command =
            "PID=$(ss -ltnp | grep ':4395 ') ; kill -INT $PID; git status --short | wc -l";
        let call =
            json!({"sessionUpdate":"tool_call","toolCallId":"a","title":command,"rawInput":{}});
        // Claude's first event has the command only as its title: keep the title.
        assert!(t.update("s", "claude", "/p", 1, &call, None).is_none());
        let described = json!({"sessionUpdate":"tool_call_update","toolCallId":"a","title":command,
            "rawInput":{"command":command,"description":"Stop stray server"}});
        let event = t.update("s", "claude", "/p", 2, &described, None).unwrap();
        assert_eq!(
            event,
            json!({"kind":"tool_header","seq":2,"data":{"toolCallId":"a","header":"Stop stray server"}})
        );
        let output = json!({"sessionUpdate":"tool_call_update","toolCallId":"a","_meta":{"terminal_output_delta":{"terminal_id":"t","data":"x"}}});
        assert!(
            t.update("s", "claude", "/p", 3, &output, None).is_none(),
            "unchanged input"
        );
        assert_eq!(t.headers.lock().unwrap()["s"]["a"].1, "Stop stray server");
        let plain = json!({"sessionUpdate":"tool_call","toolCallId":"b","title":"ls","rawInput":{"command":"ls"}});
        assert!(
            t.update("s", "codex", "/p", 4, &plain, None).is_none(),
            "the title is already short"
        );
        let codex = json!({"sessionUpdate":"tool_call","toolCallId":"c","title":command,"rawInput":{"command":command}});
        assert_eq!(
            t.update("s", "codex", "/p", 5, &codex, None).unwrap()["data"]["header"],
            "kill -INT $PID +2"
        );
    }

    #[test]
    fn antigravity_tool_summaries_become_headers() {
        let mut t = tracker();
        let call = json!({"sessionUpdate":"tool_call","toolCallId":"a","title":"ls -lh /models && df -h /models",
            "name":"run_command","kind":"execute","rawInput":{"CommandLine":"ls -lh /models && df -h /models",
            "toolSummary":"Verify downloads and disk space"}});
        assert_eq!(
            t.update("s", "antigravity", "/p", 1, &call, None).unwrap()["data"]["header"],
            "Verify downloads and disk space"
        );
        // Calls without a summary keep the harness title.
        let bare = json!({"sessionUpdate":"tool_call","toolCallId":"b","title":"Run manage_task",
            "rawInput":{"Action":"status"}});
        assert!(t.update("s", "antigravity", "/p", 2, &bare, None).is_none());
    }

    #[test]
    fn hermes_mcp_tool_names_become_server_and_tool() {
        let mut t = tracker();
        let call = json!({"sessionUpdate":"tool_call","toolCallId":"a",
            "title":"mcp__editor_agentworks_b2502912__send_message","rawInput":{"to":"orchestrator"}});
        assert_eq!(
            t.update("s", "hermes", "/p", 1, &call, None).unwrap()["data"]["header"],
            "agentworks · send_message"
        );
        // Server names keep their own underscores; other titles are untouched.
        let nested = json!({"sessionUpdate":"tool_call","toolCallId":"b",
            "title":"mcp__editor_my_server_0a1b2c3d__probe_ping","rawInput":{}});
        assert_eq!(
            t.update("s", "hermes", "/p", 2, &nested, None).unwrap()["data"]["header"],
            "my_server · probe_ping"
        );
        let plain = json!({"sessionUpdate":"tool_call","toolCallId":"c","title":"mcp__agentworks__send_message","rawInput":{}});
        assert!(t.update("s", "claude", "/p", 3, &plain, None).is_none());
    }

    #[test]
    fn goose_generated_labels_replace_command_headers() {
        let mut t = tracker();
        let command = "cd /p && cargo test --workspace";
        let call = json!({"sessionUpdate":"tool_call","toolCallId":"a","title":"shell · cd /p && cargo test --workspace",
            "rawInput":{"command":command},"_meta":{"goose":{"toolCall":{"toolName":"shell"}}}});
        assert_eq!(
            t.update("s", "goose", "/p", 1, &call, None).unwrap()["data"]["header"],
            "cargo test --workspace"
        );
        let labelled = json!({"sessionUpdate":"tool_call_update","toolCallId":"a","title":"running workspace tests",
            "_meta":{"goose":{"generatedTitle":"running workspace tests"}}});
        assert_eq!(
            t.update("s", "goose", "/p", 2, &labelled, None).unwrap()["data"]["header"],
            serde_json::Value::Null,
            "the header defers to a title that already is the label"
        );
        assert!(!t.headers.lock().unwrap()["s"].contains_key("a"));
    }

    #[test]
    fn child_tools_are_scoped_and_argv_commands_are_joined() {
        let mut t = tracker();
        let child = json!({"sessionUpdate":"tool_call","toolCallId":"a","title":"bash -lc 'cd /p && cargo test'",
            "rawInput":{"command":["/bin/bash","-lc","cd /p && cargo test"]},"acpSessionId":"child","parentSessionId":"root"});
        let event = t.update("s", "codex", "/p", 1, &child, None).unwrap();
        assert_eq!(
            event["data"],
            json!({"toolCallId":"a","header":"cargo test","acpSessionId":"child","parentSessionId":"root"})
        );
        assert!(t.headers.lock().unwrap()["s"].contains_key("child\u{1f}a"));
        t.reload(Vec::new());
        assert!(
            t.headers.lock().unwrap()["s"].is_empty(),
            "disabled scripts remove headers"
        );
        t.forget("s");
        assert!(t.tools.is_empty());
    }
}
