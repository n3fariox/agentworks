//! ACP v1/v2 bridge to the native Claude Code CLI. Each ACP session runs one
//! `claude` process speaking the stream-json control protocol; Claude owns the agent
//! loop, permission policy and transcripts. History is read from those transcripts.
use agent_client_protocol::{Agent, Client, ConnectTo, ConnectionTo, Error, Stdio, UntypedMessage};
use agentworks_acp::{AgentConnection, AgentProtocol, wire};
use serde_json::{Map, Value, json};
use std::{
    collections::{HashMap, HashSet},
    path::{Path, PathBuf},
    process::Stdio as ProcessStdio,
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, AtomicU64, Ordering},
    },
    time::Duration,
};
use tokio::{
    io::{AsyncBufReadExt, AsyncWriteExt, BufReader},
    process::{Child, ChildStdin, ChildStdout, Command},
    sync::{Mutex as AsyncMutex, oneshot},
};

type Result<T> = std::result::Result<T, Error>;
type Reply = oneshot::Sender<Result<Value>>;

fn failure(message: impl ToString) -> Error {
    Error::internal_error().data(message.to_string())
}
fn invalid(message: &str) -> Error {
    Error::invalid_params().data(message.to_owned())
}
fn field<'a>(v: &'a Value, key: &str) -> Result<&'a str> {
    v[key]
        .as_str()
        .ok_or_else(|| invalid(&format!("Missing {key}")))
}
fn message(method: &str, params: Value) -> UntypedMessage {
    UntypedMessage {
        method: method.into(),
        params,
    }
}
fn update(cx: &AgentConnection, id: &str, update: Value) -> Result<()> {
    cx.send_notification(message(
        "session/update",
        json!({"sessionId":id,"update":update}),
    ))
}
fn name_values(values: &Value) -> Map<String, Value> {
    values
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|v| Some((v["name"].as_str()?.into(), v["value"].clone())))
        .collect()
}
/// The cwd followed by any extra workspace roots, all absolute.
fn workspace_roots(p: &Value) -> Result<Vec<String>> {
    let mut roots = vec![field(p, "cwd")?.to_owned()];
    let extra = p
        .get("additionalDirectories")
        .or_else(|| p["_meta"].get("additionalRoots"));
    for root in extra.and_then(Value::as_array).into_iter().flatten() {
        let root = root
            .as_str()
            .ok_or_else(|| invalid("Workspace roots must be paths"))?;
        if !roots.iter().any(|r| r == root) {
            roots.push(root.into());
        }
    }
    if roots.iter().any(|r| !Path::new(r).is_absolute()) {
        return Err(invalid("Workspace roots must be absolute"));
    }
    Ok(roots)
}

/// Built-in Claude Code commands hidden over ACP (same list as upstream).
/// User/project/plugin/MCP commands of the same name are kept unless Claude Code
/// marks the row `builtin: true`.
const HIDDEN_BUILT_IN_COMMANDS: &[&str] = &[
    "clear",
    "agents",
    "__remote-workflow",
    "workflow-launch-exec",
    "heapdump",
    "extra-usage",
    "design-consent",
    "design-revoke",
    "auto-mode-setup",
    "fast",
    "color",
    "doctor",
    "focus",
    "reload-plugins",
];
mod v2;

const PAGE: usize = 1000;
const OUTPUT_POLL_INTERVAL: Duration = Duration::from_millis(500);
const TAIL_READ_BYTES: usize = 256 * 1024;
const TAIL_MAX_BACKLOG_BYTES: u64 = 1024 * 1024;

#[derive(Default)]
struct State {
    models: Vec<Value>,
    model: String,
    mode: String,
    effort: String,
    allow_bypass: bool,
    commands: Vec<Value>,
    terminal_commands: HashSet<String>,
    turn: Option<Turn>,
    closed: bool,
    /// Tool uses by id, for presenting their results and permission requests.
    tools: HashMap<String, Value>,
    /// Tool calls shown without a result yet, closed when the turn ends.
    open: Vec<String>,
    /// API message ids whose text arrived as stream deltas.
    streamed: HashSet<String>,
    message_id: Option<String>,
    delivered: bool,
    used: Option<u64>,
    /// Prompt tokens of the streaming message; output tokens are added as they grow.
    prompt_tokens: u64,
    size: u64,
    last_model: Option<String>,
    last_error: Option<String>,
    /// TaskCreate/TaskUpdate state published as the ACP plan.
    tasks: Vec<(String, Value)>,
    /// Agent tool calls by id; their subagent's output is shown in the parent card.
    agents: HashMap<String, SubAgent>,
    /// The CLI reports idle; turns then end there, after any background subagents.
    state_events: bool,
    /// Claude's other background tasks (AIR asyncTasks) by task id; they outlive turns.
    jobs: HashMap<String, Job>,
    /// Live `get_task_output` polls for foreground Bash/PowerShell commands, by tool_use_id.
    fg_polls: HashMap<String, Arc<ForegroundPoll>>,
    /// Active background Bash/PowerShell terminal output tails, by task_id.
    bg_tails: HashMap<String, BgTail>,
    /// Task IDs that already ended, so late tool results do not leave terminals open.
    ended_tasks: HashSet<String>,
    /// Failed/unauthenticated MCP servers already reported in this session (name -> detail).
    warned_mcp: HashMap<String, String>,
    /// The compaction Claude reports as running.
    compacting: Option<String>,
    /// The finished compaction whose summary is the next user message.
    compacted: Option<String>,
}
struct Turn {
    cancelled: bool,
    /// The CLI went busy for this prompt, so its next idle ends it.
    running: bool,
    /// The latest `result`; a held turn may see several before idle.
    outcome: Option<Result<Value>>,
    done: Reply,
}
#[derive(Default)]
struct SubAgent {
    prompt: Option<String>,
    log: String,
    background: bool,
    done: bool,
    /// The ACP session showing the Agent tool call (the root, or a parent subagent).
    owner: String,
    /// The announced native ACP child session, when the client supports them.
    child: Option<String>,
    /// The child was reported idle.
    ended: bool,
}
/// A background task that is not a subagent, such as a backgrounded Bash command.
#[derive(Default)]
struct Job {
    name: String,
    task_type: String,
    tool: Option<String>,
    output: Option<String>,
    /// The output path the client was given.
    sent_output: Option<String>,
    /// The ACP session of the tool call that started it.
    owner: String,
    transcript: bool,
    /// Reported to the client; a task that stays in the foreground never is.
    announced: bool,
    /// running, paused, or a terminal state.
    state: String,
    /// Ended because background_tasks_changed omitted it; a late terminal event corrects it.
    by_level: bool,
    stopping: bool,
    /// Stable entity announced for this task on v2.
    entity: Option<String>,
}
fn terminal(state: &str) -> bool {
    matches!(state, "completed" | "failed" | "stopped")
}
fn job_state(status: &str) -> Option<&'static str> {
    match status {
        "pending" | "running" => Some("running"),
        "paused" => Some("paused"),
        "completed" => Some("completed"),
        "failed" => Some("failed"),
        "killed" | "cancelled" | "stopped" => Some("stopped"),
        _ => None,
    }
}
fn nonblank(v: &Value) -> Option<&str> {
    v.as_str().map(str::trim).filter(|s| !s.is_empty())
}
impl Job {
    fn new(owner: &str) -> Self {
        Job {
            name: "Background task".into(),
            task_type: "task".into(),
            owner: owner.into(),
            transcript: true,
            state: "running".into(),
            ..Default::default()
        }
    }
    /// The spawn, once, followed by its state if it already ended.
    fn spawn(&mut self, id: &str) -> Vec<Value> {
        if self.announced {
            return vec![];
        }
        self.announced = true;
        self.sent_output = self.output.clone();
        let mut spawn = json!({"sessionUpdate":"async_task_spawned","asyncTaskId":id,"name":self.name,"taskType":self.task_type,"description":self.name,"showInTranscript":self.transcript,"canStop":true});
        if let Some(output) = &self.output {
            spawn["outputFilePath"] = json!(output);
        }
        if let Some(tool) = &self.tool {
            spawn["toolCallId"] = json!(tool);
        }
        let mut updates = vec![spawn];
        if self.state != "running" {
            updates.push(self.state_update(id, None));
        }
        updates
    }
    fn state_update(&mut self, id: &str, summary: Option<&str>) -> Value {
        let mut update =
            json!({"sessionUpdate":"async_task_state_update","asyncTaskId":id,"state":self.state});
        if let Some(summary) = summary {
            update["summary"] = json!(summary);
        }
        self.output_change(&mut update);
        update
    }
    fn output_change(&mut self, update: &mut Value) {
        if self.output.is_some() && self.output != self.sent_output {
            update["outputFilePath"] = json!(self.output);
            self.sent_output = self.output.clone();
        }
    }
}
struct Session {
    id: String,
    cwd: String,
    input: Arc<AsyncMutex<ChildStdin>>,
    child: Arc<AsyncMutex<Child>>,
    next: AtomicU64,
    pending: Mutex<HashMap<String, Reply>>,
    // Dropping an SDK request sends $/cancel_request, withdrawing the client's UI.
    questions: Mutex<HashMap<String, (String, tokio::task::JoinHandle<()>)>>,
    state: Mutex<State>,
    prompts: Arc<AsyncMutex<()>>,
    cancel_epoch: AtomicU64,
}
struct Bridge {
    protocol: AgentProtocol,
    insertions: Mutex<HashMap<(String, String), Insertion>>,
    form: AtomicBool,
    terminal_output: AtomicBool,
    terminal_output_delta: AtomicBool,
    subagents: AtomicBool,
    async_tasks: AtomicBool,
    /// The client shows ACP compaction updates.
    compaction: AtomicBool,
    /// The client shows ACP notice updates.
    notices: AtomicBool,
    sessions: Mutex<HashMap<String, Arc<Session>>>,
    /// A session's CLI exited on its own; the bridge then ends so the client sees it.
    exited: tokio::sync::Notify,
    exit_reason: Mutex<Option<String>>,
}

#[derive(Default)]
struct ForegroundPollState {
    stopped: bool,
    sent_bytes: usize,
    streamed: bool,
}
struct ForegroundPoll {
    task_id: String,
    state: Mutex<ForegroundPollState>,
    stop: tokio::sync::Notify,
}
impl ForegroundPoll {
    fn new(task_id: String) -> Arc<Self> {
        Arc::new(Self {
            task_id,
            state: Mutex::default(),
            stop: tokio::sync::Notify::new(),
        })
    }
    /// Stop polling immediately and return whether any live output was sent.
    fn finish(&self) -> bool {
        let mut s = self.state.lock().unwrap();
        s.stopped = true;
        let streamed = s.streamed;
        drop(s);
        self.stop.notify_waiters();
        streamed
    }
}

#[derive(Default)]
struct Utf8TailDecoder {
    pending: Vec<u8>,
}
impl Utf8TailDecoder {
    fn push(&mut self, bytes: &[u8], to_end: bool) -> String {
        let mut combined;
        let slice = if self.pending.is_empty() {
            bytes
        } else {
            combined = std::mem::take(&mut self.pending);
            combined.extend_from_slice(bytes);
            &combined
        };
        let mut out = String::new();
        let mut pos = 0;
        while pos < slice.len() {
            match std::str::from_utf8(&slice[pos..]) {
                Ok(valid) => {
                    out.push_str(valid);
                    break;
                }
                Err(err) => {
                    let valid_end = pos + err.valid_up_to();
                    if valid_end > pos {
                        out.push_str(std::str::from_utf8(&slice[pos..valid_end]).unwrap());
                    }
                    match err.error_len() {
                        Some(len) => {
                            out.push('\u{FFFD}');
                            pos = valid_end + len;
                        }
                        None => {
                            if to_end {
                                out.push('\u{FFFD}');
                            } else {
                                self.pending.extend_from_slice(&slice[valid_end..]);
                            }
                            break;
                        }
                    }
                }
            }
        }
        out
    }
}

struct TailState {
    stopped: bool,
    offset: u64,
    replaces: bool,
    decoder: Utf8TailDecoder,
    path: String,
    session: String,
    tool_id: String,
    parent: Option<String>,
}
struct TailWorker {
    state: Mutex<TailState>,
    stop: tokio::sync::Notify,
}
impl TailWorker {
    fn new(path: String, session: String, tool_id: String, parent: Option<String>) -> Arc<Self> {
        Arc::new(Self {
            state: Mutex::new(TailState {
                stopped: false,
                offset: 0,
                replaces: true,
                decoder: Utf8TailDecoder::default(),
                path,
                session,
                tool_id,
                parent,
            }),
            stop: tokio::sync::Notify::new(),
        })
    }
    fn poll_once(&self, cx: &AgentConnection, to_end: bool) -> Result<()> {
        use std::io::{Read, Seek, SeekFrom};
        let mut st = self.state.lock().unwrap();
        if st.stopped && !to_end {
            return Ok(());
        }
        let Ok(mut file) = std::fs::File::open(&st.path) else {
            return Ok(());
        };
        let Ok(meta) = file.metadata() else {
            return Ok(());
        };
        let size = meta.len();
        if size < st.offset {
            st.offset = 0;
            st.decoder.pending.clear();
            st.replaces = true;
        }
        let skip_to = st.offset.max(size.saturating_sub(TAIL_MAX_BACKLOG_BYTES));
        if skip_to != st.offset {
            st.offset = skip_to;
            st.decoder.pending.clear();
            st.replaces = true;
        }
        if file.seek(SeekFrom::Start(st.offset)).is_err() {
            return Ok(());
        }
        let mut buf = vec![0u8; TAIL_READ_BYTES];
        while let Ok(n) = file.read(&mut buf) {
            if n == 0 {
                break;
            }
            st.offset += n as u64;
            let text = st.decoder.push(&buf[..n], false);
            if !text.is_empty() {
                let replaces = std::mem::replace(&mut st.replaces, false);
                update(
                    cx,
                    &st.session,
                    terminal_output_update(&st.tool_id, st.parent.as_deref(), &text, replaces),
                )?;
            }
            if !to_end {
                break;
            }
        }
        if to_end {
            let rest = st.decoder.push(&[], true);
            if !rest.is_empty() || st.replaces {
                let replaces = std::mem::replace(&mut st.replaces, false);
                update(
                    cx,
                    &st.session,
                    terminal_output_update(&st.tool_id, st.parent.as_deref(), &rest, replaces),
                )?;
            }
        }
        Ok(())
    }
    fn finish(&self, cx: &AgentConnection) -> Result<()> {
        self.state.lock().unwrap().stopped = true;
        self.stop.notify_waiters();
        self.poll_once(cx, true)
    }
    fn stop(&self) {
        self.state.lock().unwrap().stopped = true;
        self.stop.notify_waiters();
    }
}

struct BgTail {
    tool_id: String,
    session: String,
    parent: Option<String>,
    output_path: Option<String>,
    terminal_active: bool,
    worker: Option<Arc<TailWorker>>,
}

fn terminal_output_update(
    tool_id: &str,
    parent: Option<&str>,
    data: &str,
    replaces: bool,
) -> Value {
    let key = if replaces {
        "terminal_output"
    } else {
        "terminal_output_delta"
    };
    let mut event = json!({"sessionUpdate":"tool_call_update","toolCallId":tool_id,"_meta":{key:{"terminal_id":tool_id,"data":data}}});
    if let Some(parent) = parent {
        event["_meta"]["claudeCode"]["parentToolUseId"] = json!(parent);
    }
    event
}

fn terminal_exit_update(tool_id: &str, parent: Option<&str>, code: Option<i64>) -> Value {
    let mut event = json!({"sessionUpdate":"tool_call_update","toolCallId":tool_id,"_meta":{"terminal_exit":{"terminal_id":tool_id,"exit_code":code,"signal":null}}});
    if let Some(parent) = parent {
        event["_meta"]["claudeCode"]["parentToolUseId"] = json!(parent);
    }
    event
}

fn compute_task_output_delta(
    output: &str,
    total_bytes: usize,
    truncated: bool,
    sent_bytes: usize,
) -> Option<(String, bool)> {
    if total_bytes <= sent_bytes || output.ends_with('\u{FFFD}') {
        return None;
    }
    let bytes = output.as_bytes();
    let added = total_bytes - sent_bytes;
    let exact = if truncated {
        added <= bytes.len().saturating_sub(4)
    } else {
        bytes.len() == total_bytes
    };
    if exact
        && let Some(start) = bytes.len().checked_sub(added)
        && let Ok(delta) = std::str::from_utf8(&bytes[start..])
    {
        return Some((delta.to_owned(), false));
    }
    Some((output.to_owned(), true))
}

/// Idempotency belongs to the ACP conversation, not a particular native turn.
struct Insertion {
    prompt: Value,
    response: tokio::sync::watch::Sender<Option<Result<Value>>>,
}

impl Session {
    async fn write(&self, value: Value) -> Result<()> {
        let mut bytes = serde_json::to_vec(&value)?;
        bytes.push(b'\n');
        self.input
            .lock()
            .await
            .write_all(&bytes)
            .await
            .map_err(failure)
    }
    async fn control(&self, subtype: &str, mut request: Value) -> Result<Value> {
        let id = format!("aw-{}", self.next.fetch_add(1, Ordering::Relaxed));
        let (tx, rx) = oneshot::channel();
        self.pending.lock().unwrap().insert(id.clone(), tx);
        request["subtype"] = json!(subtype);
        let result = async {
            self.write(json!({"type":"control_request","request_id":id,"request":request}))
                .await?;
            tokio::time::timeout(Duration::from_secs(60), rx)
                .await
                .map_err(|_| failure(format!("Claude {subtype} timed out")))?
                .map_err(|_| failure("Claude Code exited"))?
        }
        .await;
        self.pending.lock().unwrap().remove(&id);
        result
    }
    /// Learn the real context window; the next usage update carries it.
    fn refresh_window(self: &Arc<Self>) {
        let session = self.clone();
        tokio::spawn(async move {
            if let Ok(usage) = session.control("get_context_usage", json!({})).await
                && let Some(size) = usage["rawMaxTokens"].as_u64().filter(|n| *n > 0)
            {
                session.state.lock().unwrap().size = size;
            }
        });
    }
    fn busy(&self) -> bool {
        self.state.lock().unwrap().turn.is_some()
    }
    async fn kill(&self) {
        for (_, (_, task)) in self.questions.lock().unwrap().drain() {
            task.abort();
        }
        {
            let mut st = self.state.lock().unwrap();
            for (_, poll) in st.fg_polls.drain() {
                poll.finish();
            }
            for (_, bg) in st.bg_tails.drain() {
                if let Some(worker) = bg.worker {
                    worker.stop();
                }
            }
        }
        let mut child = self.child.lock().await;
        let _ = child.kill().await;
        let _ = child.wait().await;
    }

    async fn read(self: Arc<Self>, output: ChildStdout, cx: AgentConnection, bridge: Arc<Bridge>) {
        let mut lines = BufReader::new(output).lines();
        while let Ok(Some(line)) = lines.next_line().await {
            let Ok(v) = serde_json::from_str::<Value>(&line) else {
                continue;
            };
            let result = match v["type"].as_str() {
                Some("control_response") => {
                    let r = &v["response"];
                    if let Some(tx) = r["request_id"]
                        .as_str()
                        .and_then(|id| self.pending.lock().unwrap().remove(id))
                    {
                        let _ = tx.send(if r["subtype"] == "success" {
                            Ok(r.get("response").cloned().unwrap_or(json!({})))
                        } else {
                            Err(failure(
                                r["error"].as_str().unwrap_or("Claude request failed"),
                            ))
                        });
                    }
                    Ok(())
                }
                Some("control_request") => {
                    let id = v["request_id"].clone();
                    let key = id.to_string();
                    let (session, client, bridge) = (self.clone(), cx.clone(), bridge.clone());
                    self.questions
                        .lock()
                        .unwrap()
                        .retain(|_, (_, task)| !task.is_finished());
                    let owner = self.requester(&v["request"]);
                    let task = tokio::spawn(async move {
                        let response = match session.answer(&v["request"], &client, &bridge).await {
                            Ok(r) => json!({"subtype":"success","request_id":id,"response":r}),
                            Err(e) => {
                                json!({"subtype":"error","request_id":id,"error":e.to_string()})
                            }
                        };
                        let _ = session
                            .write(json!({"type":"control_response","response":response}))
                            .await;
                    });
                    self.questions.lock().unwrap().insert(key, (owner, task));
                    Ok(())
                }
                Some("control_cancel_request") => {
                    if let Some((_, task)) = self
                        .questions
                        .lock()
                        .unwrap()
                        .remove(&v["request_id"].to_string())
                    {
                        task.abort();
                    }
                    Ok(())
                }
                _ => self.event(&v, &cx, &bridge),
            };
            if result.is_err() {
                break;
            }
        }
        let turn = {
            let mut s = self.state.lock().unwrap();
            s.closed = true;
            s.turn.take()
        };
        let _ = self.end_jobs(&cx);
        self.pending.lock().unwrap().clear();
        // Close and delete unregister the session before stopping its CLI, and a CLI
        // that fails while opening is not registered yet: those are ordinary errors.
        let unexpected = {
            let mut sessions = bridge.sessions.lock().unwrap();
            let registered = sessions
                .get(&self.id)
                .is_some_and(|s| Arc::ptr_eq(s, &self));
            if registered {
                sessions.remove(&self.id);
            }
            registered
        };
        let status = if unexpected {
            let mut child = self.child.lock().await;
            match tokio::time::timeout(Duration::from_secs(2), child.wait()).await {
                Ok(Ok(status)) => format!(" ({status})"),
                _ => {
                    let _ = child.kill().await;
                    String::new()
                }
            }
        } else {
            String::new()
        };
        if let Some(turn) = turn {
            let mut error = Error::internal_error().data(json!({"errorKind":"transport_lost"}));
            error.message = format!(
                "Claude Code exited during this turn{status}. It was not retried; resume the session and check the last tool result before continuing."
            );
            if cx.is_v2() {
                let _ = update(
                    &cx,
                    &self.id,
                    json!({"sessionUpdate":"state_update","state":"idle","stopReason":"error","error":error}),
                );
            }
            let _ = turn.done.send(Err(error));
        }
        if unexpected {
            *bridge.exit_reason.lock().unwrap() = Some(format!(
                "Claude Code exited unexpectedly{status} for session {}; resume the session to continue",
                self.id
            ));
            bridge.exited.notify_one();
        }
    }

    /// Present a CLI request (permission, question, MCP form) to the ACP client.
    async fn answer(&self, r: &Value, cx: &AgentConnection, bridge: &Bridge) -> Result<Value> {
        match r["subtype"].as_str() {
            Some("can_use_tool") => {
                let name = field(r, "tool_name")?;
                let input = &r["input"];
                let tool_id = r["tool_use_id"].as_str().unwrap_or_default();
                let subagent = r["agent_id"].as_str().is_some_and(|a| !a.is_empty())
                    || self.requester(r) != self.id;
                if name == "AskUserQuestion" && bridge.form.load(Ordering::Relaxed) {
                    return self
                        .ask(input, tool_id, &self.requester(r), !subagent, cx)
                        .await;
                }
                let suggestions = r["permission_suggestions"]
                    .as_array()
                    .filter(|s| !s.is_empty());
                let options = if name == "ExitPlanMode" {
                    let auto = self.supports_auto();
                    let mut options = vec![];
                    if auto {
                        options.push(json!({"optionId":"exit-plan-auto","name":"Yes, and use auto mode","kind":"allow_always"}));
                    }
                    options.push(json!({"optionId":"exit-plan-accept-edits","name":"Yes, auto-accept edits","kind":"allow_always"}));
                    options.push(json!({"optionId":"exit-plan-default","name":"Yes, manually approve edits","kind":"allow_once"}));
                    options.push(json!({"optionId":"reject","name":"No, keep planning","kind":"reject_once"}));
                    options
                } else {
                    let mut options =
                        vec![json!({"optionId":"allow-once","name":"Yes","kind":"allow_once"})];
                    if let Some(suggestions) = suggestions {
                        options.push(json!({"optionId":"allow-with-updates","name":always_label(suggestions),"kind":"allow_always"}));
                    }
                    options.push(json!({"optionId":"reject","name":"No","kind":"reject_once"}));
                    options
                };
                let mut tool = tool_call(name, tool_id, input, &self.cwd, bridge);
                if let Some(title) = r["title"].as_str() {
                    tool["title"] = json!(title);
                }
                for key in ["sessionUpdate", "_meta"] {
                    tool.as_object_mut().unwrap().remove(key);
                }
                let response = cx
                    .send_request(message(
                        "session/request_permission",
                        json!({"sessionId":self.requester(r),"toolCall":tool,"options":options}),
                    ))
                    .block_task()
                    .await?;
                let chosen = response["outcome"]["optionId"].as_str().filter(|id| {
                    response["outcome"]["outcome"] == "selected"
                        && options.iter().any(|o| o["optionId"] == *id)
                });
                let allow = |updates: Option<Value>| {
                    let mut result =
                        json!({"behavior":"allow","updatedInput":input,"toolUseID":tool_id});
                    if let Some(updates) = updates {
                        result["updatedPermissions"] = updates;
                    }
                    result
                };
                Ok(match chosen {
                    Some("allow-once") => allow(None),
                    Some("allow-with-updates") => allow(suggestions.map(|s| json!(s))),
                    Some(id) if id.starts_with("exit-plan-") => {
                        let mode = match id {
                            "exit-plan-auto" => "auto",
                            "exit-plan-accept-edits" => "acceptEdits",
                            _ => "default",
                        };
                        self.set_mode_state(mode, cx)?;
                        allow(Some(
                            json!([{"type":"setMode","mode":mode,"destination":"session"}]),
                        ))
                    }
                    Some(_) if name == "ExitPlanMode" => {
                        json!({"behavior":"deny","message":"User chose to keep planning","interrupt":true,"toolUseID":tool_id})
                    }
                    Some(_) => {
                        json!({"behavior":"deny","message":"User refused permission to run tool","toolUseID":tool_id})
                    }
                    None => {
                        json!({"behavior":"deny","message":"The user cancelled this request","interrupt":!subagent,"toolUseID":tool_id})
                    }
                })
            }
            Some("elicitation") if bridge.form.load(Ordering::Relaxed) && r["mode"] != "url" => {
                let response = cx
                    .send_request(message("elicitation/create",json!({"sessionId":self.requester(r),"mode":"form","message":r["message"],"requestedSchema":r["requested_schema"]})))
                    .block_task()
                    .await?;
                let mut result = json!({"action":response["action"]});
                if response["action"] == "accept" {
                    result["content"] = response["content"].clone();
                }
                Ok(result)
            }
            Some("elicitation") => Ok(json!({"action":"decline"})),
            _ => Err(invalid("Unsupported control request")),
        }
    }

    /// AskUserQuestion as an ACP form; answers go back as the tool's updated input.
    async fn ask(
        &self,
        input: &Value,
        tool_id: &str,
        session: &str,
        interrupt_on_cancel: bool,
        cx: &AgentConnection,
    ) -> Result<Value> {
        let questions: Vec<&Value> = input["questions"]
            .as_array()
            .into_iter()
            .flatten()
            .filter(|q| {
                q["question"].is_string() && q["options"].as_array().is_some_and(|o| !o.is_empty())
            })
            .collect();
        if questions.is_empty() {
            return Ok(
                json!({"behavior":"deny","message":"AskUserQuestion called with no valid questions.","toolUseID":tool_id}),
            );
        }
        let single = questions.len() == 1;
        let mut properties = Map::new();
        for (i, q) in questions.iter().enumerate() {
            let choices: Vec<Value> = q["options"]
                .as_array()
                .unwrap()
                .iter()
                .map(|o| {
                    let mut choice = json!({"const":o["label"],"title":o["label"]});
                    if let Some(d) = o["description"].as_str() {
                        choice["description"] = json!(d);
                    }
                    choice
                })
                .collect();
            let mut schema = if q["multiSelect"] == true {
                json!({"type":"array","items":{"anyOf":choices}})
            } else {
                json!({"type":"string","oneOf":choices})
            };
            if let Some(header) = q["header"].as_str().filter(|h| !h.is_empty()) {
                schema["title"] = json!(header);
            }
            if !single {
                schema["description"] = q["question"].clone();
            }
            properties.insert(format!("question_{i}"), schema);
            properties.insert(format!("question_{i}_custom"), json!({"type":"string","title":"Other","description":"Type your own answer, or add a note to the option you chose above (optional)."}));
        }
        let text = if single {
            questions[0]["question"].as_str().unwrap()
        } else {
            "Please answer the following questions."
        };
        let response = cx
            .send_request(message("elicitation/create",json!({"sessionId":session,"toolCallId":tool_id,"mode":"form","message":text,"requestedSchema":{"type":"object","properties":properties}})))
            .block_task()
            .await?;
        let mut answers = Map::new();
        let mut notes = Map::new();
        match response["action"].as_str() {
            Some("accept") => {
                let content = &response["content"];
                for (i, q) in questions.iter().enumerate() {
                    let question = q["question"].as_str().unwrap().to_owned();
                    let custom = content[format!("question_{i}_custom")]
                        .as_str()
                        .unwrap_or("")
                        .trim();
                    let mut picks: Vec<String> = match &content[format!("question_{i}")] {
                        Value::Array(items) => items
                            .iter()
                            .filter_map(|v| v.as_str().map(str::to_owned))
                            .collect(),
                        Value::String(s) if !s.is_empty() => vec![s.clone()],
                        _ => vec![],
                    };
                    if q["multiSelect"] == true && !custom.is_empty() {
                        picks.push(custom.to_owned());
                    } else if !custom.is_empty() {
                        if picks.is_empty() {
                            picks.push(custom.to_owned());
                        } else {
                            notes.insert(question.clone(), json!({"notes":custom}));
                        }
                    }
                    if !picks.is_empty() {
                        answers.insert(question, json!(picks.join(", ")));
                    }
                }
            }
            Some("decline") => {}
            _ => {
                return Ok(
                    json!({"behavior":"deny","message":"The user cancelled the question","interrupt":interrupt_on_cancel,"toolUseID":tool_id}),
                );
            }
        }
        let mut updated = input.clone();
        updated["answers"] = json!(answers);
        if !notes.is_empty() {
            updated["annotations"] = json!(notes);
        }
        Ok(json!({"behavior":"allow","updatedInput":updated,"toolUseID":tool_id}))
    }

    /// The ACP session a CLI request belongs to: a subagent's child, or the root.
    fn requester(&self, request: &Value) -> String {
        let agent = request["agent_id"].as_str();
        let s = self.state.lock().unwrap();
        agent
            .and_then(|a| {
                s.agents
                    .values()
                    .find_map(|g| g.child.as_deref().filter(|c| *c == a))
            })
            .unwrap_or(&self.id)
            .to_owned()
    }
    /// The ACP session for a message from the subagent of Agent call `parent`.
    fn route(&self, parent: Option<&str>) -> String {
        let s = self.state.lock().unwrap();
        parent
            .and_then(|p| s.agents.get(p)?.child.clone())
            .unwrap_or_else(|| self.id.clone())
    }
    fn supports_auto(&self) -> bool {
        let s = self.state.lock().unwrap();
        model_info(&s).is_some_and(|m| m["supportsAutoMode"] == true)
    }
    fn set_mode_state(&self, mode: &str, cx: &AgentConnection) -> Result<()> {
        let options = {
            let mut s = self.state.lock().unwrap();
            if s.mode == mode {
                return Ok(());
            }
            s.mode = mode.into();
            config_options(&s)
        };
        update(
            cx,
            &self.id,
            json!({"sessionUpdate":"current_mode_update","currentModeId":mode}),
        )?;
        update(
            cx,
            &self.id,
            json!({"sessionUpdate":"config_option_update","configOptions":options}),
        )
    }
    fn warn_failed_mcp(
        &self,
        servers: &Value,
        cx: &AgentConnection,
        bridge: &Bridge,
    ) -> Result<()> {
        let newly_failed = {
            let mut s = self.state.lock().unwrap();
            collect_mcp_warnings(&mut s.warned_mcp, servers)
        };
        if newly_failed.is_empty() {
            return Ok(());
        }
        for failure in &newly_failed {
            eprintln!(
                "agentworks-claude-acp: MCP server '{}' {}",
                failure.name, failure.detail
            );
        }
        if bridge.notices.load(Ordering::Relaxed) {
            update(cx, &self.id, mcp_notice_update(&newly_failed))?;
        } else {
            let lines: Vec<String> = newly_failed
                .iter()
                .map(|f| {
                    format!(
                        "Warning: MCP server `{}` failed to start ({}).\n",
                        f.name, f.detail
                    )
                })
                .collect();
            update(
                cx,
                &self.id,
                json!({"sessionUpdate":"agent_message_chunk","messageId":uuid::Uuid::new_v4().to_string(),"content":{"type":"text","text":lines.concat()}}),
            )?;
        }
        Ok(())
    }
    fn usage(&self, cx: &AgentConnection, extra: Value) -> Result<()> {
        let event = {
            let s = self.state.lock().unwrap();
            let mut event =
                json!({"sessionUpdate":"usage_update","used":s.used.unwrap_or(0),"size":s.size});
            if let Some(model) = &s.last_model {
                event["_meta"] = json!({"_claude/model":model});
            }
            for (k, v) in extra.as_object().into_iter().flatten() {
                if k == "_meta" {
                    if !event["_meta"].is_object() {
                        event["_meta"] = json!({});
                    }
                    event["_meta"]
                        .as_object_mut()
                        .unwrap()
                        .extend(v.as_object().unwrap().clone());
                } else {
                    event[k] = v.clone();
                }
            }
            event
        };
        update(cx, &self.id, event)
    }
    /// Upsert compaction `id`; `patch` adds summary, error or `_meta`.
    fn compaction(&self, id: &str, status: &str, patch: Value, cx: &AgentConnection) -> Result<()> {
        let mut event =
            json!({"sessionUpdate":"compaction_update","compactionId":id,"status":status});
        event
            .as_object_mut()
            .unwrap()
            .extend(patch.as_object().unwrap().clone());
        update(cx, &self.id, event)
    }
    /// Claude reports a compaction as statuses, then a boundary, then its summary message.
    fn compaction_status(&self, v: &Value, cx: &AgentConnection) -> Result<()> {
        if v["status"] == "compacting" {
            // Automatic compaction repeats the status as its summary streams.
            let started = {
                let mut s = self.state.lock().unwrap();
                match (&s.compacting, v["uuid"].as_str()) {
                    (None, Some(uuid)) => {
                        s.compacting = Some(uuid.to_owned());
                        s.compacting.clone()
                    }
                    _ => None,
                }
            };
            if let Some(id) = started {
                self.compaction(&id, "in_progress", json!({}), cx)?;
            }
        } else if v["compact_result"] == "failed" {
            let failed = self.state.lock().unwrap().compacting.take();
            if let Some(id) = failed {
                let error = nonblank(&v["compact_error"]).unwrap_or("Compaction failed");
                self.compaction(&id, "failed", json!({"error":error}), cx)?;
            }
        }
        Ok(())
    }
    fn publish_plan(&self, cx: &AgentConnection) -> Result<()> {
        let entries: Vec<Value> = self
            .state
            .lock()
            .unwrap()
            .tasks
            .iter()
            .map(|(_, t)| {
                let content = if t["status"] == "in_progress" {
                    t["activeForm"].as_str().or(t["subject"].as_str())
                } else {
                    t["subject"].as_str()
                };
                json!({"content":content.unwrap_or(""),"status":t["status"],"priority":"medium"})
            })
            .collect();
        update(
            cx,
            &self.id,
            json!({"sessionUpdate":"plan","entries":entries}),
        )
    }

    /// Translate one stream-json message into ACP session updates.
    fn event(self: &Arc<Self>, v: &Value, cx: &AgentConnection, bridge: &Bridge) -> Result<()> {
        let id = &self.id;
        let parent = v["parent_tool_use_id"].as_str();
        match v["type"].as_str() {
            Some("stream_event") if parent.is_none() => {
                let e = &v["event"];
                match e["type"].as_str() {
                    Some("message_start") => {
                        let changed = {
                            let mut s = self.state.lock().unwrap();
                            s.message_id = e["message"]["id"].as_str().map(str::to_owned);
                            if let Some(model) = e["message"]["model"].as_str() {
                                s.last_model = Some(model.into());
                            }
                            let usage = &e["message"]["usage"];
                            s.prompt_tokens =
                                total_tokens(usage) - usage["output_tokens"].as_u64().unwrap_or(0);
                            let used = total_tokens(usage);
                            let changed = s.used != Some(used);
                            s.used = Some(used);
                            changed
                        };
                        if changed {
                            self.usage(cx, json!({}))?;
                        }
                    }
                    Some("content_block_delta") => {
                        let (kind, text) = match e["delta"]["type"].as_str() {
                            Some("text_delta") => ("agent_message_chunk", &e["delta"]["text"]),
                            Some("thinking_delta") => {
                                ("agent_thought_chunk", &e["delta"]["thinking"])
                            }
                            _ => return Ok(()),
                        };
                        let message_id = {
                            let mut s = self.state.lock().unwrap();
                            let message_id = s.message_id.clone();
                            if let Some(m) = &message_id {
                                s.streamed.insert(m.clone());
                            }
                            s.delivered = true;
                            message_id
                        };
                        update(
                            cx,
                            id,
                            json!({"sessionUpdate":kind,"messageId":message_id,"content":{"type":"text","text":text}}),
                        )?;
                    }
                    Some("message_delta") if e["usage"].is_object() => {
                        // Output tokens are cumulative; omitted input fields keep the start snapshot.
                        let changed = {
                            let mut s = self.state.lock().unwrap();
                            let used =
                                s.prompt_tokens + e["usage"]["output_tokens"].as_u64().unwrap_or(0);
                            let changed = s.used != Some(used);
                            s.used = Some(used);
                            changed
                        };
                        if changed {
                            self.usage(cx, json!({}))?;
                        }
                    }
                    _ => {}
                }
            }
            Some("assistant") => {
                let m = &v["message"];
                let message_id = m["id"].as_str().map(str::to_owned);
                let streamed = {
                    let mut s = self.state.lock().unwrap();
                    if parent.is_none() {
                        if let Some(error) = v["error"].as_str() {
                            s.last_error = Some(error.into());
                        }
                        if let Some(model) = m["model"].as_str().filter(|m| *m != "<synthetic>") {
                            s.last_model = Some(model.into());
                        }
                    }
                    message_id.as_ref().is_some_and(|m| s.streamed.contains(m))
                };
                for block in m["content"].as_array().into_iter().flatten() {
                    match block["type"].as_str() {
                        Some(kind @ ("text" | "thinking")) if parent.is_none() && !streamed => {
                            self.state.lock().unwrap().delivered = true;
                            let (kind, text) = if kind == "text" {
                                ("agent_message_chunk", &block["text"])
                            } else {
                                ("agent_thought_chunk", &block["thinking"])
                            };
                            update(
                                cx,
                                id,
                                json!({"sessionUpdate":kind,"messageId":message_id,"content":{"type":"text","text":text}}),
                            )?;
                        }
                        Some(kind @ ("text" | "thinking")) if parent.is_some() => {
                            let child = self.route(parent);
                            if child != self.id {
                                let (kind, text) = if kind == "text" {
                                    ("agent_message_chunk", &block["text"])
                                } else {
                                    ("agent_thought_chunk", &block["thinking"])
                                };
                                update(
                                    cx,
                                    &child,
                                    json!({"sessionUpdate":kind,"messageId":message_id,"content":{"type":"text","text":text}}),
                                )?;
                            } else if kind == "text" {
                                self.agent_text(
                                    parent.unwrap(),
                                    block["text"].as_str().unwrap_or(""),
                                    cx,
                                )?;
                            }
                        }
                        Some("tool_use") => self.tool_use(block, parent, cx, bridge)?,
                        _ => {}
                    }
                }
            }
            Some("user") => {
                let compacted = if parent.is_none() {
                    self.state.lock().unwrap().compacted.take()
                } else {
                    None
                };
                if let (Some(id), Some(text)) = (compacted, v["message"]["content"].as_str())
                    && v["isSynthetic"] == true
                {
                    self.compaction(&id, "completed", compaction_summary(text), cx)?;
                }
                for block in v["message"]["content"].as_array().into_iter().flatten() {
                    if block["type"] == "tool_result" {
                        self.tool_result(block, &v["tool_use_result"], cx, bridge, false)?;
                    }
                }
            }
            Some("system") => match v["subtype"].as_str() {
                Some("session_state_changed") => {
                    let settle = {
                        let mut s = self.state.lock().unwrap();
                        s.state_events = true;
                        match (v["state"].as_str(), s.turn.as_mut()) {
                            (Some("running"), Some(turn)) => {
                                turn.running = true;
                                false
                            }
                            (Some("idle"), turn) => turn.is_none_or(|t| t.running),
                            _ => false,
                        }
                    };
                    if v["state"] == "running" && self.state.lock().unwrap().turn.is_none() {
                        cx.state(id, "running", None)?;
                    }
                    if settle {
                        self.settle(cx)?;
                    }
                }
                Some("task_started") => {
                    let tool = v["tool_use_id"].as_str().unwrap_or_default();
                    if let Some(agent) = self.state.lock().unwrap().agents.get_mut(tool) {
                        agent.background = v["is_backgrounded"] == true;
                    }
                    if bridge.subagents.load(Ordering::Relaxed) {
                        let title = v["description"].as_str().or(v["subagent_type"].as_str());
                        let task = v["task_id"].as_str().unwrap_or_default();
                        self.announce(tool, task, title, v["prompt"].as_str(), cx)?;
                    }
                    self.job_started(v, cx, bridge)?;
                    self.start_command_streams(v, cx, bridge);
                }
                // Only the custom title (`/rename`) is reported here, never a generated one;
                // the CLI also repeats an existing custom title at startup.
                Some("session_title_changed") => {
                    if let Some(title) = nonblank(&v["title"]) {
                        update(
                            cx,
                            &self.id,
                            json!({"sessionUpdate":"session_info_update","title":title}),
                        )?;
                    }
                }
                Some("task_progress") => {
                    self.job_progress(v, cx)?;
                    if let (Some(task), Some(output)) =
                        (nonblank(&v["task_id"]), nonblank(&v["output_file"]))
                    {
                        self.attach_tail_output(task, output, cx);
                    }
                }
                Some("task_updated") => self.job_patch(v, cx)?,
                Some("background_tasks_changed") => {
                    self.jobs_level(v, cx)?;
                    self.reconcile_tails(v, cx)?;
                }
                Some("task_notification") => {
                    if let Some(tool) = v["tool_use_id"].as_str() {
                        let known = {
                            let mut s = self.state.lock().unwrap();
                            s.agents.get_mut(tool).map(|a| {
                                a.done = true;
                                if a.log.is_empty() {
                                    a.log = v["summary"].as_str().unwrap_or("").to_owned();
                                }
                            })
                        };
                        if known.is_some() {
                            let completed = v["status"] == "completed";
                            self.agent_card(
                                tool,
                                if completed { "completed" } else { "failed" },
                                cx,
                            )?;
                            self.end_child(
                                tool,
                                if completed { "end_turn" } else { "cancelled" },
                                cx,
                            )?;
                        }
                    }
                    if let Some(task) = v["task_id"].as_str() {
                        let output = nonblank(&v["output_file"]).map(str::to_owned);
                        if let (Some(output), Some(job)) = (
                            output.as_ref(),
                            self.state.lock().unwrap().jobs.get_mut(task),
                        ) {
                            job.output = Some(output.clone());
                        }
                        if let Some(state) = v["status"]
                            .as_str()
                            .and_then(job_state)
                            .filter(|s| terminal(s))
                        {
                            self.finish_job(task, state, nonblank(&v["summary"]), false, cx)?;
                            self.finish_task_streams(task, output.as_deref(), cx)?;
                        }
                    }
                }
                Some("init") => {
                    if let Some(mode) = v["permissionMode"].as_str() {
                        self.set_mode_state(mode, cx)?;
                    }
                    if let Some(term_cmds) = v["terminal_slash_commands"].as_array() {
                        let next: HashSet<String> = term_cmds
                            .iter()
                            .filter_map(|c| c.as_str().map(str::to_owned))
                            .collect();
                        let updated = {
                            let mut s = self.state.lock().unwrap();
                            if next != s.terminal_commands {
                                s.terminal_commands = next;
                                Some(commands(&s.commands, &s.terminal_commands))
                            } else {
                                None
                            }
                        };
                        if let Some(available) = updated {
                            update(
                                cx,
                                id,
                                json!({"sessionUpdate":"available_commands_update","availableCommands":available}),
                            )?;
                        }
                    }
                    self.warn_failed_mcp(&v["mcp_servers"], cx, bridge)?;
                }
                Some("status") => {
                    if let Some(mode) = v["permissionMode"].as_str() {
                        self.set_mode_state(mode, cx)?;
                    }
                    if bridge.compaction.load(Ordering::Relaxed) {
                        self.compaction_status(v, cx)?;
                    }
                }
                Some("commands_changed") => {
                    let available = {
                        let mut s = self.state.lock().unwrap();
                        s.commands = v["commands"].as_array().cloned().unwrap_or_default();
                        commands(&s.commands, &s.terminal_commands)
                    };
                    update(
                        cx,
                        id,
                        json!({"sessionUpdate":"available_commands_update","availableCommands":available}),
                    )?;
                }
                Some("local_command_output") => {
                    self.state.lock().unwrap().delivered = true;
                    update(
                        cx,
                        id,
                        json!({"sessionUpdate":"agent_message_chunk","messageId":v["uuid"],"content":{"type":"text","text":v["content"]}}),
                    )?;
                }
                Some("compact_boundary") => {
                    let id = {
                        let mut s = self.state.lock().unwrap();
                        s.used = v["compact_metadata"]["post_tokens"].as_u64();
                        let id = s
                            .compacting
                            .take()
                            .or_else(|| v["uuid"].as_str().map(str::to_owned));
                        s.compacted = id
                            .clone()
                            .filter(|_| bridge.compaction.load(Ordering::Relaxed));
                        id
                    };
                    self.usage(cx, json!({}))?;
                    if let Some(id) = id.filter(|_| bridge.compaction.load(Ordering::Relaxed)) {
                        let meta = compaction_meta(
                            &v["compact_metadata"],
                            "pre_tokens",
                            "post_tokens",
                            "duration_ms",
                        );
                        self.compaction(&id, "completed", json!({"_meta":meta}), cx)?;
                    }
                }
                _ => {}
            },
            Some("rate_limit_event") => {
                let known = self.state.lock().unwrap().used.is_some();
                // A rejection can precede any usage in a fresh process; limit-resume needs it.
                if known || v["rate_limit_info"]["status"] != "allowed" {
                    self.usage(
                        cx,
                        json!({"_meta":{"_claude/rateLimit":v["rate_limit_info"]}}),
                    )?;
                }
            }
            Some("result") => self.finish(v, cx)?,
            _ => {}
        }
        Ok(())
    }

    fn tool_use(
        &self,
        block: &Value,
        parent: Option<&str>,
        cx: &AgentConnection,
        bridge: &Bridge,
    ) -> Result<()> {
        let tool_id = block["id"].as_str().unwrap_or_default();
        let name = block["name"].as_str().unwrap_or_default();
        let input = &block["input"];
        let session = self.route(parent);
        {
            let mut s = self.state.lock().unwrap();
            s.tools.insert(
                tool_id.into(),
                json!({"name":name,"input":input,"parent":parent,"session":session}),
            );
            s.open.push(tool_id.into());
        }
        if matches!(name, "Agent" | "Task") {
            let prompt = input["prompt"].as_str().map(str::to_owned);
            self.state.lock().unwrap().agents.insert(
                tool_id.into(),
                SubAgent {
                    prompt,
                    owner: session.clone(),
                    ..Default::default()
                },
            );
        }
        let mut call = tool_call(name, tool_id, input, &self.cwd, bridge);
        if let Some(parent) = parent {
            call["_meta"]["claudeCode"]["parentToolUseId"] = json!(parent);
        }
        update(cx, &session, call)?;
        if name == "TodoWrite" && parent.is_none() {
            let entries: Vec<Value> = input["todos"].as_array().into_iter().flatten().map(|t| {
                let content = if t["status"] == "in_progress" { t["activeForm"].as_str().or(t["content"].as_str()) } else { t["content"].as_str() };
                json!({"content":content.unwrap_or(""),"status":t["status"],"priority":"medium"})
            }).collect();
            update(
                cx,
                &self.id,
                json!({"sessionUpdate":"plan","entries":entries}),
            )?;
        } else if name == "TaskUpdate" && parent.is_none() {
            let changed = {
                let mut s = self.state.lock().unwrap();
                let task = input["taskId"].as_str().unwrap_or_default();
                if input["status"] == "deleted" {
                    s.tasks.retain(|(id, _)| id != task);
                    true
                } else if let Some((_, t)) = s.tasks.iter_mut().find(|(id, _)| id == task) {
                    for key in ["subject", "status", "activeForm"] {
                        if let Some(value) = input.get(key).filter(|v| v.is_string()) {
                            t[key] = value.clone();
                        }
                    }
                    true
                } else {
                    false
                }
            };
            if changed {
                self.publish_plan(cx)?;
            }
        }
        Ok(())
    }

    fn tool_result(
        &self,
        block: &Value,
        structured: &Value,
        cx: &AgentConnection,
        bridge: &Bridge,
        replaying: bool,
    ) -> Result<()> {
        let tool_id = block["tool_use_id"].as_str().unwrap_or_default();
        let (tool, fg_streamed) = {
            let mut s = self.state.lock().unwrap();
            s.open.retain(|id| id != tool_id);
            let fg_streamed = s.fg_polls.remove(tool_id).is_some_and(|poll| poll.finish());
            (s.tools.get(tool_id).cloned(), fg_streamed)
        };
        let tool = tool.unwrap_or_else(|| json!({"name":""}));
        let background = self
            .state
            .lock()
            .unwrap()
            .agents
            .get(tool_id)
            .is_some_and(|a| a.background && !a.done);
        if background && block["is_error"] != true {
            // The launch acknowledgement; the subagent reports through task_notification.
            return self.agent_card(tool_id, "in_progress", cx);
        }
        if !background {
            let stop = if block["is_error"] == true {
                "cancelled"
            } else {
                "end_turn"
            };
            self.end_child(tool_id, stop, cx)?;
        }
        let session = tool["session"].as_str().unwrap_or(&self.id).to_owned();
        let backgrounded = self.background_result(&tool, tool_id, block, structured, cx, bridge)?;
        let bg_command = !replaying
            && bridge.terminal_output.load(Ordering::Relaxed)
            && matches!(tool["name"].as_str(), Some("Bash" | "PowerShell"))
            && block["is_error"] != true
            && (backgrounded
                || structured["backgroundTaskId"].is_string()
                || tool["input"]["run_in_background"] == true);
        let bg_task = if bg_command {
            self.prepare_tail_info(&tool, tool_id, block, structured)
        } else {
            None
        };
        let keep_open = bg_task
            .as_ref()
            .is_some_and(|(task_id, _)| !self.state.lock().unwrap().ended_tasks.contains(task_id));
        let term_mode = if !bridge.terminal_output.load(Ordering::Relaxed) {
            TerminalMode::Plain
        } else if keep_open {
            TerminalMode::Open
        } else if fg_streamed && !bg_command {
            TerminalMode::Replace
        } else {
            TerminalMode::Append
        };
        if tool["name"] == "TaskCreate" && block["is_error"] != true {
            let text = text_of(&block["content"]);
            if let Some((task, _)) = text
                .trim()
                .strip_prefix("Task #")
                .and_then(|t| t.split_once(" created successfully"))
            {
                let input = &tool["input"];
                self.state.lock().unwrap().tasks.push((task.into(), json!({"subject":input["subject"],"activeForm":input["activeForm"],"status":"pending"})));
                self.publish_plan(cx)?;
            }
        }
        for event in tool_result(&tool, tool_id, block, structured, term_mode) {
            let mut event = event;
            if let Some(parent) = tool["parent"].as_str() {
                event["_meta"]["claudeCode"]["parentToolUseId"] = json!(parent);
            }
            if backgrounded && event["status"].is_string() {
                event["_meta"]["jetbrains"]["air"] =
                    json!({"version":1,"asyncTasks":{"backgrounded":true}});
            }
            update(cx, &session, event)?;
        }
        if let Some((task_id, output_path)) = bg_task {
            if keep_open {
                self.activate_tail(&task_id, &tool, tool_id, output_path, cx);
            } else if let Some(path) = output_path {
                // Task ended before tool_result arrived: flush any file output before closing.
                let worker = TailWorker::new(
                    path,
                    session.clone(),
                    tool_id.to_owned(),
                    tool["parent"].as_str().map(str::to_owned),
                );
                let _ = worker.finish(cx);
            }
        }
        Ok(())
    }

    fn finish(&self, v: &Value, cx: &AgentConnection) -> Result<()> {
        let (cancelled, delivered, last_error) = {
            let mut s = self.state.lock().unwrap();
            let model = s.last_model.clone();
            if let Some(usage) = v["modelUsage"].as_object() {
                let window = usage
                    .iter()
                    .find(|(k, _)| model.as_ref().is_some_and(|m| k.starts_with(m.as_str())))
                    .or_else(|| (usage.len() == 1).then(|| usage.iter().next().unwrap()))
                    .and_then(|(_, u)| u["contextWindow"].as_u64())
                    .filter(|n| *n > 0);
                if let Some(window) = window {
                    s.size = window;
                }
            }
            s.streamed.clear();
            s.compacted = None;
            let delivered = std::mem::take(&mut s.delivered);
            (
                s.turn.as_ref().is_some_and(|t| t.cancelled),
                delivered,
                s.last_error.take(),
            )
        };
        let unfinished = self.state.lock().unwrap().compacting.take();
        if let Some(id) = unfinished {
            let status = if cancelled { "cancelled" } else { "failed" };
            self.compaction(&id, status, json!({}), cx)?;
        }
        if self.state.lock().unwrap().used.is_some() {
            let mut extra = json!({"cost":{"amount":v["total_cost_usd"],"currency":"USD"}});
            // Native API time excludes tools and idle time. Never derive output
            // tokens from context occupancy (which also contains input/cache).
            if let (Some(id), Some(tokens), Some(ms)) = (
                v["uuid"].as_str(),
                v["usage"]["output_tokens"].as_u64(),
                v["duration_api_ms"].as_u64().filter(|ms| *ms > 0),
            ) {
                extra["_meta"] = json!({"_agentworks/throughput":{
                    "version":1,"sampleId":id,"outputTokens":tokens,"elapsedMs":ms,
                    "timing":"api"
                }});
            }
            self.usage(cx, extra)?;
        }
        // A local command such as /context answers in `result` without model output.
        if !delivered
            && v["subtype"] == "success"
            && v["is_error"] != true
            && v["usage"]["output_tokens"].as_u64().unwrap_or(0) == 0
            && let Some(text) = v["result"].as_str().filter(|t| !t.is_empty())
        {
            update(
                cx,
                &self.id,
                json!({"sessionUpdate":"agent_message_chunk","messageId":v["uuid"],"content":{"type":"text","text":text}}),
            )?;
        }
        let text = v["result"].as_str().map(str::to_owned).unwrap_or_else(|| {
            v["errors"]
                .as_array()
                .map(|e| {
                    e.iter()
                        .filter_map(Value::as_str)
                        .collect::<Vec<_>>()
                        .join(", ")
                })
                .filter(|s| !s.is_empty())
                .unwrap_or_else(|| v["subtype"].as_str().unwrap_or("error").to_owned())
        });
        let outcome = if cancelled {
            Ok(json!({"stopReason":"cancelled"}))
        } else if v["is_error"] == true {
            if text.to_ascii_lowercase().contains("run /login") {
                Err(Error::auth_required())
            } else {
                let mut error = Error::internal_error().data(json!({"errorKind":last_error}));
                error.message = text;
                Err(error)
            }
        } else if v["stop_reason"] == "max_tokens" {
            Ok(json!({"stopReason":"max_tokens"}))
        } else if matches!(
            v["subtype"].as_str(),
            Some("success" | "error_during_execution")
        ) {
            Ok(json!({"stopReason":"end_turn"}))
        } else {
            Ok(json!({"stopReason":"max_turn_requests"}))
        };
        let settle = {
            let mut s = self.state.lock().unwrap();
            if let Some(turn) = s.turn.as_mut() {
                turn.outcome = Some(outcome);
            }
            !s.state_events
        };
        if settle { self.settle(cx) } else { Ok(()) }
    }

    /// End the prompt: close what never finished and report the latest outcome.
    fn settle(&self, cx: &AgentConnection) -> Result<()> {
        let (turn, open, agents, detached) = {
            let mut s = self.state.lock().unwrap();
            let mut detached: HashSet<String> = if cx.is_v2() {
                s.agents
                    .values()
                    .filter(|a| a.background && !a.done)
                    .filter_map(|a| a.child.clone())
                    .collect()
            } else {
                HashSet::new()
            };
            // Descendants of a detached child remain independent as well.
            loop {
                let count = detached.len();
                for agent in s.agents.values().filter(|a| !a.done) {
                    if detached.contains(&agent.owner)
                        && let Some(child) = &agent.child
                    {
                        detached.insert(child.clone());
                    }
                }
                if count == detached.len() {
                    break;
                }
            }
            let agents: Vec<String> = s
                .agents
                .iter()
                .filter(|(_, a)| a.background && !a.done && !cx.is_v2())
                .map(|(id, _)| id.clone())
                .collect();
            let (kept, closing): (Vec<_>, Vec<_>) =
                std::mem::take(&mut s.open).into_iter().partition(|id| {
                    s.tools
                        .get(id)
                        .and_then(|tool| tool["session"].as_str())
                        .is_some_and(|owner| detached.contains(owner))
                        || (cx.is_v2() && s.agents.get(id).is_some_and(|a| a.background && !a.done))
                });
            s.open = kept;
            let open: Vec<(String, String)> = closing
                .into_iter()
                .map(|t| {
                    let session = s
                        .tools
                        .get(&t)
                        .and_then(|t| t["session"].as_str())
                        .unwrap_or(&self.id)
                        .to_owned();
                    (t, session)
                })
                .collect();
            (s.turn.take(), open, agents, detached)
        };
        let cancelled = turn.as_ref().is_some_and(|t| t.cancelled);
        for (tool, session) in open {
            let reason = if cancelled {
                "The turn was cancelled before this tool call returned a result."
            } else {
                "Claude ended the turn without returning a result for this tool."
            };
            update(
                cx,
                &session,
                json!({"sessionUpdate":"tool_call_update","toolCallId":tool,"status":"failed","content":[text_content(reason)]}),
            )?;
        }
        for agent in agents {
            self.agent_card(&agent, "failed", cx)?;
        }
        let running: Vec<String> = self
            .state
            .lock()
            .unwrap()
            .agents
            .iter()
            .filter(|(_, a)| {
                a.child
                    .as_ref()
                    .is_none_or(|child| !detached.contains(child))
            })
            .map(|(tool, _)| tool.clone())
            .collect();
        for agent in running {
            self.end_child(&agent, "cancelled", cx)?;
        }
        self.state.lock().unwrap().agents.retain(|_, a| {
            a.child
                .as_ref()
                .is_some_and(|child| detached.contains(child))
        });
        self.questions.lock().unwrap().retain(|_, (owner, task)| {
            if detached.contains(owner) {
                true
            } else {
                task.abort();
                false
            }
        });
        let mut state = self.state.lock().unwrap();
        let background_tools: HashSet<String> = state
            .tools
            .iter()
            .filter(|(_, tool)| {
                tool["session"]
                    .as_str()
                    .is_some_and(|owner| detached.contains(owner))
            })
            .map(|(id, _)| id.clone())
            .collect();
        state.fg_polls.retain(|tool, poll| {
            if background_tools.contains(tool) {
                true
            } else {
                poll.finish();
                false
            }
        });
        drop(state);
        if let Some(turn) = turn {
            let outcome = match turn.outcome {
                _ if cancelled => Ok(json!({"stopReason":"cancelled"})),
                Some(outcome) => outcome,
                None => Ok(json!({"stopReason":"end_turn"})),
            };
            if cx.is_v2() {
                let mut event = json!({"sessionUpdate":"state_update","state":"idle"});
                match &outcome {
                    Ok(value) => event["stopReason"] = value["stopReason"].clone(),
                    Err(error) => {
                        event["stopReason"] = json!("error");
                        event["error"] = serde_json::to_value(error)?;
                    }
                }
                update(cx, &self.id, event)?;
            }
            let _ = turn.done.send(outcome);
        } else {
            cx.state(&self.id, "idle", Some("end_turn"))?;
        }
        Ok(())
    }

    /// Change job `task`, then send what `change` returns to the job's session.
    fn with_job(
        &self,
        task: &str,
        cx: &AgentConnection,
        change: impl FnOnce(&mut Job) -> Vec<Value>,
    ) -> Result<()> {
        let (owner, updates) = {
            let mut s = self.state.lock().unwrap();
            let Some(job) = s.jobs.get_mut(task) else {
                return Ok(());
            };
            let updates = change(job);
            if cx.is_v2() {
                job.publish_v2(task, &updates, cx)?;
                return Ok(());
            }
            (job.owner.clone(), updates)
        };
        for event in updates {
            update(cx, &owner, event)?;
        }
        Ok(())
    }
    /// Record a background task other than a subagent, and announce it once it runs
    /// in the background. Monitor tasks only feed the model, so they stay hidden.
    fn job_started(&self, v: &Value, cx: &AgentConnection, bridge: &Bridge) -> Result<()> {
        let kind = v["task_type"].as_str();
        let Some(task) = nonblank(&v["task_id"]) else {
            return Ok(());
        };
        if !bridge.async_tasks.load(Ordering::Relaxed)
            || v["subagent_type"].is_string()
            || matches!(kind, Some("local_agent" | "local_monitor"))
        {
            return Ok(());
        }
        let background = v["is_backgrounded"]
            .as_bool()
            .unwrap_or(kind != Some("local_bash"));
        {
            let mut s = self.state.lock().unwrap();
            let tool = nonblank(&v["tool_use_id"]);
            let info = tool.and_then(|t| s.tools.get(t)).cloned();
            if info.as_ref().is_some_and(|t| t["name"] == "Monitor") {
                return Ok(());
            }
            let job = s
                .jobs
                .entry(task.into())
                .or_insert_with(|| Job::new(&self.id));
            if let Some(kind) = kind {
                job.task_type = match kind {
                    "local_bash" => "shell",
                    "local_workflow" => "workflow",
                    other => other,
                }
                .into();
            }
            if let Some(name) = nonblank(&v["workflow_name"]).or(nonblank(&v["description"])) {
                job.name = name.into();
            }
            if let Some(tool) = tool.filter(|_| job.tool.is_none()) {
                job.tool = Some(tool.into());
                if let Some(owner) = info.as_ref().and_then(|t| t["session"].as_str()) {
                    job.owner = owner.into();
                }
            }
            if v["skip_transcript"] == true {
                job.transcript = false;
            }
        }
        if background {
            self.with_job(task, cx, |job| job.spawn(task))?;
        }
        Ok(())
    }
    fn job_progress(&self, v: &Value, cx: &AgentConnection) -> Result<()> {
        let task = v["task_id"].as_str().unwrap_or_default();
        self.with_job(task, cx, |job| {
            if !job.announced || terminal(&job.state) {
                return vec![];
            }
            let mut progress = json!({"sessionUpdate":"async_task_progress","asyncTaskId":task});
            for (from, to) in [
                ("description", "description"),
                ("summary", "summary"),
                ("last_tool_name", "lastToolName"),
            ] {
                if let Some(text) = nonblank(&v[from]) {
                    progress[to] = json!(text);
                }
            }
            let usage = &v["usage"];
            if let (Some(total), Some(tools), Some(duration)) = (
                usage["total_tokens"].as_u64(),
                usage["tool_uses"].as_u64(),
                usage["duration_ms"].as_u64(),
            ) {
                progress["usage"] =
                    json!({"totalTokens":total,"toolUses":tools,"durationMs":duration});
            }
            job.output_change(&mut progress);
            if progress.as_object().unwrap().len() > 2 {
                vec![progress]
            } else {
                vec![]
            }
        })
    }
    /// `task_updated`: a task moved to the background, paused, resumed or ended.
    fn job_patch(&self, v: &Value, cx: &AgentConnection) -> Result<()> {
        let task = v["task_id"].as_str().unwrap_or_default();
        let patch = &v["patch"];
        let state = patch["status"].as_str().and_then(job_state);
        self.with_job(task, cx, |job| {
            if let Some(name) = nonblank(&patch["description"]) {
                job.name = name.into();
            }
            let mut updates = vec![];
            if let Some(state) =
                state.filter(|s| !terminal(s) && !terminal(&job.state) && job.state != *s)
            {
                job.state = state.into();
                if job.announced {
                    updates.push(job.state_update(task, None));
                }
            }
            if patch["is_backgrounded"] == true {
                updates.extend(job.spawn(task));
            }
            updates
        })?;
        match state.filter(|s| terminal(s)) {
            Some(state) => self.finish_job(task, state, nonblank(&patch["error"]), false, cx),
            None => Ok(()),
        }
    }
    /// `background_tasks_changed` lists every live background task: a known task in
    /// it went to the background, and an announced task missing from it has ended.
    fn jobs_level(&self, v: &Value, cx: &AgentConnection) -> Result<()> {
        let live: HashSet<&str> = v["tasks"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(|t| t["task_id"].as_str())
            .collect();
        let (promoted, ended): (Vec<String>, Vec<String>) = {
            let s = self.state.lock().unwrap();
            let open = s.jobs.iter().filter(|(_, j)| !terminal(&j.state));
            let (promoted, ended): (Vec<_>, Vec<_>) =
                open.partition(|(id, _)| live.contains(id.as_str()));
            (
                promoted
                    .into_iter()
                    .filter(|(_, j)| !j.announced)
                    .map(|(id, _)| id.clone())
                    .collect(),
                ended
                    .into_iter()
                    .filter(|(_, j)| j.announced)
                    .map(|(id, _)| id.clone())
                    .collect(),
            )
        };
        for task in promoted {
            self.with_job(&task, cx, |job| job.spawn(&task))?;
        }
        for task in ended {
            self.finish_job(&task, "stopped", None, true, cx)?;
        }
        Ok(())
    }
    fn finish_job(
        &self,
        task: &str,
        state: &str,
        summary: Option<&str>,
        level: bool,
        cx: &AgentConnection,
    ) -> Result<()> {
        if cx.is_v2() {
            let output = self
                .state
                .lock()
                .unwrap()
                .jobs
                .get(task)
                .and_then(|j| j.output.clone());
            self.finish_task_streams(task, output.as_deref(), cx)?;
        }
        self.with_job(task, cx, |job| {
            if terminal(&job.state) && (level || !job.by_level) {
                return vec![];
            }
            job.state = state.into();
            job.by_level = level;
            if job.announced {
                vec![job.state_update(task, summary)]
            } else {
                vec![]
            }
        })
    }
    /// The CLI is going away, and its background tasks with it.
    fn end_jobs(&self, cx: &AgentConnection) -> Result<()> {
        let live: Vec<String> = {
            let s = self.state.lock().unwrap();
            s.jobs
                .iter()
                .filter(|(_, j)| j.announced && !terminal(&j.state))
                .map(|(id, _)| id.clone())
                .collect()
        };
        for task in live {
            self.finish_job(&task, "stopped", None, false, cx)?;
        }
        let active_tails: Vec<String> = self
            .state
            .lock()
            .unwrap()
            .bg_tails
            .keys()
            .cloned()
            .collect();
        for task in active_tails {
            self.finish_task_streams(&task, None, cx)?;
        }
        if cx.is_v2() {
            let children = self
                .state
                .lock()
                .unwrap()
                .agents
                .iter()
                .filter(|(_, a)| a.child.is_some() && !a.ended)
                .map(|(tool, _)| tool.clone())
                .collect::<Vec<_>>();
            for tool in children {
                self.agent_card(&tool, "failed", cx)?;
                self.end_child(&tool, "cancelled", cx)?;
            }
        }
        Ok(())
    }
    fn spawn_tail_worker(worker: Arc<TailWorker>, cx: AgentConnection) {
        tokio::spawn(async move {
            loop {
                tokio::select! {
                    _ = worker.stop.notified() => break,
                    _ = tokio::time::sleep(OUTPUT_POLL_INTERVAL) => {}
                }
                if worker.state.lock().unwrap().stopped {
                    break;
                }
                if worker.poll_once(&cx, false).is_err() {
                    break;
                }
            }
        });
    }
    fn start_command_streams(self: &Arc<Self>, v: &Value, cx: &AgentConnection, bridge: &Bridge) {
        if v["task_type"] != "local_bash" {
            return;
        }
        let Some(task_id) = nonblank(&v["task_id"]).map(str::to_owned) else {
            return;
        };
        let Some(tool_id) = nonblank(&v["tool_use_id"]).map(str::to_owned) else {
            return;
        };
        let tool = self.state.lock().unwrap().tools.get(&tool_id).cloned();
        let Some(tool) = tool.filter(|t| matches!(t["name"].as_str(), Some("Bash" | "PowerShell")))
        else {
            return;
        };
        let session_id = tool["session"].as_str().unwrap_or(&self.id).to_owned();
        let parent = tool["parent"].as_str().map(str::to_owned);
        if bridge.terminal_output.load(Ordering::Relaxed) {
            let path = nonblank(&v["output_file"]).map(str::to_owned);
            let mut st = self.state.lock().unwrap();
            let entry = st
                .bg_tails
                .entry(task_id.clone())
                .or_insert_with(|| BgTail {
                    tool_id: tool_id.clone(),
                    session: session_id.clone(),
                    parent: parent.clone(),
                    output_path: path.clone(),
                    terminal_active: false,
                    worker: None,
                });
            if entry.output_path.is_none() {
                entry.output_path = path;
            }
        }
        if v["is_backgrounded"] == false
            && bridge.terminal_output.load(Ordering::Relaxed)
            && bridge.terminal_output_delta.load(Ordering::Relaxed)
        {
            let poll = ForegroundPoll::new(task_id.clone());
            {
                let mut st = self.state.lock().unwrap();
                if st.fg_polls.contains_key(&tool_id) {
                    return;
                }
                st.fg_polls.insert(tool_id.clone(), poll.clone());
            }
            let session = self.clone();
            let cx = cx.clone();
            tokio::spawn(async move {
                loop {
                    tokio::select! {
                        _ = poll.stop.notified() => break,
                        _ = tokio::time::sleep(OUTPUT_POLL_INTERVAL) => {}
                    }
                    if poll.state.lock().unwrap().stopped {
                        break;
                    }
                    let resp = tokio::select! {
                        _ = poll.stop.notified() => break,
                        res = session.control("get_task_output", json!({"task_id":poll.task_id})) => res,
                    };
                    let Ok(resp) = resp else {
                        continue;
                    };
                    let Some(output) = resp["output"].as_str() else {
                        continue;
                    };
                    let Some(total_bytes) = resp["total_bytes"].as_u64().map(|n| n as usize) else {
                        continue;
                    };
                    let truncated = resp["truncated"] == true;
                    let mut ps = poll.state.lock().unwrap();
                    if ps.stopped {
                        break;
                    }
                    if total_bytes < ps.sent_bytes {
                        ps.stopped = true;
                        break;
                    }
                    if let Some((text, replaces)) =
                        compute_task_output_delta(output, total_bytes, truncated, ps.sent_bytes)
                    {
                        ps.sent_bytes = total_bytes;
                        ps.streamed = true;
                        if update(
                            &cx,
                            &session_id,
                            terminal_output_update(&tool_id, parent.as_deref(), &text, replaces),
                        )
                        .is_err()
                        {
                            break;
                        }
                    }
                }
            });
        }
    }
    fn prepare_tail_info(
        &self,
        tool: &Value,
        tool_id: &str,
        block: &Value,
        structured: &Value,
    ) -> Option<(String, Option<String>)> {
        let mut s = self.state.lock().unwrap();
        let named = nonblank(&structured["backgroundTaskId"]).map(str::to_owned);
        let task = named
            .or_else(|| {
                s.jobs
                    .iter()
                    .find(|(_, j)| j.tool.as_deref() == Some(tool_id))
                    .map(|(id, _)| id.clone())
            })
            .or_else(|| {
                s.bg_tails
                    .iter()
                    .find(|(_, t)| t.tool_id == tool_id)
                    .map(|(id, _)| id.clone())
            })?;
        let text_path = output_path(&text_of(&block["content"]), &task);
        let job_path = s.jobs.get(&task).and_then(|j| j.output.clone());
        let tail_path = s.bg_tails.get(&task).and_then(|t| t.output_path.clone());
        let path = tail_path.or(job_path).or(text_path);
        let session = tool["session"].as_str().unwrap_or(&self.id).to_owned();
        let parent = tool["parent"].as_str().map(str::to_owned);
        s.bg_tails.entry(task.clone()).or_insert_with(|| BgTail {
            tool_id: tool_id.to_owned(),
            session,
            parent,
            output_path: path.clone(),
            terminal_active: false,
            worker: None,
        });
        Some((task, path))
    }
    fn activate_tail(
        &self,
        task: &str,
        tool: &Value,
        tool_id: &str,
        output_path: Option<String>,
        cx: &AgentConnection,
    ) {
        let spawn = {
            let mut s = self.state.lock().unwrap();
            let entry = s.bg_tails.entry(task.to_owned()).or_insert_with(|| BgTail {
                tool_id: tool_id.to_owned(),
                session: tool["session"].as_str().unwrap_or(&self.id).to_owned(),
                parent: tool["parent"].as_str().map(str::to_owned),
                output_path: None,
                terminal_active: false,
                worker: None,
            });
            entry.terminal_active = true;
            if entry.output_path.is_none() {
                entry.output_path = output_path;
            }
            if entry.worker.is_none()
                && let Some(path) = entry.output_path.clone()
            {
                let worker = TailWorker::new(
                    path,
                    entry.session.clone(),
                    entry.tool_id.clone(),
                    entry.parent.clone(),
                );
                entry.worker = Some(worker.clone());
                Some(worker)
            } else {
                None
            }
        };
        if let Some(worker) = spawn {
            Self::spawn_tail_worker(worker, cx.clone());
        }
    }
    fn attach_tail_output(&self, task: &str, path: &str, cx: &AgentConnection) {
        let spawn = {
            let mut s = self.state.lock().unwrap();
            let Some(entry) = s.bg_tails.get_mut(task) else {
                return;
            };
            if entry.output_path.is_none() {
                entry.output_path = Some(path.to_owned());
            }
            if entry.terminal_active && entry.worker.is_none() {
                let worker = TailWorker::new(
                    path.to_owned(),
                    entry.session.clone(),
                    entry.tool_id.clone(),
                    entry.parent.clone(),
                );
                entry.worker = Some(worker.clone());
                Some(worker)
            } else {
                None
            }
        };
        if let Some(worker) = spawn {
            Self::spawn_tail_worker(worker, cx.clone());
        }
    }
    fn reconcile_tails(&self, v: &Value, cx: &AgentConnection) -> Result<()> {
        let live: HashSet<&str> = v["tasks"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(|t| t["task_id"].as_str())
            .collect();
        let ended: Vec<String> = self
            .state
            .lock()
            .unwrap()
            .bg_tails
            .iter()
            .filter(|(id, t)| t.terminal_active && !live.contains(id.as_str()))
            .map(|(id, _)| id.clone())
            .collect();
        for task in ended {
            self.finish_task_streams(&task, None, cx)?;
        }
        Ok(())
    }
    fn finish_task_streams(
        &self,
        task: &str,
        output_file: Option<&str>,
        cx: &AgentConnection,
    ) -> Result<()> {
        let tail = {
            let mut s = self.state.lock().unwrap();
            s.ended_tasks.insert(task.to_owned());
            let fg_keys: Vec<String> = s
                .fg_polls
                .iter()
                .filter(|(_, p)| p.task_id == task)
                .map(|(k, _)| k.clone())
                .collect();
            for k in fg_keys {
                if let Some(poll) = s.fg_polls.get(&k) {
                    poll.finish();
                }
            }
            s.bg_tails.remove(task)
        };
        if let Some(bg) = tail
            && bg.terminal_active
        {
            if let Some(worker) = bg.worker {
                worker.finish(cx)?;
            } else if let Some(path) = output_file.map(str::to_owned).or(bg.output_path) {
                let worker = TailWorker::new(
                    path,
                    bg.session.clone(),
                    bg.tool_id.clone(),
                    bg.parent.clone(),
                );
                worker.finish(cx)?;
            }
            update(
                cx,
                &bg.session,
                terminal_exit_update(&bg.tool_id, bg.parent.as_deref(), None),
            )?;
        }
        Ok(())
    }
    /// The job of a Bash result, which names the task of a backgrounded command and
    /// its output file. Returns whether the command runs in the background.
    fn background_result(
        &self,
        tool: &Value,
        tool_id: &str,
        block: &Value,
        structured: &Value,
        cx: &AgentConnection,
        bridge: &Bridge,
    ) -> Result<bool> {
        if !bridge.async_tasks.load(Ordering::Relaxed)
            || !matches!(tool["name"].as_str(), Some("Bash" | "PowerShell"))
        {
            return Ok(false);
        }
        let named = nonblank(&structured["backgroundTaskId"]);
        let task = {
            let mut s = self.state.lock().unwrap();
            let task = named.map(str::to_owned).or_else(|| {
                s.jobs
                    .iter()
                    .find(|(_, j)| j.tool.as_deref() == Some(tool_id))
                    .map(|(id, _)| id.clone())
            });
            let Some(task) = task else {
                return Ok(tool["input"]["run_in_background"] == true && block["is_error"] != true);
            };
            let owner = tool["session"].as_str().unwrap_or(&self.id).to_owned();
            let job = s.jobs.entry(task.clone()).or_insert_with(|| {
                let mut job = Job::new(&owner);
                job.task_type = "shell".into();
                let input = &tool["input"];
                if let Some(name) = nonblank(&input["description"]).or(nonblank(&input["command"]))
                {
                    job.name = name.into();
                }
                job
            });
            job.tool.get_or_insert_with(|| tool_id.into());
            if job.output.is_none() {
                job.output = output_path(&text_of(&block["content"]), &task);
            }
            task
        };
        let mut backgrounded = false;
        self.with_job(&task, cx, |job| {
            let mut updates = if named.is_some() {
                job.spawn(&task)
            } else {
                vec![]
            };
            backgrounded = job.announced;
            if job.announced && !terminal(&job.state) {
                let mut progress =
                    json!({"sessionUpdate":"async_task_progress","asyncTaskId":task});
                job.output_change(&mut progress);
                if progress.get("outputFilePath").is_some() {
                    updates.push(progress);
                }
            }
            updates
        })?;
        Ok(backgrounded)
    }

    fn agent_text(&self, parent: &str, text: &str, cx: &AgentConnection) -> Result<()> {
        let known = {
            let mut s = self.state.lock().unwrap();
            s.agents.get_mut(parent).map(|a| {
                if !a.log.is_empty() {
                    a.log.push_str("\n\n");
                }
                a.log.push_str(text);
            })
        };
        match known {
            Some(()) if !text.is_empty() => self.agent_card(parent, "in_progress", cx),
            _ => Ok(()),
        }
    }
    /// The Agent tool card: its prompt, then what the subagent has said so far.
    fn agent_card(&self, id: &str, status: &str, cx: &AgentConnection) -> Result<()> {
        let (owner, content): (String, Vec<Value>) = {
            let s = self.state.lock().unwrap();
            let Some(agent) = s.agents.get(id) else {
                return Ok(());
            };
            let content = agent
                .prompt
                .iter()
                .chain(Some(&agent.log).filter(|l| !l.is_empty()))
                .map(|t| text_content(t))
                .collect();
            (agent.owner.clone(), content)
        };
        update(
            cx,
            &owner,
            json!({"sessionUpdate":"tool_call_update","toolCallId":id,"status":status,"content":content}),
        )
    }
    /// Announce the native child session for Agent call `tool`, once. Returns
    /// whether it was announced now.
    fn announce(
        &self,
        tool: &str,
        task: &str,
        title: Option<&str>,
        prompt: Option<&str>,
        cx: &AgentConnection,
    ) -> Result<bool> {
        let announcement = {
            let mut s = self.state.lock().unwrap();
            s.agents.get_mut(tool).and_then(|agent| {
                if task.is_empty() || agent.child.is_some() {
                    return None;
                }
                agent.child = Some(task.to_owned());
                let description = prompt.or(agent.prompt.as_deref()).unwrap_or("");
                Some((agent.owner.clone(), json!({"sessionUpdate":"subagent_update","sessionId":task,"title":title.unwrap_or("Subagent"),"description":description,"capabilities":{},"state":{"state":"running"}})))
            })
        };
        let Some((owner, announcement)) = announcement else {
            return Ok(false);
        };
        update(cx, &owner, announcement)?;
        cx.state(task, "running", None)?;
        if self
            .state
            .lock()
            .unwrap()
            .agents
            .get(tool)
            .is_some_and(|a| a.background)
        {
            cx.background(
                &owner,
                &format!("subagent:{task}"),
                Some(json!({"type":"subagent","sessionId":task})),
            )?;
        }
        Ok(true)
    }
    /// Report a native child session idle once; it stays a readable tab.
    fn end_child(&self, tool: &str, stop: &str, cx: &AgentConnection) -> Result<()> {
        let ended = {
            let mut s = self.state.lock().unwrap();
            s.agents.get_mut(tool).and_then(|a| {
                a.done = true;
                if a.ended {
                    return None;
                }
                a.ended = true;
                Some((a.owner.clone(), a.child.clone()?))
            })
        };
        match ended {
            Some((owner, child)) => {
                cx.state(&child, "idle", Some(stop))?;
                cx.background(&owner, &format!("subagent:{child}"), None)?;
                update(
                    cx,
                    &owner,
                    json!({"sessionUpdate":"subagent_update","sessionId":child,"state":{"state":"idle","stopReason":stop}}),
                )
            }
            None => Ok(()),
        }
    }
}

impl Bridge {
    fn is_subagent(&self, id: &str) -> bool {
        let sessions: Vec<_> = self.sessions.lock().unwrap().values().cloned().collect();
        sessions.into_iter().any(|s| {
            s.state
                .lock()
                .unwrap()
                .agents
                .values()
                .any(|a| a.child.as_deref() == Some(id))
        })
    }
    fn session(&self, p: &Value) -> Result<Arc<Session>> {
        let id = field(p, "sessionId")?;
        if let Some(session) = self.sessions.lock().unwrap().get(id).cloned() {
            if self.protocol.version() == 2 && session.state.lock().unwrap().closed {
                return Err(Error::resource_not_found(Some(id.to_owned())));
            }
            return Ok(session);
        }
        if self.is_subagent(id) {
            return Err(invalid("Subagent sessions cannot be addressed directly"));
        }
        Err(Error::resource_not_found(Some(id.to_owned())))
    }

    async fn dispatch(
        self: &Arc<Self>,
        method: &str,
        p: Value,
        cx: &AgentConnection,
    ) -> Result<Value> {
        if !cx.is_v2() || method != "session/prompt" || p["idempotencyKey"].is_null() {
            return self.request(method, p, cx).await;
        }
        let id = field(&p, "sessionId")?.to_owned();
        let key = field(&p, "idempotencyKey")?.to_owned();
        // Idempotency never reactivates a closed or deleted session.
        self.session(&p)?;
        let (sender, mut receiver, first) = {
            let mut insertions = self.insertions.lock().unwrap();
            match insertions.entry((id.clone(), key.clone())) {
                std::collections::hash_map::Entry::Occupied(entry) => {
                    if entry.get().prompt != p["prompt"] {
                        return Err(invalid(
                            "Idempotency key was already used for another prompt",
                        ));
                    }
                    let sender = entry.get().response.clone();
                    (sender.clone(), sender.subscribe(), false)
                }
                std::collections::hash_map::Entry::Vacant(entry) => {
                    let (sender, receiver) = tokio::sync::watch::channel(None);
                    entry.insert(Insertion {
                        prompt: p["prompt"].clone(),
                        response: sender.clone(),
                    });
                    (sender, receiver, true)
                }
            }
        };
        if first {
            let result = self.request(method, p, cx).await;
            sender.send_replace(Some(result.clone()));
            // Rejections before insertion may be corrected and retried.
            if result.is_err() {
                self.insertions.lock().unwrap().remove(&(id, key));
            }
            result
        } else {
            loop {
                if let Some(result) = receiver.borrow_and_update().clone() {
                    return result;
                }
                receiver
                    .changed()
                    .await
                    .map_err(|_| failure("Prompt insertion interrupted"))?;
            }
        }
    }

    async fn request(
        self: &Arc<Self>,
        method: &str,
        p: Value,
        cx: &AgentConnection,
    ) -> Result<Value> {
        if method != "initialize" && self.protocol.version() == 0 {
            return Err(invalid("Initialize the ACP connection first"));
        }
        if cx.is_v2() && matches!(method, "session/load" | "session/set_mode" | "authenticate") {
            return Err(Error::method_not_found());
        }
        match method {
            "initialize" => {
                let version = self.protocol.negotiate(&p)?;
                let v2 = version == 2;
                let caps = &p[if v2 {
                    "capabilities"
                } else {
                    "clientCapabilities"
                }];
                self.form
                    .store(caps["elicitation"]["form"].is_object(), Ordering::Relaxed);
                self.terminal_output.store(
                    v2 || caps["_meta"]["terminal_output"] == true,
                    Ordering::Relaxed,
                );
                self.terminal_output_delta.store(
                    v2 || caps["_meta"]["terminal_output_delta"] == true,
                    Ordering::Relaxed,
                );
                self.subagents
                    .store(v2 || caps["subagents"].is_object(), Ordering::Relaxed);
                self.compaction.store(
                    v2 || caps["session"]["compaction"].is_object(),
                    Ordering::Relaxed,
                );
                self.notices.store(
                    v2 || caps["session"]["notices"].is_object(),
                    Ordering::Relaxed,
                );
                let air = &caps["_meta"]["jetbrains"]["air"];
                let async_tasks = air["version"].as_u64().is_some_and(|v| v >= 1)
                    && air["capabilities"]
                        .as_array()
                        .is_some_and(|c| c.iter().any(|c| c == "asyncTasks"));
                let async_tasks = if v2 {
                    caps["_meta"]["agentworks"]["asyncTasks"] == 1
                } else {
                    async_tasks
                };
                self.async_tasks.store(v2 || async_tasks, Ordering::Relaxed);
                let mut response = json!({"protocolVersion":1,"agentInfo":{"name":"agentworks-claude-acp","title":"Claude Agent","version":env!("CARGO_PKG_VERSION")},
                    "agentCapabilities":{"loadSession":true,"promptCapabilities":{"image":true,"embeddedContext":true},"mcpCapabilities":{"http":true,"sse":true},
                        "sessionCapabilities":{"list":{},"resume":{},"close":{},"delete":{},"fork":{},"additionalDirectories":{},"systemPrompt":{"mode":{"override":{}}}}},
                    "authMethods":[]});
                if async_tasks {
                    response["_meta"] =
                        json!({"jetbrains":{"air":{"version":1,"capabilities":["asyncTasks"]}}});
                }
                if v2 {
                    response = json!({"protocolVersion":2,"info":response["agentInfo"],
                        "capabilities":{"session":{"prompt":{"image":{},"embeddedContext":{}},"mcp":{"stdio":{},"http":{}},"delete":{},"fork":{},"additionalDirectories":{},"systemPrompt":{"mode":{"override":{}}}}},"authMethods":[]});
                }
                Ok(response)
            }
            "authenticate" => Err(invalid(
                "Use the host Claude sign-in (claude auth login) or ANTHROPIC_API_KEY",
            )),
            "session/new" | "session/resume" | "session/load" | "session/fork" => {
                self.open(method, p, cx).await
            }
            "session/close" | "session/delete" => {
                let id = field(&p, "sessionId")?;
                let live = self.sessions.lock().unwrap().get(id).cloned();
                if let Some(live) = live {
                    live.cancel_epoch.fetch_add(1, Ordering::SeqCst);
                    if cx.is_v2() {
                        live.state.lock().unwrap().closed = true;
                    }
                    if live.busy() {
                        if !cx.is_v2() {
                            return Err(invalid(
                                "Cancel the active turn before closing or deleting its session",
                            ));
                        }
                        if let Some(turn) = live.state.lock().unwrap().turn.as_mut() {
                            turn.cancelled = true;
                        }
                        live.control("interrupt", json!({})).await?;
                        let _drained =
                            tokio::time::timeout(Duration::from_secs(5), live.prompts.lock())
                                .await
                                .map_err(|_| failure("Claude did not finish cancellation"))?;
                    }
                    self.sessions.lock().unwrap().remove(id);
                    let _ = live.end_jobs(cx);
                    live.kill().await;
                }
                if method == "session/delete" {
                    self.insertions
                        .lock()
                        .unwrap()
                        .retain(|(session, _), _| session != id);
                    if let Some(path) = find_transcript(id) {
                        std::fs::remove_file(&path).map_err(failure)?;
                        let _ = std::fs::remove_dir_all(path.with_extension(""));
                    }
                }
                Ok(json!({}))
            }
            "session/list" => list_sessions(p["cwd"].as_str(), p["cursor"].as_str()),
            "session/set_config_option" | "session/set_mode" => {
                if cx.is_v2() && p["type"] != "id" {
                    return Err(invalid("Claude config options require type id"));
                }
                let s = self.session(&p)?;
                let (key, value) = if method == "session/set_mode" {
                    ("mode", p["modeId"].clone())
                } else {
                    (field(&p, "configId")?, p["value"].clone())
                };
                let value = value
                    .as_str()
                    .ok_or_else(|| invalid("Unknown config value"))?
                    .to_owned();
                let offered = config_options(&s.state.lock().unwrap())
                    .as_array()
                    .unwrap()
                    .iter()
                    .any(|o| {
                        o["id"] == key
                            && o["options"].as_array().is_some_and(|opts| {
                                opts.iter().any(|o| o["value"] == value.as_str())
                            })
                    });
                if !offered {
                    return Err(invalid("Unknown config value"));
                }
                match key {
                    "mode" => {
                        let mode = if value == "auto" && !s.supports_auto() {
                            "acceptEdits"
                        } else {
                            value.as_str()
                        };
                        let response = s
                            .control("set_permission_mode", json!({"mode":mode}))
                            .await?;
                        let actual = nonblank(&response["mode"]).unwrap_or(mode);
                        s.set_mode_state(actual, cx)?;
                    }
                    "model" => {
                        s.control("set_model", json!({"model":value})).await?;
                        let (effort_reset, clamp) = {
                            let mut st = s.state.lock().unwrap();
                            st.model = value.clone();
                            st.size = default_window(model_info(&st), &value);
                            let effort_ok = st.effort == "default"
                                || efforts(model_info(&st)).iter().any(|e| e == &st.effort);
                            if !effort_ok {
                                st.effort = "default".into();
                            }
                            (
                                !effort_ok,
                                st.mode == "auto"
                                    && model_info(&st)
                                        .is_none_or(|m| m["supportsAutoMode"] != true),
                            )
                        };
                        if effort_reset {
                            s.control(
                                "apply_flag_settings",
                                json!({"settings":{"effortLevel":null}}),
                            )
                            .await?;
                        }
                        if clamp {
                            s.control("set_permission_mode", json!({"mode":"acceptEdits"}))
                                .await?;
                            s.set_mode_state("acceptEdits", cx)?;
                        }
                        s.refresh_window();
                    }
                    "effort" => {
                        let level = if value == "default" {
                            Value::Null
                        } else {
                            json!(value)
                        };
                        s.control(
                            "apply_flag_settings",
                            json!({"settings":{"effortLevel":level}}),
                        )
                        .await?;
                        s.state.lock().unwrap().effort = value.clone();
                    }
                    _ => return Err(invalid("Unsupported config option")),
                }
                let options = config_options(&s.state.lock().unwrap());
                update(
                    cx,
                    &s.id,
                    json!({"sessionUpdate":"config_option_update","configOptions":options}),
                )?;
                Ok(if method == "session/set_mode" {
                    json!({})
                } else {
                    json!({"configOptions":options})
                })
            }
            "session/prompt" => {
                let s = self.session(&p)?;
                let content = prompt_content(&p["prompt"])?;
                let epoch = p["_agentworksCancelEpoch"]
                    .as_u64()
                    .unwrap_or_else(|| s.cancel_epoch.load(Ordering::SeqCst));
                let serial = if cx.is_v2() {
                    Some(s.prompts.clone().lock_owned().await)
                } else {
                    None
                };
                if epoch != s.cancel_epoch.load(Ordering::SeqCst) {
                    return Err(Error::request_cancelled());
                }
                let (tx, rx) = oneshot::channel();
                {
                    let mut st = s.state.lock().unwrap();
                    if st.closed {
                        return Err(failure("Claude Code exited; reopen the session"));
                    }
                    if st.turn.is_some() {
                        return Err(invalid("A turn is already running"));
                    }
                    st.turn = Some(Turn {
                        cancelled: false,
                        running: false,
                        outcome: None,
                        done: tx,
                    });
                    st.delivered = false;
                    st.last_error = None;
                }
                let message_id = uuid::Uuid::new_v4().to_string();
                if cx.is_v2() {
                    update(
                        cx,
                        &s.id,
                        json!({"sessionUpdate":"user_message","messageId":message_id,"content":p["prompt"]}),
                    )?;
                    cx.state(&s.id, "running", None)?;
                }
                let sent = s.write(json!({"type":"user","uuid":message_id,"message":{"role":"user","content":content},"parent_tool_use_id":null,"session_id":s.id,"origin":{"kind":"human"}})).await;
                if let Err(e) = sent {
                    s.state.lock().unwrap().turn = None;
                    if cx.is_v2() {
                        update(
                            cx,
                            &s.id,
                            json!({"sessionUpdate":"state_update","state":"idle","stopReason":"error","error":serde_json::to_value(&e)?}),
                        )?;
                        return Ok(json!({"messageId":message_id}));
                    }
                    return Err(e);
                }
                if cx.is_v2() {
                    // Keep the queue lock until native completion, independently
                    // of the acceptance response's lifetime.
                    tokio::spawn(async move {
                        let _serial = serial;
                        let _ = rx.await;
                    });
                    Ok(json!({"messageId":message_id}))
                } else {
                    rx.await.map_err(|_| failure("Claude turn disconnected"))?
                }
            }

            "terminal/cancel" | "tool_call/cancel" if cx.is_v2() => {
                self.cancel_entity(method, &p, cx).await
            }
            "_session/async_task/stop" => {
                let s = self.session(&p)?;
                let task = field(&p, "asyncTaskId")?.to_owned();
                let claimed = s
                    .state
                    .lock()
                    .unwrap()
                    .jobs
                    .get_mut(&task)
                    .filter(|j| j.announced && !j.stopping && !terminal(&j.state))
                    .map(|j| j.stopping = true)
                    .is_some();
                if !claimed {
                    return Ok(json!({"stopped":false}));
                }
                let stopped = s.control("stop_task", json!({"task_id":task})).await;
                if let Some(job) = s.state.lock().unwrap().jobs.get_mut(&task) {
                    job.stopping = false;
                }
                stopped?;
                s.finish_job(&task, "stopped", None, false, cx)?;
                Ok(json!({"stopped":true}))
            }
            _ => Err(Error::method_not_found()),
        }
    }

    async fn open(self: &Arc<Self>, method: &str, p: Value, cx: &AgentConnection) -> Result<Value> {
        if cx.is_v2()
            && method == "session/resume"
            && !p["replayFrom"].is_null()
            && p["replayFrom"] != json!({"type":"start"})
        {
            return Err(invalid("Only replayFrom start is supported"));
        }
        let replay_requested = method == "session/load"
            || (cx.is_v2() && method == "session/resume" && p["replayFrom"].is_object());
        let roots = workspace_roots(&p)?;
        let cwd = roots[0].clone();
        if !Path::new(&cwd).is_dir() {
            return Err(invalid("cwd must be an existing directory"));
        }
        if method == "session/fork" {
            if !p["cursorId"].is_null() {
                return Err(invalid(
                    "Cursor-based forks are not supported; use an explicit message boundary",
                ));
            }
            let source = field(&p, "sessionId")?;
            if self.is_subagent(source) {
                return Err(invalid("Subagent sessions cannot be forked directly"));
            }
            if self
                .sessions
                .lock()
                .unwrap()
                .get(source)
                .is_some_and(|s| s.busy())
            {
                return Err(invalid("Cannot fork an active session"));
            }
        }
        let requested = p["sessionId"].as_str().map(str::to_owned);
        let (id, resume) = match method {
            "session/new" => (uuid::Uuid::new_v4().to_string(), false),
            "session/fork" => (
                fork_transcript(
                    field(&p, "sessionId")?,
                    &cwd,
                    &p["_meta"]["jetbrains"]["air"]["fork"],
                )?,
                true,
            ),
            _ => {
                let id = requested.clone().unwrap_or_default();
                if self.is_subagent(&id) {
                    return Err(invalid("Subagent sessions cannot be addressed directly"));
                }
                let live = self.sessions.lock().unwrap().get(&id).cloned();
                if let Some(live) = live {
                    if live.busy() && !cx.is_v2() {
                        return Err(invalid("Cannot replay an active session"));
                    }
                    if replay_requested {
                        replay(&live, cx, self)?;
                    }
                    cx.state(&live.id, &cx.current_state(&live.id), None)?;
                    return Ok(session_response(&live));
                }
                if !project_dir(&cwd).join(format!("{id}.jsonl")).is_file()
                    && !move_transcript(&config_dir().join("projects"), &id, &project_dir(&cwd))?
                {
                    return Err(Error::resource_not_found(Some(id)));
                }
                (id, true)
            }
        };
        let settings = settings(&cwd)?;
        // Claude Code refuses bypass mode as root only on Unix.
        #[cfg(unix)]
        let root = unsafe { libc::geteuid() } == 0;
        #[cfg(not(unix))]
        let root = false;
        let allow_bypass = (!root || std::env::var_os("IS_SANDBOX").is_some())
            && settings["permissions"]["disableBypassPermissionsMode"] != "disable";
        let mut command = Command::new(
            std::env::var_os("CLAUDE_CODE_EXECUTABLE").unwrap_or_else(|| "claude".into()),
        );
        command.args([
            "--output-format",
            "stream-json",
            "--verbose",
            "--input-format",
            "stream-json",
            "--include-partial-messages",
            "--permission-prompt-tool",
            "stdio",
            "--setting-sources",
            "user,project,local",
        ]);
        command.args([if resume { "--resume" } else { "--session-id" }, &id]);
        for root in &roots[1..] {
            command.args(["--add-dir", root]);
        }
        // Claude Code does not store the prompt, so every open request carries it.
        if let Some((flag, text)) = system_prompt(&p["systemPrompt"])? {
            command.args([flag, &text]);
        }
        let servers = mcp_servers(&p, &settings)?;
        if !servers.is_empty() {
            command.args(["--mcp-config", &json!({"mcpServers":servers}).to_string()]);
        }
        if allow_bypass {
            command.arg("--allow-dangerously-skip-permissions");
        }
        if !self.form.load(Ordering::Relaxed) {
            command.args(["--disallowedTools", "AskUserQuestion"]);
        }
        let mut child = command
            .current_dir(&cwd)
            .env("CLAUDE_CODE_ENTRYPOINT", "sdk-rust")
            .env("CLAUDE_CODE_EMIT_SESSION_STATE_EVENTS", "1")
            .env_remove("CLAUDECODE")
            .stdin(ProcessStdio::piped())
            .stdout(ProcessStdio::piped())
            .stderr(ProcessStdio::inherit())
            .kill_on_drop(true)
            .spawn()
            .map_err(failure)?;
        let output = child.stdout.take().unwrap();
        let session = Arc::new(Session {
            id: id.clone(),
            cwd: cwd.clone(),
            input: Arc::new(AsyncMutex::new(child.stdin.take().unwrap())),
            child: Arc::new(AsyncMutex::new(child)),
            next: AtomicU64::new(1),
            pending: Mutex::default(),
            questions: Mutex::default(),
            prompts: Arc::new(AsyncMutex::new(())),
            cancel_epoch: AtomicU64::new(0),
            state: Mutex::new(State {
                allow_bypass,
                effort: "default".into(),
                ..Default::default()
            }),
        });
        tokio::spawn(session.clone().read(output, cx.clone(), self.clone()));
        let init = match session
            .control("initialize", json!({"forwardSubagentText":true}))
            .await
        {
            Ok(init) => init,
            Err(e) => {
                session.kill().await;
                return Err(e);
            }
        };
        {
            let mut st = session.state.lock().unwrap();
            st.models = init["models"].as_array().cloned().unwrap_or_default();
            st.model = current_model(&st.models, &settings);
            st.mode = init["current_permission_mode"]
                .as_str()
                .unwrap_or("default")
                .into();
            if let Some(effort) = settings["effortLevel"]
                .as_str()
                .filter(|e| efforts(model_info(&st)).iter().any(|l| l == e))
            {
                st.effort = effort.into();
            }
            st.size = default_window(model_info(&st), &st.model.clone());
        }
        let clamped = {
            let mode = session.state.lock().unwrap().mode.clone();
            if mode == "auto" && !session.supports_auto() {
                Some("acceptEdits")
            } else if mode == "bypassPermissions" && !allow_bypass {
                Some("default")
            } else {
                None
            }
        };
        if let Some(target) = clamped {
            let response = session
                .control("set_permission_mode", json!({"mode":target}))
                .await?;
            let actual = nonblank(&response["mode"]).unwrap_or(target);
            session.state.lock().unwrap().mode = actual.into();
        }
        self.sessions
            .lock()
            .unwrap()
            .insert(id.clone(), session.clone());
        session.refresh_window();
        if replay_requested {
            replay(&session, cx, self)?;
        }
        if method == "session/resume" {
            cx.state(&id, "idle", None)?;
        }
        session.warn_failed_mcp(&init["mcp_servers"], cx, self)?;
        let available = {
            let mut st = session.state.lock().unwrap();
            st.commands = init["commands"].as_array().cloned().unwrap_or_default();
            commands(&st.commands, &st.terminal_commands)
        };

        update(
            cx,
            &id,
            json!({"sessionUpdate":"available_commands_update","availableCommands":available}),
        )?;
        Ok(session_response(&session))
    }
}

fn session_response(s: &Session) -> Value {
    let st = s.state.lock().unwrap();
    json!({"sessionId":s.id,"configOptions":config_options(&st),"availableCommands":commands(&st.commands,&st.terminal_commands),"modes":{"currentModeId":st.mode,"availableModes":modes(st.allow_bypass).iter().map(|(id,name,description)|json!({"id":id,"name":name,"description":description})).collect::<Vec<_>>()}})
}
fn modes(allow_bypass: bool) -> Vec<(&'static str, &'static str, &'static str)> {
    let mut modes = vec![
        ("default", "Manual", "Always ask before making changes"),
        (
            "acceptEdits",
            "Accept edits",
            "Automatically accept all file edits",
        ),
        ("plan", "Plan", "Create a plan before making changes"),
        ("auto", "Auto", "Claude handles permission decisions"),
    ];
    if allow_bypass {
        modes.push((
            "bypassPermissions",
            "Bypass permissions",
            "Accepts all permissions",
        ));
    }
    modes
}
fn model_info(s: &State) -> Option<&Value> {
    s.models.iter().find(|m| m["value"] == s.model.as_str())
}
fn efforts(info: Option<&Value>) -> Vec<String> {
    info.filter(|m| m["supportsEffort"] == true)
        .and_then(|m| m["supportedEffortLevels"].as_array())
        .into_iter()
        .flatten()
        .filter_map(|l| l.as_str().map(str::to_owned))
        .collect()
}
fn default_window(info: Option<&Value>, model: &str) -> u64 {
    let resolved = info
        .and_then(|m| m["resolvedModel"].as_str())
        .unwrap_or(model);
    if resolved.contains("[1m]") || model.contains("[1m]") {
        1_000_000
    } else {
        200_000
    }
}
fn config_options(s: &State) -> Value {
    let mut mode_options: Vec<_> = modes(s.allow_bypass)
        .iter()
        .map(|(id, name, description)| json!({"value":id,"name":name,"description":description}))
        .collect();
    if !s.mode.is_empty() && !mode_options.iter().any(|m| m["value"] == s.mode.as_str()) {
        mode_options.push(json!({"value":s.mode,"name":s.mode}));
    }
    let mut models: Vec<_> = s
        .models
        .iter()
        .map(|m| json!({"value":m["value"],"name":m["displayName"],"description":m["description"]}))
        .collect();
    if model_info(s).is_none() && !s.model.is_empty() {
        models.push(json!({"value":s.model,"name":s.model}));
    }
    let mut options = vec![
        json!({"id":"mode","name":"Mode","description":"Session permission mode","category":"mode","type":"select","currentValue":s.mode,"options":mode_options}),
        json!({"id":"model","name":"Model","description":"AI model to use","category":"model","type":"select","currentValue":s.model,"options":models}),
    ];
    let levels = efforts(model_info(s));
    if !levels.is_empty() {
        let mut choices = vec![json!({"value":"default","name":"Default"})];
        choices.extend(levels.iter().map(|l| {
            let mut name: Vec<char> = l.chars().collect();
            name[0] = name[0].to_ascii_uppercase();
            json!({"value":l,"name":name.into_iter().collect::<String>()})
        }));
        options.push(json!({"id":"effort","name":"Effort","description":"Available effort levels for this model","category":"thought_level","type":"select","currentValue":s.effort,"options":choices}));
    }
    json!(options)
}
fn current_model(models: &[Value], settings: &Value) -> String {
    let preference = std::env::var("ANTHROPIC_MODEL")
        .ok()
        .filter(|m| !m.is_empty())
        .or_else(|| settings["model"].as_str().map(str::to_owned));
    if let Some(preference) = preference {
        let found = models.iter().find(|m| {
            [&m["value"], &m["resolvedModel"]].iter().any(|v| {
                v.as_str()
                    .is_some_and(|v| v.eq_ignore_ascii_case(&preference))
            })
        });
        return found
            .and_then(|m| m["value"].as_str())
            .unwrap_or(&preference)
            .to_owned();
    }
    models
        .first()
        .and_then(|m| m["value"].as_str())
        .unwrap_or("default")
        .to_owned()
}
fn commands(list: &[Value], terminal_commands: &HashSet<String>) -> Vec<Value> {
    list.iter()
        .filter_map(|c| {
            let mut name = c["name"].as_str()?.to_owned();
            if terminal_commands.contains(&name)
                || (c["builtin"] == true && HIDDEN_BUILT_IN_COMMANDS.contains(&name.as_str()))
            {
                return None;
            }
            if let Some(prompt) = name.strip_suffix(" (MCP)") {
                name = format!("mcp:{prompt}");
            }
            let hint = match &c["argumentHint"] {
                Value::String(s) if !s.is_empty() => Some(s.clone()),
                Value::Array(a) if !a.is_empty() => Some(a.iter().filter_map(Value::as_str).collect::<Vec<_>>().join(" ")),
                _ => None,
            };
            Some(json!({"name":name,"description":c["description"].as_str().unwrap_or(""),"input":hint.map(|h|json!({"hint":h}))}))
        })
        .collect()
}
/// An ACP `systemPrompt` as the CLI flag that appends to or replaces Claude Code's own.
fn system_prompt(prompt: &Value) -> Result<Option<(&'static str, String)>> {
    if prompt.is_null() {
        return Ok(None);
    }
    let flag = match prompt["mode"].as_str() {
        Some("append") => "--append-system-prompt",
        Some("override") => "--system-prompt",
        _ => return Err(invalid("Unsupported systemPrompt mode")),
    };
    let text = prompt["content"]
        .as_array()
        .ok_or_else(|| invalid("systemPrompt content must be an array"))?
        .iter()
        .map(|b| match b["type"].as_str() {
            Some("text") => field(b, "text"),
            _ => Err(invalid("systemPrompt content must be text")),
        })
        .collect::<Result<Vec<_>>>()?
        .join("\n\n");
    Ok(Some((flag, text)))
}
fn mcp_denied(settings: &Value) -> HashSet<String> {
    [
        "deniedMcpServers",
        "disabledMcpjsonServers",
        "disabledMcpServers",
    ]
    .iter()
    .flat_map(|key| settings[*key].as_array().into_iter().flatten())
    .filter_map(|v| {
        v.as_str()
            .or_else(|| v["serverName"].as_str())
            .map(str::to_owned)
    })
    .collect()
}
fn mcp_servers(p: &Value, settings: &Value) -> Result<Map<String, Value>> {
    let denied = mcp_denied(settings);
    let mut servers = Map::new();
    for server in p["mcpServers"].as_array().into_iter().flatten() {
        let name = field(server, "name")?;
        if denied.contains(name) {
            continue;
        }
        let value = match server["type"].as_str() {
            None | Some("stdio") => {
                json!({"type":"stdio","command":field(server,"command")?,"args":server["args"].as_array().cloned().unwrap_or_default(),"env":name_values(&server["env"])})
            }
            Some(kind @ ("http" | "sse")) => {
                json!({"type":kind,"url":field(server,"url")?,"headers":name_values(&server["headers"])})
            }
            _ => return Err(invalid("Unsupported MCP transport")),
        };
        servers.insert(name.into(), value);
    }
    Ok(servers)
}
fn prompt_content(blocks: &Value) -> Result<Vec<Value>> {
    let mut content = vec![];
    let mut context = vec![];
    for b in blocks
        .as_array()
        .ok_or_else(|| invalid("prompt must be an array"))?
    {
        match b["type"].as_str() {
            Some("text") => {
                let text = field(b, "text")?;
                // /mcp:server:prompt args -> /server:prompt (MCP) args, as Claude names MCP prompts.
                let text = match text.strip_prefix("/mcp:").and_then(|t| t.split_once(':')) {
                    Some((server, rest)) if !server.contains(char::is_whitespace) => {
                        let (command, args) = rest.split_once(' ').map_or((rest, None), |(c, a)| (c, Some(a)));
                        format!("/{server}:{command} (MCP){}", args.map(|a| format!(" {a}")).unwrap_or_default())
                    }
                    _ => text.to_owned(),
                };
                content.push(json!({"type":"text","text":text}));
            }
            Some("image") => content.push(json!({"type":"image","source":{"type":"base64","data":field(b,"data")?,"media_type":field(b,"mimeType")?}})),
            Some("resource_link") => content.push(json!({"type":"text","text":field(b,"uri")?})),
            Some("resource") => {
                let uri = field(&b["resource"], "uri")?;
                content.push(json!({"type":"text","text":uri}));
                context.push(json!({"type":"text","text":format!("\n<context ref=\"{uri}\">\n{}\n</context>",field(&b["resource"],"text")?)}));
            }
            _ => return Err(invalid("Unsupported prompt content")),
        }
    }
    content.extend(context);
    Ok(content)
}

fn always_label(suggestions: &[Value]) -> String {
    let mut parts = vec![];
    let mut session = true;
    for s in suggestions {
        session &= s["destination"] == "session";
        match s["type"].as_str() {
            Some("addRules") => {
                parts.extend(s["rules"].as_array().into_iter().flatten().map(|r| {
                    let tool = r["toolName"].as_str().unwrap_or("tool");
                    match r["ruleContent"].as_str() {
                        Some(content) => format!("{tool}({content})"),
                        None => tool.to_owned(),
                    }
                }))
            }
            Some("addDirectories") => parts.extend(
                s["directories"]
                    .as_array()
                    .into_iter()
                    .flatten()
                    .filter_map(|d| d.as_str().map(|d| format!("{d}/"))),
            ),
            Some("setMode") if s["mode"] == "acceptEdits" => parts.push("all edits".into()),
            _ => {}
        }
    }
    let what = if parts.is_empty() || parts.join(", ").len() > 60 {
        "similar requests".into()
    } else {
        parts.join(", ")
    };
    format!(
        "Yes, and allow {what}{}",
        if session {
            " for this session"
        } else {
            " from now on"
        }
    )
}

fn text_content(text: &str) -> Value {
    json!({"type":"content","content":{"type":"text","text":text}})
}
fn display_path(path: &str, cwd: &str) -> String {
    Path::new(path)
        .strip_prefix(cwd)
        .ok()
        .map(|p| p.to_string_lossy().into_owned())
        .filter(|p| !p.is_empty())
        .unwrap_or_else(|| path.to_owned())
}
fn total_tokens(usage: &Value) -> u64 {
    [
        "input_tokens",
        "output_tokens",
        "cache_read_input_tokens",
        "cache_creation_input_tokens",
    ]
    .iter()
    .map(|k| usage[*k].as_u64().unwrap_or(0))
    .sum()
}
/// `_meta` for a compaction boundary; live and transcript metadata name their fields differently.
fn compaction_meta(m: &Value, pre: &str, post: &str, duration: &str) -> Value {
    let mut meta = json!({"trigger":m["trigger"],"preTokens":m[pre],"postTokens":m[post],"durationMs":m[duration]});
    meta.as_object_mut().unwrap().retain(|_, v| !v.is_null());
    json!({"_claude/compaction":meta})
}
/// The summary patch for Claude's continuation message, without its preamble.
fn compaction_summary(text: &str) -> Value {
    let summary = text
        .split_once("\nSummary:\n")
        .map_or(text, |(_, s)| s)
        .trim();
    json!({"summary":[{"type":"text","text":summary}]})
}
fn text_of(content: &Value) -> String {
    match content {
        Value::String(s) => s.clone(),
        Value::Array(items) => items
            .iter()
            .filter_map(|b| b["text"].as_str())
            .collect::<Vec<_>>()
            .join("\n"),
        _ => String::new(),
    }
}

/// The ACP presentation of a Claude tool use, keyed by Claude's tool names.
/// The absolute `.../tasks/<task>.output` path in a backgrounded command's result,
/// which Claude Code writes after "Output is being written to: ".
fn output_path(text: &str, task: &str) -> Option<String> {
    let suffixes = [
        format!("/tasks/{task}.output"),
        format!("\\tasks\\{task}.output"),
    ];
    text.lines().find_map(|line| {
        let end = suffixes
            .iter()
            .find_map(|s| line.find(s.as_str()).map(|i| i + s.len()))?;
        let start = line[..end].rfind(": ").map_or(0, |i| i + 2);
        let path = &line[start..end];
        let bytes = path.as_bytes();
        let absolute = path.starts_with('/')
            || path.starts_with("\\\\")
            || (bytes.len() > 2 && bytes[1] == b':' && matches!(bytes[2], b'/' | b'\\'));
        absolute.then(|| path.to_owned())
    })
}

fn tool_call(name: &str, id: &str, input: &Value, cwd: &str, bridge: &Bridge) -> Value {
    let s = |k: &str| input[k].as_str();
    let path = |k: &str| s(k).map(|p| display_path(p, cwd));
    let mut content = vec![];
    let mut locations = None;
    let mut meta = json!({"claudeCode":{"toolName":name}});
    let (title, kind) = match name {
        "Bash" | "PowerShell" => {
            if let Some(d) = s("description") {
                content.push(text_content(d));
            }
            if bridge.terminal_output.load(Ordering::Relaxed) {
                meta["terminal_info"] = json!({"terminal_id":id});
                content.push(json!({"type":"terminal","terminalId":id}));
            }
            (s("command").unwrap_or("Terminal").to_owned(), "execute")
        }
        "Read" => {
            let range = match (
                input["offset"].as_u64(),
                input["limit"].as_u64().filter(|l| *l > 0),
            ) {
                (offset, Some(limit)) => format!(
                    " ({} - {})",
                    offset.unwrap_or(1),
                    offset.unwrap_or(1) + limit - 1
                ),
                (Some(offset), None) => format!(" (from line {offset})"),
                _ => String::new(),
            };
            locations = s("file_path")
                .map(|p| json!([{"path":p,"line":input["offset"].as_u64().unwrap_or(1)}]));
            (
                format!("Read {}{range}", path("file_path").unwrap_or("File".into())),
                "read",
            )
        }
        "Write" | "Edit" => {
            let file = s("file_path").or(s("path"));
            if let Some(file) = file {
                locations = Some(json!([{"path":file}]));
                let (old, new) = if name == "Write" {
                    (Value::Null, input["content"].clone())
                } else {
                    (input["old_string"].clone(), input["new_string"].clone())
                };
                content.push(json!({"type":"diff","path":file,"oldText":old.as_str().filter(|o|!o.is_empty()),"newText":new.as_str().unwrap_or("")}));
            }
            (
                file.map(|f| format!("{name} {}", display_path(f, cwd)))
                    .unwrap_or_else(|| name.into()),
                "edit",
            )
        }
        "NotebookEdit" => {
            locations = s("notebook_path").map(|p| json!([{"path":p}]));
            (
                path("notebook_path")
                    .map(|p| format!("Edit notebook {p}"))
                    .unwrap_or("Edit notebook".into()),
                "edit",
            )
        }
        "Glob" => {
            locations = s("path").map(|p| json!([{"path":p}]));
            let mut title = "Find".to_owned();
            for k in ["path", "pattern"] {
                if let Some(v) = s(k) {
                    title.push_str(&format!(" `{v}`"));
                }
            }
            (title, "search")
        }
        "Grep" => {
            let mut title = "grep".to_owned();
            if let Some(glob) = s("glob") {
                title.push_str(&format!(" --include=\"{glob}\""));
            }
            if let Some(pattern) = s("pattern") {
                title.push_str(&format!(" \"{pattern}\""));
            }
            if let Some(path) = s("path") {
                title.push_str(&format!(" {path}"));
            }
            (title, "search")
        }
        "WebFetch" => (
            s("url")
                .map(|u| format!("Fetch {u}"))
                .unwrap_or("Fetch".into()),
            "fetch",
        ),
        "WebSearch" => (
            s("query")
                .map(|q| format!("Search \"{q}\""))
                .unwrap_or("Web search".into()),
            "fetch",
        ),
        "Agent" | "Task" => {
            if let Some(prompt) = s("prompt") {
                content.push(text_content(prompt));
            }
            (s("description").unwrap_or("Task").to_owned(), "think")
        }
        "TodoWrite" => ("Update TODOs".into(), "think"),
        "TaskCreate" => (
            s("subject")
                .map(|t| format!("Create task: {t}"))
                .unwrap_or("Create task".into()),
            "think",
        ),
        "TaskUpdate" => (
            s("subject")
                .map(|t| format!("Update task: {t}"))
                .unwrap_or("Update task".into()),
            "think",
        ),
        "TaskList" => ("List tasks".into(), "think"),
        "TaskGet" => ("Get task".into(), "think"),
        "ExitPlanMode" => {
            if let Some(plan) = s("plan") {
                content.push(text_content(plan));
            }
            ("Approve Plan".into(), "switch_mode")
        }
        "EnterPlanMode" => ("Enter plan mode".into(), "switch_mode"),
        "AskUserQuestion" => {
            let questions = input["questions"].as_array().cloned().unwrap_or_default();
            let single = (questions.len() == 1)
                .then(|| questions[0]["question"].as_str())
                .flatten();
            (
                single.unwrap_or("Asking for your input").to_owned(),
                "other",
            )
        }
        "Skill" => (
            s("skill")
                .map(|k| format!("Load skill: {k}"))
                .unwrap_or("Load skill".into()),
            "other",
        ),
        _ => {
            if input.as_object().is_some_and(|o| !o.is_empty()) {
                content.push(text_content(&format!(
                    "```json\n{}\n```",
                    serde_json::to_string_pretty(input).unwrap_or_default()
                )));
            }
            (
                if name.is_empty() {
                    "Unknown Tool".into()
                } else {
                    name.to_owned()
                },
                "other",
            )
        }
    };
    let mut call = json!({"sessionUpdate":"tool_call","toolCallId":id,"title":title,"kind":kind,"status":"pending","rawInput":input,"content":content,"_meta":meta});
    if let Some(locations) = locations {
        call["locations"] = locations;
    }
    call
}

#[derive(Clone, Copy)]
enum TerminalMode {
    Plain,
    Append,
    Replace,
    Open,
}

fn tool_result(
    tool: &Value,
    id: &str,
    block: &Value,
    structured: &Value,
    terminal: TerminalMode,
) -> Vec<Value> {
    let error = block["is_error"] == true;
    let name = tool["name"].as_str().unwrap_or_default();
    let mut done = json!({"sessionUpdate":"tool_call_update","toolCallId":id,"status":if error {"failed"} else {"completed"},"_meta":{"claudeCode":{"toolName":name}}});
    if matches!(name, "Bash" | "PowerShell") {
        let (mut output, mut code) = (
            text_of(&block["content"]),
            if error { None } else { Some(0) },
        );
        // A backgrounded command's text names its task and output file; stdout is empty.
        if structured["stdout"].is_string()
            && structured["stderr"].is_string()
            && !structured["backgroundTaskId"].is_string()
        {
            output = [&structured["stdout"], &structured["stderr"]]
                .iter()
                .filter_map(|s| s.as_str())
                .filter(|s| !s.is_empty())
                .collect::<Vec<_>>()
                .join("\n");
            if structured["interrupted"] == true {
                output.push_str("\n[Command was aborted before completion]");
                code = None;
            }
        }
        if error {
            code = output
                .strip_prefix("Exit code ")
                .and_then(|r| r.split(|c: char| !c.is_ascii_digit()).next())
                .and_then(|n| n.parse::<i64>().ok());
        }
        match terminal {
            TerminalMode::Plain => {}
            TerminalMode::Append | TerminalMode::Replace => {
                let replaces = matches!(terminal, TerminalMode::Replace);
                let key = if replaces {
                    "terminal_output"
                } else {
                    "terminal_output_delta"
                };
                done["_meta"]["terminal_exit"] =
                    json!({"terminal_id":id,"exit_code":code,"signal":null});
                return vec![
                    json!({"sessionUpdate":"tool_call_update","toolCallId":id,"_meta":{key:{"terminal_id":id,"data":output}}}),
                    done,
                ];
            }
            TerminalMode::Open => {
                return vec![
                    json!({"sessionUpdate":"tool_call_update","toolCallId":id,"_meta":{"terminal_output_delta":{"terminal_id":id,"data":output}}}),
                    done,
                ];
            }
        }
        if !output.trim().is_empty() {
            done["content"] = json!([text_content(&format!(
                "```console\n{}\n```",
                output.trim_end()
            ))]);
        }
        return vec![done];
    }
    if matches!(name, "Edit" | "Write") && !error {
        return vec![done];
    }
    let content: Vec<Value> = match &block["content"] {
        Value::String(s) if !s.is_empty() => vec![s.clone()],
        Value::Array(items) => items
            .iter()
            .filter_map(|b| b["text"].as_str().map(str::to_owned))
            .collect(),
        _ => vec![],
    }
    .into_iter()
    .map(|t| text_content(&if error { format!("```\n{t}\n```") } else { t }))
    .collect();
    if !content.is_empty() {
        done["content"] = json!(content);
    }
    vec![done]
}

// Transcripts: <config>/projects/<sanitized cwd>/<session>.jsonl, as Claude Code writes them.
fn config_dir() -> PathBuf {
    std::env::var_os("CLAUDE_CONFIG_DIR")
        .map(PathBuf::from)
        .unwrap_or_else(|| {
            PathBuf::from(std::env::var_os("HOME").unwrap_or_default()).join(".claude")
        })
}
/// Claude's project directory name: non-alphanumerics become '-', long names get a hash.
fn project_dir(cwd: &str) -> PathBuf {
    let units: Vec<u16> = cwd.encode_utf16().collect();
    let name: String = units
        .iter()
        .map(|&u| {
            if (u as u8 as u16) == u && (u as u8).is_ascii_alphanumeric() {
                u as u8 as char
            } else {
                '-'
            }
        })
        .collect();
    let name = if name.len() <= 200 {
        name
    } else {
        let hash = units.iter().fold(0i32, |h, &u| {
            h.wrapping_shl(5).wrapping_sub(h).wrapping_add(u as i32)
        });
        format!("{}-{}", &name[..200], radix36(hash.unsigned_abs()))
    };
    config_dir().join("projects").join(name)
}
fn radix36(mut n: u32) -> String {
    let mut digits = vec![];
    loop {
        digits.push(std::char::from_digit(n % 36, 36).unwrap());
        n /= 36;
        if n == 0 {
            break;
        }
    }
    digits.iter().rev().collect()
}
fn find_transcript(id: &str) -> Option<PathBuf> {
    find_transcript_in(&config_dir().join("projects"), id)
}
fn find_transcript_in(projects: &Path, id: &str) -> Option<PathBuf> {
    if id.is_empty() || id.contains(['/', '\\']) || id.starts_with('.') {
        return None;
    }
    std::fs::read_dir(projects)
        .ok()?
        .flatten()
        .map(|d| d.path().join(format!("{id}.jsonl")))
        .find(|p| p.is_file())
}
/// Claude Code resumes only from the project directory of its working directory, so a
/// session reopened in another directory brings its transcript, and then its subagent
/// sidecar, along. Moving rather than copying keeps one live history, so a session that
/// later moves back resumes from the newest one. False when no transcript exists.
fn move_transcript(projects: &Path, id: &str, to: &Path) -> Result<bool> {
    let Some(from) = find_transcript_in(projects, id) else {
        return Ok(false);
    };
    std::fs::create_dir_all(to).map_err(failure)?;
    std::fs::rename(&from, to.join(format!("{id}.jsonl"))).map_err(failure)?;
    let sidecar = from.with_extension("");
    if sidecar.is_dir() && !to.join(id).exists() {
        std::fs::rename(&sidecar, to.join(id)).map_err(failure)?;
    }
    Ok(true)
}
fn read_entries(path: &Path) -> Result<Vec<Value>> {
    Ok(std::fs::read_to_string(path)
        .map_err(failure)?
        .lines()
        .filter_map(|l| serde_json::from_str::<Value>(l).ok())
        .collect())
}
fn is_message(e: &Value) -> bool {
    matches!(e["type"].as_str(), Some("user" | "assistant" | "system"))
        && e["isSidechain"] != true
        && e["uuid"].is_string()
}
/// The conversation that ends at `leaf`, oldest first, across compaction boundaries.
fn chain<'a>(entries: &'a [Value], leaf: Option<&'a Value>) -> Vec<&'a Value> {
    let by_id: HashMap<&str, &Value> = entries
        .iter()
        .filter_map(|e| Some((e["uuid"].as_str()?, e)))
        .collect();
    let mut seen = HashSet::new();
    let mut out = vec![];
    let mut cursor = leaf;
    while let Some(e) = cursor.filter(|e| seen.insert(e["uuid"].as_str().unwrap_or(""))) {
        out.push(e);
        let next = e["parentUuid"]
            .as_str()
            .and_then(|p| by_id.get(p).copied())
            .or_else(|| {
                e["logicalParentUuid"]
                    .as_str()
                    .and_then(|p| by_id.get(p).copied())
            });
        cursor = next.or_else(|| {
            let compaction = e["type"] == "system" && e["subtype"] == "compact_boundary";
            if !compaction {
                return None;
            }
            // Keep pre-compaction history if the compaction boundary's parent isn't in the file.
            let pos = entries.iter().position(|item| std::ptr::eq(item, e))?;
            entries[..pos].iter().rev().find(|prev| {
                is_message(prev) && !seen.contains(prev["uuid"].as_str().unwrap_or(""))
            })
        });
    }
    out.reverse();
    out
}

fn replay(s: &Session, cx: &AgentConnection, bridge: &Bridge) -> Result<()> {
    if cx.is_v2() {
        let gate = cx.replay(&s.id)?;
        let state = {
            let live = s.state.lock().unwrap();
            State {
                models: live.models.clone(),
                model: live.model.clone(),
                mode: live.mode.clone(),
                effort: live.effort.clone(),
                allow_bypass: live.allow_bypass,
                size: live.size,
                ..Default::default()
            }
        };
        let history = Session {
            id: s.id.clone(),
            cwd: s.cwd.clone(),
            input: s.input.clone(),
            child: s.child.clone(),
            next: AtomicU64::new(1),
            pending: Mutex::default(),
            questions: Mutex::default(),
            state: Mutex::new(state),
            prompts: s.prompts.clone(),
            cancel_epoch: AtomicU64::new(0),
        };
        replay_history(&history, &gate, bridge)?;
        gate.finish()?;
        // Replay uses scratch task state. Reassert current control capabilities
        // and background membership only after historical replay has ended.
        for (task, job) in &mut s.state.lock().unwrap().jobs {
            if job.announced {
                job.publish_v2(task, &[json!({})], cx)?;
            }
        }
        return Ok(());
    }
    replay_history(s, cx, bridge)
}
fn replay_history(s: &Session, cx: &AgentConnection, bridge: &Bridge) -> Result<()> {
    let Some(path) = find_transcript(&s.id) else {
        return Ok(());
    };
    let live_agents: HashMap<String, SubAgent> = {
        let mut st = s.state.lock().unwrap();
        std::mem::take(&mut st.agents)
            .into_iter()
            .filter(|(_, a)| !a.done)
            .collect()
    };
    let entries = read_entries(&path)?;
    let leaf = entries
        .iter()
        .rev()
        .find(|e| is_message(e) && e["type"] != "system");
    let agents = if bridge.subagents.load(Ordering::Relaxed) {
        subagent_transcripts(&path.with_extension(""))
    } else {
        HashMap::new()
    };
    replay_entries(s, &chain(&entries, leaf), None, &agents, cx, bridge)?;
    // Replayed calls that never got a result stay as they were recorded, while
    // any live background subagents on an already-open session are preserved.
    let mut reannounce = vec![];
    {
        let mut st = s.state.lock().unwrap();
        st.open.clear();
        st.agents.clear();
        for (tool, agent) in live_agents {
            if bridge.subagents.load(Ordering::Relaxed)
                && let Some(child) = &agent.child
            {
                let title = st
                    .tools
                    .get(&tool)
                    .and_then(|t| t["input"]["description"].as_str())
                    .unwrap_or("Subagent");
                let description = agent.prompt.as_deref().unwrap_or("");
                reannounce.push((
                    agent.owner.clone(),
                    json!({"sessionUpdate":"subagent_update","sessionId":child,"title":title,"description":description,"capabilities":{},"state":{"state":"running"}}),
                ));
            }
            st.agents.insert(tool, agent);
        }
    }
    for (owner, announcement) in reannounce {
        update(cx, &owner, announcement)?;
    }
    Ok(())
}

/// Subagent transcripts by the Agent tool call that started them:
/// `<session>/subagents/agent-<id>.jsonl` beside `agent-<id>.meta.json`.
fn subagent_transcripts(session: &Path) -> HashMap<String, (String, Value, PathBuf)> {
    let Ok(files) = std::fs::read_dir(session.join("subagents")) else {
        return HashMap::new();
    };
    files
        .flatten()
        .filter_map(|f| {
            let path = f.path();
            let name = path.file_name()?.to_str()?;
            let agent = name
                .strip_prefix("agent-")?
                .strip_suffix(".meta.json")?
                .to_owned();
            let meta: Value = serde_json::from_str(&std::fs::read_to_string(&path).ok()?).ok()?;
            let tool = meta["toolUseId"].as_str()?.to_owned();
            let transcript = path.with_file_name(format!("agent-{agent}.jsonl"));
            Some((tool, (agent, meta, transcript)))
        })
        .collect()
}

/// Replay transcript entries on the root, or on the child session of Agent call
/// `parent`, descending into the transcripts of the subagents they started.
fn replay_entries(
    s: &Session,
    entries: &[&Value],
    parent: Option<&str>,
    agents: &HashMap<String, (String, Value, PathBuf)>,
    cx: &AgentConnection,
    bridge: &Bridge,
) -> Result<()> {
    let target = s.route(parent);
    let compaction = parent.is_none() && bridge.compaction.load(Ordering::Relaxed);
    for e in entries {
        let content = &e["message"]["content"];
        match e["type"].as_str() {
            Some("system") if compaction && e["subtype"] == "compact_boundary" => {
                if let Some(id) = e["uuid"].as_str() {
                    let meta = compaction_meta(
                        &e["compactMetadata"],
                        "preTokens",
                        "postTokens",
                        "durationMs",
                    );
                    s.compaction(id, "completed", json!({"_meta":meta}), cx)?;
                }
            }
            // The summary follows its boundary.
            Some("user") if compaction && e["isCompactSummary"] == true => {
                if let Some(id) = e["parentUuid"].as_str() {
                    s.compaction(id, "completed", compaction_summary(&text_of(content)), cx)?;
                }
            }
            Some("user") if e["isMeta"] != true && e["isCompactSummary"] != true => {
                let blocks = match content {
                    Value::String(text) => vec![json!({"type":"text","text":text})],
                    Value::Array(blocks) => blocks.clone(),
                    _ => vec![],
                };
                for block in blocks {
                    match block["type"].as_str() {
                        // A subagent's first message is its prompt, already its description.
                        Some("text") if parent.is_none() => {
                            let text = block["text"].as_str().unwrap_or("");
                            if [
                                "<command-",
                                "<local-command-",
                                "<system-reminder>",
                                "Caveat: ",
                            ]
                            .iter()
                            .any(|p| text.starts_with(p))
                            {
                                continue;
                            }
                            update(
                                cx,
                                &target,
                                json!({"sessionUpdate":"user_message_chunk","messageId":e["uuid"],"content":{"type":"text","text":text}}),
                            )?;
                        }
                        Some("image")
                            if parent.is_none() && block["source"]["type"] == "base64" =>
                        {
                            update(
                                cx,
                                &target,
                                json!({"sessionUpdate":"user_message_chunk","messageId":e["uuid"],"content":{"type":"image","data":block["source"]["data"],"mimeType":block["source"]["media_type"]}}),
                            )?;
                        }
                        Some("tool_result") => {
                            s.tool_result(&block, &e["toolUseResult"], cx, bridge, true)?
                        }
                        _ => {}
                    }
                }
            }
            Some("assistant") => {
                for block in content.as_array().into_iter().flatten() {
                    let (kind, text) = match block["type"].as_str() {
                        Some("text") => ("agent_message_chunk", &block["text"]),
                        Some("thinking") => ("agent_thought_chunk", &block["thinking"]),
                        Some("tool_use") => {
                            s.tool_use(block, parent, cx, bridge)?;
                            let tool = block["id"].as_str().unwrap_or_default();
                            if let Some((agent, meta, transcript)) = agents.get(tool) {
                                let title =
                                    meta["description"].as_str().or(meta["agentType"].as_str());
                                // Announced once, so a transcript cannot replay itself.
                                if s.announce(
                                    tool,
                                    agent,
                                    title,
                                    block["input"]["prompt"].as_str(),
                                    cx,
                                )? {
                                    let child = read_entries(transcript).unwrap_or_default();
                                    let child: Vec<&Value> =
                                        child.iter().filter(|e| e["uuid"].is_string()).collect();
                                    replay_entries(s, &child, Some(tool), agents, cx, bridge)?;
                                    s.end_child(tool, "end_turn", cx)?;
                                }
                            }
                            continue;
                        }
                        _ => continue,
                    };
                    update(
                        cx,
                        &target,
                        json!({"sessionUpdate":kind,"messageId":e["message"]["id"],"content":{"type":"text","text":text}}),
                    )?;
                }
            }
            _ => {}
        }
    }
    Ok(())
}

/// Copy the conversation up to the fork boundary into a new transcript in `cwd`'s
/// project. Claude only writes a fork itself after its first prompt.
fn fork_transcript(source: &str, cwd: &str, boundary: &Value) -> Result<String> {
    let path =
        find_transcript(source).ok_or_else(|| Error::resource_not_found(Some(source.into())))?;
    let entries = read_entries(&path)?;
    let leaf = entries
        .iter()
        .rev()
        .find(|e| is_message(e) && e["type"] != "system");
    let target = if boundary.is_null() {
        leaf
    } else {
        if boundary["version"] != 1 {
            return Err(invalid("Unsupported fork boundary version"));
        }
        let id = field(boundary, "messageId")?;
        // Agentworks suffixes visible segments of one message with :segment:N.
        let protocol = id
            .rsplit_once(":segment:")
            .filter(|(_, n)| !n.is_empty() && n.bytes().all(|b| b.is_ascii_digit()))
            .map_or(id, |(m, _)| m);
        let current = chain(&entries, leaf);
        let matches = |e: &&Value| {
            e["type"] == "assistant" && (e["message"]["id"] == id || e["message"]["id"] == protocol)
        };
        current
            .iter()
            .rev()
            .copied()
            .find(matches)
            .or_else(|| entries.iter().rev().filter(|e| is_message(e)).find(matches))
            .map(Some)
            .ok_or_else(|| invalid("Fork boundary was not found; refusing to fork newer history"))?
    };
    let kept = chain(&entries, target);
    if kept.is_empty() {
        return Err(invalid("Session has no messages to fork"));
    }
    let id = uuid::Uuid::new_v4().to_string();
    let renamed: HashMap<&str, String> = kept
        .iter()
        .filter_map(|e| Some((e["uuid"].as_str()?, uuid::Uuid::new_v4().to_string())))
        .collect();
    let mut text = String::new();
    for e in kept {
        let mut e = e.clone();
        let original = e["uuid"].clone();
        for key in ["uuid", "parentUuid", "logicalParentUuid"] {
            e[key] = e[key]
                .as_str()
                .and_then(|u| renamed.get(u))
                .map_or(Value::Null, |u| json!(u));
        }
        e["sessionId"] = json!(id);
        e["isSidechain"] = json!(false);
        e["forkedFrom"] = json!({"sessionId":source,"messageUuid":original});
        text.push_str(&e.to_string());
        text.push('\n');
    }
    let dir = project_dir(cwd);
    std::fs::create_dir_all(&dir).map_err(failure)?;
    let temporary = dir.join(format!(".{id}.jsonl.tmp"));
    std::fs::write(&temporary, text).map_err(failure)?;
    std::fs::rename(&temporary, dir.join(format!("{id}.jsonl"))).map_err(failure)?;
    Ok(id)
}

fn managed_settings_path() -> PathBuf {
    if let Some(path) =
        std::env::var_os("CLAUDE_CODE_MANAGED_SETTINGS_PATH").filter(|p| !p.is_empty())
    {
        return PathBuf::from(path);
    }
    #[cfg(target_os = "macos")]
    {
        PathBuf::from("/Library/Application Support/ClaudeCode/managed-settings.json")
    }
    #[cfg(windows)]
    {
        PathBuf::from(r"C:\Program Files\ClaudeCode\managed-settings.json")
    }
    #[cfg(all(unix, not(target_os = "macos")))]
    {
        PathBuf::from("/etc/claude-code/managed-settings.json")
    }
}

/// Settings Claude reads for the model, effort, permissions, and MCP policy, later files winning.
fn settings(cwd: &str) -> Result<Value> {
    let mut merged = Map::new();
    for path in [
        config_dir().join("settings.json"),
        Path::new(cwd).join(".claude/settings.json"),
        Path::new(cwd).join(".claude/settings.local.json"),
        managed_settings_path(),
    ] {
        let raw = match std::fs::read_to_string(&path) {
            Ok(raw) => raw,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => continue,
            Err(e) => return Err(failure(format!("Failed to read {}: {e}", path.display()))),
        };
        let Value::Object(values) = serde_json::from_str::<Value>(&raw).map_err(|e| {
            invalid(&format!(
                "Invalid Claude settings file {}: {e}",
                path.display()
            ))
        })?
        else {
            return Err(invalid(&format!(
                "Invalid Claude settings file {}: expected a JSON object",
                path.display()
            )));
        };
        merged.extend(values);
    }
    Ok(json!(merged))
}

fn list_sessions(cwd: Option<&str>, cursor: Option<&str>) -> Result<Value> {
    let offset = match cursor {
        Some(c) => c
            .strip_prefix("offset:")
            .and_then(|n| n.parse().ok())
            .ok_or_else(|| invalid("Invalid cursor"))?,
        None => 0usize,
    };
    let dirs: Vec<PathBuf> = match cwd {
        Some(cwd) => vec![project_dir(cwd)],
        None => std::fs::read_dir(config_dir().join("projects"))
            .map(|d| d.flatten().map(|d| d.path()).collect())
            .unwrap_or_default(),
    };
    let mut files: Vec<(std::time::SystemTime, PathBuf)> = dirs
        .iter()
        .filter_map(|d| std::fs::read_dir(d).ok())
        .flat_map(|d| d.flatten())
        .map(|f| f.path())
        .filter(|p| {
            p.extension().is_some_and(|e| e == "jsonl")
                && !p.file_name().unwrap().to_string_lossy().starts_with('.')
        })
        .filter_map(|p| Some((std::fs::metadata(&p).ok()?.modified().ok()?, p)))
        .collect();
    files.sort_by_key(|f| std::cmp::Reverse(f.0));
    let more = files.len() > offset + PAGE;
    let mut sessions = vec![];
    for (modified, path) in files.into_iter().skip(offset).take(PAGE) {
        let Some(summary) = summarize(&path) else {
            continue;
        };
        if cwd.is_some_and(|c| summary.0 != c) {
            continue;
        }
        let mut item = json!({"sessionId":path.file_stem().unwrap().to_string_lossy(),"cwd":summary.0,"updatedAt":rfc3339(modified)});
        if let Some(title) = summary.1 {
            item["title"] = json!(title.chars().take(200).collect::<String>());
        }
        sessions.push(item);
    }
    let mut response = json!({"sessions":sessions});
    if more {
        response["nextCursor"] = json!(format!("offset:{}", offset + PAGE));
    }
    Ok(response)
}
/// The cwd and title of a transcript from its first and last 64 KB.
fn summarize(path: &Path) -> Option<(String, Option<String>)> {
    use std::io::{Read, Seek, SeekFrom};
    const CHUNK: u64 = 64 * 1024;
    let mut file = std::fs::File::open(path).ok()?;
    let size = file.metadata().ok()?.len();
    let mut head = vec![0; CHUNK.min(size) as usize];
    file.read_exact(&mut head).ok()?;
    let mut tail = vec![];
    if size > CHUNK {
        file.seek(SeekFrom::Start(size - CHUNK)).ok()?;
        file.read_to_end(&mut tail).ok()?;
    }
    let parse = |bytes: &[u8]| -> Vec<Value> {
        String::from_utf8_lossy(bytes)
            .lines()
            .filter_map(|l| serde_json::from_str(l).ok())
            .collect()
    };
    let head = parse(&head);
    let tail = if tail.is_empty() {
        head.clone()
    } else {
        parse(&tail)
    };
    if head.iter().find(|e| e["uuid"].is_string())?["isSidechain"] == true {
        return None;
    }
    let cwd = head.iter().find_map(|e| e["cwd"].as_str())?.to_owned();
    let title = ["customTitle", "aiTitle"]
        .iter()
        .find_map(|k| {
            tail.iter()
                .chain(head.iter())
                .rev()
                .find_map(|e| e[*k].as_str().filter(|t| !t.is_empty()))
        })
        .or_else(|| {
            tail.iter()
                .rev()
                .find(|e| e["type"] == "summary")
                .and_then(|e| e["summary"].as_str())
        })
        .map(str::to_owned)
        .or_else(|| {
            head.iter()
                .filter(|e| e["type"] == "user" && e["isMeta"] != true)
                .find_map(|e| {
                    let text = text_of(&e["message"]["content"]);
                    let text = text.trim();
                    (!text.is_empty() && !text.starts_with('<'))
                        .then(|| text.lines().next().unwrap_or("").to_owned())
                })
        });
    Some((cwd, title))
}
fn rfc3339(time: std::time::SystemTime) -> String {
    let secs = time
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs() as i64;
    let (days, rem) = (secs.div_euclid(86400), secs.rem_euclid(86400));
    // Civil date from days since 1970-01-01 (Howard Hinnant's algorithm).
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let day = doy - (153 * mp + 2) / 5 + 1;
    let month = if mp < 10 { mp + 3 } else { mp - 9 };
    let year = yoe + era * 400 + i64::from(month <= 2);
    format!(
        "{year:04}-{month:02}-{day:02}T{:02}:{:02}:{:02}Z",
        rem / 3600,
        rem % 3600 / 60,
        rem % 60
    )
}

/// Run as a separate stdio process; stdout is reserved for ACP.
pub async fn run() -> Result<()> {
    let bridge = Arc::new(Bridge {
        protocol: AgentProtocol::default(),
        insertions: Mutex::default(),
        form: AtomicBool::new(false),
        terminal_output: AtomicBool::new(false),
        terminal_output_delta: AtomicBool::new(false),
        subagents: AtomicBool::new(false),
        async_tasks: AtomicBool::new(false),
        compaction: AtomicBool::new(false),
        notices: AtomicBool::new(false),
        sessions: Mutex::default(),
        exited: tokio::sync::Notify::new(),
        exit_reason: Mutex::default(),
    });
    let result = Agent
        .protocol_router()
        .with_v1(protocol_agent(bridge.clone(), false))
        .with_v2(protocol_agent(bridge.clone(), true))
        .connect_to(Stdio::new())
        .await;
    let sessions: Vec<_> = bridge
        .sessions
        .lock()
        .unwrap()
        .drain()
        .map(|(_, s)| s)
        .collect();
    for session in sessions {
        session.kill().await;
    }
    result
}

fn protocol_agent(bridge: Arc<Bridge>, v2: bool) -> impl ConnectTo<Client> {
    let requests = bridge.clone();
    let watcher = bridge.clone();
    let notifications = bridge.clone();
    let builder = Agent.builder();
    let builder = if v2 {
        builder.with_v2_protocol_guard()
    } else {
        builder
    };
    builder
        .name("agentworks-claude-acp")
        .on_receive_request(
            async move |mut request: UntypedMessage, responder, cx| {
                let bridge = requests.clone();
                // Capture cancellation generation in receive order, before any
                // spawned prompt task can be delayed behind a later cancel.
                if request.method == "session/prompt"
                    && bridge.protocol.version() == 2
                    && let Ok(session) = bridge.session(&request.params)
                {
                    request.params["_agentworksCancelEpoch"] =
                        json!(session.cancel_epoch.load(Ordering::SeqCst));
                }
                let client = AgentConnection::new(cx.clone(), bridge.protocol.clone());
                cx.spawn(async move {
                    let result = bridge
                        .dispatch(&request.method, request.params, &client)
                        .await
                        .map(|mut value| {
                            if client.is_v2() {
                                wire::config(&mut value, true);
                                wire::commands(&mut value);
                                if let Some(object) = value.as_object_mut() {
                                    object.remove("modes");
                                }
                            }
                            value
                        });
                    responder.respond_with_result(result)
                })
            },
            agent_client_protocol::on_receive_request!(),
        )
        .on_receive_notification(
            async move |notification: UntypedMessage, cx| {
                if notifications.protocol.version() == 0 {
                    return Ok(());
                }
                if notification.method == "session/cancel" {
                    // Snapshot at receipt so an idle cancel cannot interrupt a later prompt.
                    if let Ok(session) = notifications.session(&notification.params) {
                        session.cancel_epoch.fetch_add(1, Ordering::SeqCst);
                    }
                    let live = notifications
                        .session(&notification.params)
                        .ok()
                        .filter(|s| {
                            s.state
                                .lock()
                                .unwrap()
                                .turn
                                .as_mut()
                                .is_some_and(|t| !std::mem::replace(&mut t.cancelled, true))
                        });
                    if let Some(live) = live {
                        cx.spawn(
                            async move { live.control("interrupt", json!({})).await.map(|_| ()) },
                        )?;
                    }
                }
                Ok(())
            },
            agent_client_protocol::on_receive_notification!(),
        )
        .with_spawned(move |cx: ConnectionTo<Client>| async move {
            tokio::select! {
                _ = cx.incoming_closed() => Ok(()),
                _ = watcher.exited.notified() => {
                    // Let the failed prompt's response reach the client first.
                    tokio::time::sleep(Duration::from_millis(200)).await;
                    Err(failure(watcher.exit_reason.lock().unwrap().take().unwrap_or_default()))
                }
            }
        })
}

struct FailedMcp {
    name: String,
    status: String,
    error: Option<String>,
    detail: String,
}

fn collect_mcp_warnings(warned: &mut HashMap<String, String>, servers: &Value) -> Vec<FailedMcp> {
    let Some(servers) = servers.as_array() else {
        return Vec::new();
    };
    let mut newly_failed = Vec::new();
    for server in servers {
        let name = server["name"].as_str().unwrap_or("unknown");
        let status = server["status"].as_str().unwrap_or("");
        if !matches!(status, "failed" | "needs-auth" | "error") {
            if status == "connected" {
                warned.remove(name);
            }
            continue;
        }
        let error = nonblank(&server["error"]).map(str::to_owned);
        let detail = error
            .as_deref()
            .map(|e| format!("{status}: {e}"))
            .unwrap_or_else(|| status.to_owned());
        if warned.get(name).map(String::as_str) == Some(detail.as_str()) {
            continue;
        }
        warned.insert(name.to_owned(), detail.clone());
        newly_failed.push(FailedMcp {
            name: name.to_owned(),
            status: status.to_owned(),
            error,
            detail,
        });
    }
    newly_failed
}

fn mcp_notice_update(newly_failed: &[FailedMcp]) -> Value {
    if newly_failed.len() == 1 {
        let f = &newly_failed[0];
        let title = if f.status == "needs-auth" {
            format!("MCP server \"{}\" requires authentication", f.name)
        } else {
            format!("MCP server \"{}\" failed to start", f.name)
        };
        let description = f.error.clone().or_else(|| {
            (f.status != "failed" && f.status != "needs-auth")
                .then(|| format!("Status: {}", f.status))
        });
        let mut notice = json!({
            "sessionUpdate": "notice",
            "severity": "warning",
            "title": title,
        });
        if let Some(description) = description {
            notice["description"] = json!(description);
        }
        notice
    } else {
        let description = newly_failed
            .iter()
            .map(|f| format!("• {} ({})", f.name, f.detail))
            .collect::<Vec<_>>()
            .join("\n");
        let auth_count = newly_failed
            .iter()
            .filter(|f| f.status == "needs-auth")
            .count();
        let fail_count = newly_failed.len() - auth_count;
        let title = if auth_count == newly_failed.len() {
            format!("{} MCP servers require authentication", newly_failed.len())
        } else if fail_count == newly_failed.len() {
            format!("{} MCP servers failed to start", newly_failed.len())
        } else {
            let auth_part = if auth_count == 1 {
                "1 needs authentication".to_owned()
            } else {
                format!("{auth_count} need authentication")
            };
            format!(
                "{} MCP servers unavailable ({auth_part}, {fail_count} failed)",
                newly_failed.len()
            )
        };
        json!({
            "sessionUpdate": "notice",
            "severity": "warning",
            "title": title,
            "description": description,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn project_directories_match_claude_code() {
        assert!(project_dir("/home/a/my.repo").ends_with("projects/-home-a-my-repo"));
        let long = format!("/{}", "x".repeat(250));
        let name = project_dir(&long)
            .file_name()
            .unwrap()
            .to_string_lossy()
            .into_owned();
        assert!(name.len() > 201);
        assert!(name.starts_with(&format!("-{}", "x".repeat(199))));
    }
    #[test]
    fn resuming_elsewhere_moves_the_transcript_and_its_subagents() {
        let projects = std::env::temp_dir().join(format!("claude-move-{}", uuid::Uuid::new_v4()));
        let (old, new) = (projects.join("-repo-old"), projects.join("-repo-new"));
        std::fs::create_dir_all(old.join("s1/subagents")).unwrap();
        std::fs::write(old.join("s1.jsonl"), "{}\n").unwrap();
        std::fs::write(old.join("s1/subagents/agent-a.jsonl"), "{}\n").unwrap();
        assert!(move_transcript(&projects, "s1", &new).unwrap());
        assert!(new.join("s1.jsonl").is_file() && !old.join("s1.jsonl").exists());
        assert!(new.join("s1/subagents/agent-a.jsonl").is_file());
        assert!(!move_transcript(&projects, "missing", &new).unwrap());
        assert!(!move_transcript(&projects, "../s1", &new).unwrap());
        std::fs::remove_dir_all(&projects).unwrap();
    }
    #[test]
    fn dates_are_rfc3339() {
        let t = std::time::UNIX_EPOCH + Duration::from_secs(1_792_670_400);
        assert_eq!(rfc3339(t), "2026-10-22T12:00:00Z");
    }
    #[test]
    fn mcp_prompts_use_claude_names() {
        let content =
            prompt_content(&json!([{"type":"text","text":"/mcp:srv:review now"}])).unwrap();
        assert_eq!(content[0]["text"], "/srv:review (MCP) now");
    }
    #[test]
    fn chain_keeps_pre_compaction_history_when_parent_missing() {
        let entries = vec![
            json!({"type":"user","uuid":"u1","parentUuid":null}),
            json!({"type":"assistant","uuid":"a1","parentUuid":"u1"}),
            json!({"type":"system","subtype":"compact_boundary","uuid":"b1","parentUuid":null,"logicalParentUuid":"deleted"}),
            json!({"type":"user","uuid":"s1","parentUuid":"b1","isCompactSummary":true}),
            json!({"type":"user","uuid":"u2","parentUuid":"s1"}),
        ];
        let ids: Vec<_> = chain(&entries, entries.last())
            .into_iter()
            .filter_map(|e| e["uuid"].as_str())
            .collect();
        assert_eq!(ids, vec!["u1", "a1", "b1", "s1", "u2"]);
    }
    #[test]
    fn invalid_settings_file_fails_to_load() {
        let dir = std::env::temp_dir().join(format!("claude-settings-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(dir.join(".claude")).unwrap();
        std::fs::write(dir.join(".claude/settings.json"), "{bad json").unwrap();
        let err = settings(dir.to_str().unwrap()).unwrap_err();
        assert_eq!(i32::from(err.code), -32602);
        std::fs::remove_dir_all(&dir).unwrap();
    }
    #[test]
    fn denied_mcp_servers_are_filtered_out() {
        let s = json!({"deniedMcpServers":["blocked",{"serverName":"also-blocked"}]});
        let p = json!({"mcpServers":[
            {"name":"allowed","command":"ok"},
            {"name":"blocked","command":"no"},
            {"name":"also-blocked","command":"no2"}
        ]});
        let out = mcp_servers(&p, &s).unwrap();
        assert_eq!(out.keys().cloned().collect::<Vec<_>>(), vec!["allowed"]);
    }
    #[test]
    fn task_output_delta_handles_exact_truncated_and_replacement() {
        assert_eq!(
            compute_task_output_delta("hello\nworld\n", 12, false, 6),
            Some(("world\n".into(), false))
        );
        assert_eq!(
            compute_task_output_delta("...tail\nnext\n", 100, true, 95),
            Some(("next\n".into(), false))
        );
        // Oversized jump under truncation falls back to snapshot replacement.
        assert_eq!(
            compute_task_output_delta("abcdef", 100, true, 90),
            Some(("abcdef".into(), true))
        );
        // Trailing U+FFFD waits for the next poll.
        assert_eq!(compute_task_output_delta("abc\u{FFFD}", 10, false, 3), None);
    }
    #[test]
    fn utf8_tail_decoder_preserves_split_multibyte_chars() {
        let mut dec = Utf8TailDecoder::default();
        let bytes = "hi🦀!".as_bytes();
        assert_eq!(dec.push(&bytes[..4], false), "hi");
        assert_eq!(dec.push(&bytes[4..], false), "🦀!");
        assert_eq!(dec.push(&[0xF0, 0x9F], false), "");
        assert_eq!(dec.push(&[], true), "\u{FFFD}");
    }
    #[test]
    fn command_filter_hides_only_builtins_and_terminal_commands() {
        let list = vec![
            json!({"name":"clear","builtin":true}),
            json!({"name":"doctor","builtin":true}),
            json!({"name":"cost","builtin":true}),
            json!({"name":"todos","builtin":false}),
            json!({"name":"clear"}),
            json!({"name":"review","builtin":true}),
        ];
        let term: HashSet<String> = ["review".into()].into_iter().collect();
        let names: Vec<_> = commands(&list, &term)
            .into_iter()
            .filter_map(|c| c["name"].as_str().map(str::to_owned))
            .collect();
        assert_eq!(names, vec!["cost", "todos", "clear"]);
    }
    #[test]
    fn failed_mcp_warnings_deduplicate_and_format_notices() {
        let mut warned = HashMap::new();
        let servers = json!([
            {"name": "ok", "status": "connected"},
            {"name": "broken", "status": "failed", "error": "spawn ENOENT"},
        ]);
        let first = collect_mcp_warnings(&mut warned, &servers);
        assert_eq!(first.len(), 1);
        assert_eq!(
            mcp_notice_update(&first),
            json!({
                "sessionUpdate": "notice",
                "severity": "warning",
                "title": "MCP server \"broken\" failed to start",
                "description": "spawn ENOENT"
            })
        );
        // Repeating the same init snapshot on later turns produces no warning.
        assert!(collect_mcp_warnings(&mut warned, &servers).is_empty());

        // Recovery clears the recorded warning, so a subsequent failure warns again.
        let recovered = json!([{"name": "broken", "status": "connected"}]);
        assert!(collect_mcp_warnings(&mut warned, &recovered).is_empty());

        let multi = json!([
            {"name": "broken", "status": "failed", "error": "timeout"},
            {"name": "corp", "status": "needs-auth"}
        ]);
        let second = collect_mcp_warnings(&mut warned, &multi);
        assert_eq!(second.len(), 2);
        assert_eq!(
            mcp_notice_update(&second),
            json!({
                "sessionUpdate": "notice",
                "severity": "warning",
                "title": "2 MCP servers unavailable (1 needs authentication, 1 failed)",
                "description": "• broken (failed: timeout)\n• corp (needs-auth)"
            })
        );
    }
}
