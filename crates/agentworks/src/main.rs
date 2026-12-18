mod account_quota;
mod async_tasks;
mod attachments;
mod automations;
mod browser_errors;
mod browser_origin;
mod catalog;
mod codex_oauth;
mod codex_transcript;
mod communication;
mod completion;
mod controllers;
mod diff;
mod directories;
mod elicitation;
mod enrollment;
mod event_compaction;
mod fork;
mod git_context;
mod git_settings;
mod github;
mod github_tracking;
mod host_usage;
mod hosting;
mod hosts;
mod idle_sleep;
mod inbox_delivery;
mod input_queue;
mod lifecycle;
mod limit_resume;
mod login_env;
mod mcp;
mod mcp_permissions;
mod mcp_upstreams;
mod model_catalog;
mod model_providers;
#[cfg(feature = "model-viewer")]
mod model_viewer;
mod native_rename;
mod notifications;
mod orchestrator;
mod pam;
mod permission_modes;
mod recovery;
mod relocation;
mod roles;
mod routing;
mod scripting;
mod secrets;
mod service_restart;
mod service_unit;
mod session_badges;
mod session_config;
mod session_runtime;
mod store;
mod tasks;
mod terminal;
mod tls;
mod tool_bodies;
mod transcript_history;
mod web_auth;
mod workspace;
mod worktree_cleanup;
mod worktrees;
use agentworks_presentation::chat;
use agentworks_presentation::markdown::{
    inline_html, render_markdown_with_marker, render_reply_markdown_with_marker,
};
use agentworks_runtime::provider::{cli_provider, installed, key_present, use_api_key};
use agentworks_session::{
    SessionData,
    model::{Pair as PairMeta, PairRole},
    timeouts,
};
use agentworks_workspace::sha256;
use catalog::{Catalog, Settings};

use axum::{
    Json, Router,
    extract::{
        DefaultBodyLimit, Path, Query, State, WebSocketUpgrade,
        ws::{Message, WebSocket},
    },
    http::{HeaderMap, StatusCode, header},
    middleware::{self, Next},
    response::{IntoResponse, Response},
    routing::{get, post},
};
use futures::{SinkExt, StreamExt};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::{
    borrow::Cow,
    collections::{BTreeMap, HashMap, HashSet, VecDeque},
    env,
    net::IpAddr,
    path::{Path as FsPath, PathBuf},
    sync::{Arc, Mutex},
    time::{SystemTime, UNIX_EPOCH},
};
use tokio::sync::{broadcast, mpsc, oneshot};
use tracing::Instrument;
use uuid::Uuid;

const MAX_EVENTS: usize = agentworks_database::MAX_EVENTS;
const MAX_EVENT_BYTES: usize = agentworks_database::MAX_EVENT_BYTES;
type ApiResult = Result<Json<Value>, (StatusCode, String)>;

fn add_mise_shims_to_path() {
    let Some(home) = env::var_os("HOME").map(PathBuf::from) else {
        return;
    };
    let mise = home.join(".local/bin/mise");
    if !is_executable(&mise) {
        return;
    }

    let data_dir = env::var_os("MISE_DATA_DIR")
        .map(PathBuf::from)
        .filter(|path| path.is_absolute())
        .unwrap_or_else(|| home.join(".local/share/mise"));
    let shims = data_dir.join("shims");
    if !shims.is_dir() {
        return;
    }

    let current = env::var_os("PATH").unwrap_or_default();
    if env::split_paths(&current).any(|path| path == shims) {
        return;
    }
    let Ok(path) = env::join_paths(std::iter::once(shims).chain(env::split_paths(&current))) else {
        return;
    };

    // This runs in the synchronous entry point before constructing Tokio or
    // spawning any application threads; children inherit the augmented PATH.
    unsafe { env::set_var("PATH", path) };
}

fn is_executable(path: &FsPath) -> bool {
    let Ok(metadata) = path.metadata() else {
        return false;
    };
    if !metadata.is_file() {
        return false;
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        metadata.permissions().mode() & 0o111 != 0
    }
    #[cfg(not(unix))]
    {
        true
    }
}

#[derive(Clone)]
struct App {
    sessions: Arc<Mutex<HashMap<String, Arc<Session>>>>,
    roots: Arc<Vec<PathBuf>>,
    port: u16,
    bind: IpAddr,
    catalog: Arc<Mutex<Catalog>>,
    discovery: Arc<tokio::sync::Semaphore>,
    store: Arc<Mutex<store::Store>>,
    run_lock: Arc<tokio::sync::Mutex<()>>,
    // Last async lock: communication -> run -> workspace -> short std guards.
    workspace_lock: Arc<tokio::sync::Mutex<()>>,
    communication_lock: Arc<tokio::sync::Mutex<()>>,
    mcp_endpoint: std::net::SocketAddr,
    restart: Arc<service_restart::Manager>,
    /// U-02 cross-session stream of noteworthy events.
    notifications: notifications::Hub,
    hosts: Arc<hosts::Hosts>,
    host_usage: Arc<host_usage::Hub>,
    account_quota: Arc<account_quota::Hub>,
    router: Arc<routing::RouterState>,
    github: Arc<github::Hub>,
    web_auth: Arc<web_auth::WebAuth>,

    /// Installed hook execution shared by presentation and automation adapters.
    scripts: agentworks_scripting::Hub,
}

struct Session {
    id: String,
    provider: String,
    /// Working directory and its catalog location; `relocate` changes both together.
    place: std::sync::RwLock<Place>,
    title: String,
    initial_model: Option<String>,
    created: u64,
    host_id: String,
    data: Mutex<SessionData>,
    tx: broadcast::Sender<Value>,
    commands: Mutex<Option<mpsc::Sender<session_runtime::Command>>>,
    store: Arc<Mutex<store::Store>>,
    approvals: Mutex<HashMap<String, Approval>>,
    worker: Mutex<Option<tokio::task::JoinHandle<()>>>,
    mcp_endpoint: std::net::SocketAddr,
    mcp_token: Mutex<String>,
    mcp_refresh_pending: std::sync::atomic::AtomicBool,
    mcp_upstreams: mcp_upstreams::SessionState,
    /// Restart harness: the next local start re-reads the login environment.
    fresh_environment: std::sync::atomic::AtomicBool,
    /// U-02; cloned from the app hub so `emit` needs no global state.
    notifications: notifications::Hub,
    /// Script host; derives tool views from events emitted by this session.
    scripts: agentworks_scripting::Hub,
    /// Account quota shared with every session on the same host and family.
    account_quota: Arc<account_quota::Hub>,
}

#[derive(Clone)]
struct Place {
    cwd: PathBuf,
    location_id: String,
}
impl Place {
    fn at(cwd: PathBuf, location_id: String) -> std::sync::RwLock<Self> {
        std::sync::RwLock::new(Self { cwd, location_id })
    }
}

struct Approval {
    request: Value,
    /// `permission` (session/request_permission) or `question` (elicitation/create).
    kind: &'static str,
    /// L-02: why a question cannot be shown as a form; it can still be skipped or cancelled.
    unsupported: Option<String>,
    /// Permission: the option ID string. Question: the ACP elicitation response.
    answer: oneshot::Sender<Option<Value>>,
}
impl Approval {
    fn event(&self, id: &str) -> Value {
        json!({"id":id,"kind":self.kind,"request":self.request,"unsupported":self.unsupported})
    }
}

impl Session {
    fn emit(&self, kind: &str, mut data: Value) {
        fn redact(value: &mut Value, token: &str) {
            match value {
                Value::String(s) => *s = s.replace(token, "[redacted]"),
                Value::Array(a) => {
                    for v in a {
                        redact(v, token)
                    }
                }
                Value::Object(o) => {
                    for v in o.values_mut() {
                        redact(v, token)
                    }
                }
                _ => {}
            }
        }
        redact(&mut data, &self.mcp_token.lock().unwrap());
        secrets::scrub(&self.id, &mut data);
        let mut state = self.data.lock().unwrap();
        if kind == "status" {
            // A concurrent worker may have advanced state before this event acquired
            // the lock. Publish the actual state rather than an obsolete transition.
            data["status"] = json!(state.status);
            data["explicitlySuspended"] = json!(state.lifecycle.suspended);
            data["asleep"] = json!(state.lifecycle.asleep);
        }
        if let Some(origin) = state.automation.as_mut().filter(|a| a.outcome.is_none()) {
            origin.outcome = match kind {
                "turn_end" => Some(
                    if data["timedOut"].is_string() {
                        "timed_out"
                    } else if data["stopReason"] == "cancelled" {
                        "cancelled"
                    } else {
                        "completed"
                    }
                    .into(),
                ),
                "error" => Some(
                    if data["timedOut"].is_string() {
                        "timed_out"
                    } else {
                        "failed"
                    }
                    .into(),
                ),
                "interrupted" => Some("interrupted".into()),
                _ => None,
            };
        }
        if matches!(
            kind,
            "continuation" | "user" | "status" | "completion_reported"
        ) {
            data["continuationState"] =
                serde_json::to_value(&state.continuation).unwrap_or(Value::Null);
        }
        // A job's outcome becomes its own transcript event, after the event that ended it.
        let finished = if kind == "async_task_connection" {
            state.async_tasks.connection(data["supported"] == true)
        } else if kind == "acp" {
            state.async_tasks.observe(&data).into_iter().collect()
        } else {
            vec![]
        };
        state.seq += 1;
        if kind == "async_task_finished" {
            let seq = state.seq;
            state.async_tasks.record(&data, seq);
        }
        let time = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_millis() as u64;
        let event = json!({"seq":state.seq,"kind":kind,"time":time,"data":data});
        if kind == "user" {
            state.last_prompt = Some(event.clone());
        }
        if kind == "antigravity_quota" && self.provider == "antigravity" {
            self.account_quota
                .observe_antigravity(&self.host_id, &self.id, &event["data"]);
        }
        if kind == "acp" {
            let family = account_quota::family(&self.provider, state.model_provider.as_deref());
            self.account_quota
                .observe(&self.host_id, &family, &self.id, time, &event["data"]);
        }
        // U-02: fan out noteworthy events to connected browsers.
        if notifications::classify(kind, &event["data"]).is_some()
            || matches!(kind, "approval_resolved" | "completion_reported")
        {
            let (title, project_id) = (
                state
                    .lifecycle
                    .title
                    .clone()
                    .unwrap_or_else(|| self.title.clone()),
                state.project_id.clone(),
            );
            self.notifications.observe(
                &notifications::Context {
                    session_id: &self.id,
                    title: &title,
                    provider: &self.provider,
                    project_id: project_id.as_deref(),
                },
                state.seq,
                time,
                kind,
                &event["data"],
            );
        }
        retain(&mut state, &event);
        if let Err(error) = self.store.lock().unwrap().event(&self.id, &state, &event) {
            if state.storage_error.is_none() {
                tracing::error!(
                    session = %self.id,
                    "Could not persist the session: {}",
                    agentworks_runtime::provider::safe_error(&error.to_string())
                );
            }
            state.storage_error = Some(
                "Session could not be saved to disk. Check server storage before continuing."
                    .into(),
            );
            state.status = "error".into();
        }
        // Publish the tool before any derived header/progress for it.
        let _ = self.tx.send(event.clone());
        if kind == "acp" {
            self.scripts.update(
                &self.id,
                (&self.provider, &self.cwd()),
                &self.tx,
                state.seq,
                &event["data"],
            );
        }
        if let Some(message) = &state.storage_error {
            let _ = self
                .tx
                .send(json!({"kind":"storage_error","seq":state.seq,"data":{"message":message}}));
        }
        drop(state);
        for result in finished {
            self.emit("async_task_finished", result);
        }
    }
    /// Shows what startup is doing until the session is ready. Not part of the
    /// transcript: a browser that connects later reads it from the snapshot.
    fn startup(&self, step: &str) {
        self.data.lock().unwrap().startup = Some(step.into());
        let _ = self.tx.send(json!({"kind":"startup","data":{"step":step}}));
    }
    /// Delivers a transient live notice (e.g., failed MCP servers) to connected
    /// browsers and keeps it in memory only for the active harness run.
    fn live_notice(&self, mut update: Value) {
        update["_noticeId"] = json!(Uuid::new_v4().to_string());
        {
            let mut data = self.data.lock().unwrap();
            if !accepts_live_notice(&data) {
                return;
            }
            if data.live_notices.len() >= 20 {
                let extra = data.live_notices.len() - 19;
                data.live_notices.drain(..extra);
            }
            data.live_notices.push(update.clone());
        }
        let _ = self.tx.send(json!({"kind":"acp","data":update}));
    }
    fn status(&self, status: &str) {
        let mut startup_failed = false;
        {
            let mut data = self.data.lock().unwrap();
            data.status = if data.storage_error.is_some() {
                "error".into()
            } else {
                status.into()
            };
            if !matches!(status, "starting" | "resuming") {
                data.startup = None;
            }
            if matches!(status, "idle" | "error" | "closed" | "suspended") {
                data.turn_active = false;
                data.inbox_turn = None;
                data.native_rename = false;
            }
            if matches!(status, "error" | "closed" | "suspended") {
                data.live_notices.clear();
            }
            // Under this lock, so input queued during startup always sees the outcome.
            if data.input_queue.after_startup {
                match data.status.as_str() {
                    "idle" => {
                        let limited =
                            data.continuation.limited || data.continuation.due_at.is_some();
                        data.input_queue.startup_finished(limited);
                    }
                    "error" | "closed" | "suspended" => {
                        data.input_queue
                            .block("The session did not start; inspect, then resume the queue.");
                        startup_failed = true;
                    }
                    _ => {}
                }
            }
        }
        self.emit("status", json!({"status":status}));
        if startup_failed {
            input_queue::broadcast(self);
        }
    }
    fn meta(&self) -> Value {
        let data = self.data.lock().unwrap();
        // Display name of the current model for the session browser.
        let current = data.models["currentValue"]
            .as_str()
            .or(self.initial_model.as_deref());
        let model = current.map(|value| {
            data.models["options"]
                .as_array()
                .and_then(|o| o.iter().find(|o| o["value"] == value))
                .and_then(|o| o["name"].as_str())
                .unwrap_or(value)
                .to_owned()
        });
        json!({"id":self.id,"provider":self.provider,"cwd":self.cwd(),"additionalDirectories":data.additional_directories,"title":data.lifecycle.title.as_deref().unwrap_or(&self.title),"model":model,
            "archived":data.lifecycle.archived,"explicitlySuspended":data.lifecycle.suspended,"asleep":data.lifecycle.asleep,"created":self.created,"status":data.status,"turnRunning":data.turn_active,"lastUserSeq":data.last_prompt.as_ref().map(|e| &e["seq"]),
            "projectId":data.project_id,"hostId":self.host_id,"locationId":self.location_id(),"modelProvider":data.model_provider,"automation":data.automation,"initiatedBy":data.control_origin,"continuation":data.continuation,"fork":data.lineage,"pair":data.pair,"worktree":worktree_summary(&data),"role":role_summary(&data),"routing":data.routing,"providerCapabilities":data.agent_capabilities["sessionCapabilities"],"acpProtocolVersion":data.acp_protocol_version,"providerHistoryDeletion":if data.provider_history_deleted {Some("deleted")} else if data.provider_history_delete_pending {Some("pending")} else {None}})
    }
    /// Full snapshot for the HTTP API, with every retained event as stored.
    fn snapshot(&self) -> Value {
        self.snapshot_with(|events, _| (json!(events), None))
    }
    /// Browser snapshot: tool bodies are fetched on demand (`tool_bodies`). With
    /// `after`, a reconnecting browser receives only newer events, provided the
    /// retained window still continues from that sequence (`resumed`).
    fn browser_snapshot(&self, after: Option<u64>) -> Value {
        let headers = self.scripts.headers(&self.id);
        let mut opened_cut = false;
        let mut snapshot = self.snapshot_with(|events, seq| {
            // A merged chunk run the browser saw only part of cannot be resumed past.
            let resumed = after.filter(|&after| {
                after <= seq
                    && events.front().map_or(after == seq, |e| {
                        event_compaction::first_seq(e) <= after.saturating_add(1)
                    })
                    && !event_compaction::splits(events, after)
            });
            let compacted = agentworks_presentation::transcript::compact(
                events,
                resumed.unwrap_or(0),
                &headers,
            );
            if resumed.is_some() {
                return (json!(compacted), resumed);
            }
            let (opening, cut) =
                transcript_history::opening(transcript_history::without_superseded(compacted));
            opened_cut = cut;
            (json!(opening), None)
        });
        if opened_cut {
            snapshot["truncated"] = json!(true);
        }
        snapshot["toolHeaders"] = json!(headers);
        snapshot
    }
    fn snapshot_with(
        &self,
        events: impl FnOnce(&std::collections::VecDeque<Value>, u64) -> (Value, Option<u64>),
    ) -> Value {
        // Taken before session guards: never hold the store while waiting on them.
        let unacknowledged = self
            .store
            .lock()
            .unwrap()
            .unacknowledged(&self.id)
            .unwrap_or(0);
        let approvals = self.approvals.lock().unwrap();
        let data = self.data.lock().unwrap();
        let window = self.window(&data);
        let (events, resumed) = events(&window, data.seq);
        json!({"kind":"snapshot","seq":data.seq,"resumed":resumed,"session":{"id":self.id,"provider":self.provider,"acpProtocolVersion":data.acp_protocol_version,
            "cwd":self.cwd(),"additionalDirectories":data.additional_directories,"title":data.lifecycle.title.as_deref().unwrap_or(&self.title),"archived":data.lifecycle.archived,"explicitlySuspended":data.lifecycle.suspended,"asleep":data.lifecycle.asleep,"status":data.status,"projectId":data.project_id,"hostId":self.host_id,"locationId":self.location_id(),"modelProvider":data.model_provider,"automation":data.automation,"initiatedBy":data.control_origin,"continuation":data.continuation,"fork":data.lineage,"pair":data.pair,"worktree":worktree_summary(&data),"role":role_summary(&data),"routing":data.routing,"timeouts":data.timeouts,"effectiveTimeouts":timeouts::effective(data.timeouts.clone()),"providerHistoryDeletion":if data.provider_history_deleted {Some("deleted")} else if data.provider_history_delete_pending {Some("pending")} else {None},"inputQueue":data.input_queue,"lastUserSeq":data.last_prompt.as_ref().map(|e| &e["seq"]),"unacknowledged":unacknowledged,"startup":data.startup} ,"events":events,
            "truncated":window.front().is_some_and(|e|event_compaction::first_seq(e)>1),
            "liveNotices":if resumed.is_none() && accepts_live_notice(&data) { &data.live_notices[..] } else { &[] },
            "asyncTasks":data.async_tasks.snapshot(),"providerCapabilities":data.agent_capabilities["sessionCapabilities"],"acpProtocolVersion":data.acp_protocol_version,"sessionConfig":data.session_config,"permissionModes":data.permission_modes,"models":data.models,"attachments":attachments::policy(&self.provider,&data.prompt_capabilities),"commands":data.available_commands,"storageError":data.storage_error,
            "approvals":approvals.iter().map(|(id,a)|a.event(id)).collect::<Vec<_>>(),
            "toolProgress":self.scripts.views(&self.id)})
    }
    fn read_window(&self) -> Result<(VecDeque<Value>, usize), String> {
        let recent = self.store.lock().unwrap().recent(&self.id);
        store::window(recent.map_err(|e| e.to_string())?).map_err(|e| e.to_string())
    }
    /// The retained event window, read from the store while the session is parked.
    fn window<'a>(&self, data: &'a SessionData) -> Cow<'a, VecDeque<Value>> {
        if !data.parked {
            return Cow::Borrowed(&data.events);
        }
        Cow::Owned(self.read_window().map_or_else(
            |error| {
                tracing::error!(session = %self.id, "Could not read session history: {error}");
                VecDeque::new()
            },
            |(events, _)| events,
        ))
    }
    /// Drops the event window once no harness is attached. Stored events are the
    /// source of truth, except while a failed write has left them behind.
    fn park(&self) {
        let mut data = self.data.lock().unwrap();
        let released = self
            .worker
            .lock()
            .unwrap()
            .as_ref()
            .is_none_or(|worker| worker.is_finished());
        if released && !data.parked && data.storage_error.is_none() {
            data.events = VecDeque::new();
            data.live_notices.clear();
            data.bytes = 0;
            data.parked = true;
        }
    }
    /// Reloads the event window for a starting harness.
    fn unpark(&self) -> Result<(), String> {
        let mut data = self.data.lock().unwrap();
        if data.parked {
            (data.events, data.bytes) = self.read_window()?;
            data.parked = false;
        }
        Ok(())
    }
    fn display_title(&self) -> String {
        self.data
            .lock()
            .unwrap()
            .lifecycle
            .title
            .clone()
            .unwrap_or_else(|| self.title.clone())
    }
    fn cwd(&self) -> PathBuf {
        self.place.read().unwrap().cwd.clone()
    }
    fn location_id(&self) -> String {
        self.place.read().unwrap().location_id.clone()
    }
    fn metadata(&self) -> store::Metadata {
        let place = self.place.read().unwrap().clone();
        store::Metadata {
            id: self.id.clone(),
            provider: self.provider.clone(),
            cwd: place.cwd,
            title: self.title.clone(),
            initial_model: self.initial_model.clone(),
            created: self.created,
            host_id: self.host_id.clone(),
            location_id: place.location_id,
        }
    }
    fn send_command(&self, command: session_runtime::Command) -> Result<(), (StatusCode, String)> {
        if !matches!(
            command,
            session_runtime::Command::Cancel | session_runtime::Command::CancelInbox(_)
        ) && self.data.lock().unwrap().storage_error.is_some()
        {
            return Err(fail(
                StatusCode::INSUFFICIENT_STORAGE,
                "Session could not be saved to disk",
            ));
        }
        Self::handoff_command(self.commands.lock().unwrap().as_ref(), command)
    }
    fn handoff_command(
        commands: Option<&mpsc::Sender<session_runtime::Command>>,
        command: session_runtime::Command,
    ) -> Result<(), (StatusCode, String)> {
        commands
            .ok_or_else(|| fail(StatusCode::GONE, "Agent process unavailable"))?
            .try_send(command)
            .map_err(|_| {
                fail(
                    StatusCode::CONFLICT,
                    "Agent is unavailable or a command is pending",
                )
            })
    }
    fn send_prompt_command(
        &self,
        command: session_runtime::Command,
        request_id: &str,
    ) -> Result<(), (StatusCode, String)> {
        // Release the commands lock before taking data. Keep data locked through
        // handoff and persistence so a fast runtime outcome cannot overtake them.
        let commands = self.commands.lock().unwrap().clone();
        let mut data = self.data.lock().unwrap();
        if data.storage_error.is_some() {
            return Err(fail(
                StatusCode::INSUFFICIENT_STORAGE,
                "Session could not be saved to disk",
            ));
        }
        Self::handoff_command(commands.as_ref(), command)?;
        let before = data.input_queue.clone();
        data.input_queue.command_handed_off(request_id);
        if data.input_queue != before
            && self
                .store
                .lock()
                .unwrap()
                .save_state(&self.id, &data)
                .is_err()
        {
            // The command may already be executing. Preserve an inspectable
            // state, never report delivery as durable or dispatch the next item.
            data.input_queue = before;
            data.input_queue
                .finish_turn(&input_queue::Outcome::StorageFailure);
            data.storage_error = Some(
                "Could not save command handoff; inspect queued inputs before resuming".into(),
            );
            return Err(fail(
                StatusCode::INSUFFICIENT_STORAGE,
                "Command handoff could not be saved; delivery is uncertain",
            ));
        }
        Ok(())
    }
    fn set_commands(&self, commands: Value) {
        self.data.lock().unwrap().available_commands = commands.clone();
        self.emit("commands", commands);
    }
    fn set_models(&self, models: Value) {
        let model_provider = {
            let mut data = self.data.lock().unwrap();
            data.observe_goose_model(&models);
            data.models = models.clone();
            data.model_provider.clone()
        };
        model_catalog::record(
            &self.host_id,
            &self.provider,
            model_provider.as_deref(),
            &models,
        );
        self.emit("models", models);
    }
    fn set_permission_modes(&self, modes: Value) {
        self.data.lock().unwrap().permission_modes = modes.clone();
        self.emit("permission_modes", modes);
    }
    fn start_queued_prompt(&self) -> Result<bool, String> {
        let text = {
            let mut data = self.data.lock().unwrap();
            let Some(text) = data.queued_prompt.take() else {
                return Ok(false);
            };
            let id = data
                .automation
                .as_ref()
                .map(|a| format!("automation:{}", a.run_id))
                .unwrap_or_else(|| format!("create:{}", self.id));
            if let Some(origin) = data.automation.as_mut() {
                origin.outcome = None;
            }
            data.inbox_turn = None;
            data.input_queue.begin_turn(&text);
            data.requests.insert(id.clone());
            data.status = "running".into();
            data.turn_active = true;
            (text, id)
        };
        self.emit("user", json!({"text":text.0,"requestId":text.1}));
        self.emit("status", json!({"status":"running"}));
        self.send_command(session_runtime::Command::Prompt(text.0))
            .map_err(|(_, e)| e)?;
        Ok(true)
    }
    fn import_history(&self, updates: Vec<Value>) -> Result<(), String> {
        let mut data = self.data.lock().unwrap();
        if !data.import_pending {
            return Ok(());
        }
        let mut next = data.clone();
        let mut events = Vec::with_capacity(updates.len() + 1);
        for update in updates {
            let finished = next.async_tasks.observe(&update);
            next.seq += 1;
            events.push(json!({"seq":next.seq,"kind":"acp","data":update}));
            if let Some(result) = finished {
                next.seq += 1;
                next.async_tasks.record(&result, next.seq);
                events.push(json!({"seq":next.seq,"kind":"async_task_finished","data":result}));
            }
        }
        next.seq += 1;
        next.import_pending = false;
        events.push(
            json!({"seq":next.seq,"kind":"history_imported","data":{"updates":events.len()}}),
        );
        for event in &events {
            retain(&mut next, event);
        }
        self.store
            .lock()
            .unwrap()
            .batch(&self.id, &next, &events)
            .map_err(|_| "Could not save imported history to disk")?;
        *data = next;
        // Publish one snapshot so a large replay does not overflow browser event queues.
        drop(data);
        let _ = self.tx.send(self.browser_snapshot(None));
        Ok(())
    }
    fn clear_approvals(&self) {
        self.mcp_upstreams.cancel();
        let approvals = std::mem::take(&mut *self.approvals.lock().unwrap());
        for (id, approval) in approvals {
            let _ = approval.answer.send(None);
            self.emit("approval_resolved", json!({"id":id,"cancelled":true}));
        }
    }
}

/// Adds an event to the retained window. Parked sessions only keep it in the store.
fn retain(state: &mut SessionData, event: &Value) {
    if state.parked {
        return;
    }
    state.bytes += event.to_string().len();
    state.events.push_back(event.clone());
    while state.events.len() > MAX_EVENTS || state.bytes > MAX_EVENT_BYTES {
        if let Some(old) = state.events.pop_front() {
            state.bytes -= old.to_string().len();
        }
    }
}

/// Name and version of the session's role; the instructions stay server-side.
fn role_summary(data: &SessionData) -> Value {
    data.role.as_ref().map_or(
        Value::Null,
        |r| json!({"id":r.id,"name":r.name,"hash":r.hash}),
    )
}
fn worktree_summary(data: &SessionData) -> Value {
    data.worktree.as_ref().map_or(
        Value::Null,
        |o| json!({"owned":true,"path":o.path,"branch":o.branch,"mainTop":o.main_top,"removed":o.removed.is_some()}),
    )
}
fn fail(code: StatusCode, msg: impl Into<String>) -> (StatusCode, String) {
    (code, msg.into())
}
fn session(app: &App, id: &str) -> Result<Arc<Session>, (StatusCode, String)> {
    app.sessions
        .lock()
        .unwrap()
        .get(id)
        .cloned()
        .ok_or_else(|| fail(StatusCode::NOT_FOUND, "Session not found"))
}
fn main() -> Result<(), Box<dyn std::error::Error>> {
    // Before the PATH change below: a session MCP server gets the session's environment as is.
    let args: Vec<String> = std::env::args().collect();
    if args.get(1).is_some_and(|arg| arg == "mcp-launch") {
        return agentworks_worker::mcp_launch(&args[2..]);
    }
    add_mise_shims_to_path();
    tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()?
        .block_on(async_main())
}

async fn async_main() -> Result<(), Box<dyn std::error::Error>> {
    let args: Vec<String> = std::env::args().collect();
    if args.get(1).is_some_and(|arg| arg == "recovery") {
        return recovery::run(&args[2..]).map_err(|e| e.to_string().into());
    }
    if let Some(result) = agentworks_worker::dispatch(&args).await {
        return result;
    }
    if args.get(1).is_some_and(|a| a == "--service-protocol") {
        // 2: restarts are launched by systemd through the release directory's `current` link.
        println!("{}", json!({"serviceProtocol":2}));
        return Ok(());
    }
    if args.get(1).is_some_and(|a| a == "service") {
        return service_unit::run(&args[2..]).map_err(|e| e.to_string().into());
    }
    agentworks_runtime::log::init();
    let auth_mode = std::env::var("AGENTWORKS_AUTH_MODE").unwrap_or_else(|_| "existing".into());
    if !["existing", "api_key"].contains(&auth_mode.as_str()) {
        return Err("AGENTWORKS_AUTH_MODE must be existing or api_key".into());
    }
    let port = std::env::var("AGENTWORKS_PORT")
        .unwrap_or("4317".into())
        .parse::<u16>()?;
    let bind = std::env::var("AGENTWORKS_BIND")
        .unwrap_or_else(|_| "127.0.0.1".into())
        .parse::<IpAddr>()?;
    let roots: Vec<PathBuf> = match std::env::var_os("AGENTWORKS_ROOTS") {
        Some(paths) => std::env::split_paths(&paths).collect(),
        None => vec![std::env::current_dir()?],
    }
    .into_iter()
    .map(std::fs::canonicalize)
    .collect::<Result<_, _>>()?;
    if roots.is_empty() || roots.iter().any(|p| !p.is_dir()) {
        return Err("AGENTWORKS_ROOTS must contain existing directories".into());
    }
    let tls = tls::Config::from_env()?;
    let acceptor = tls.as_ref().map(tls::Config::acceptor).transpose()?;
    let listener = tokio::net::TcpListener::bind((bind, port)).await?;
    let catalog_path = std::env::var_os("AGENTWORKS_CATALOG_PATH")
        .map(PathBuf::from)
        .unwrap_or_else(|| {
            agentworks_runtime::provider::runtime_root()
                // Never the live service's store: install requires explicit paths in service.env.
                .join(".agentworks/dev/catalog.json")
        });
    let db_path = std::env::var_os("AGENTWORKS_DB_PATH")
        .map(PathBuf::from)
        .unwrap_or_else(|| catalog_path.with_extension("sessions.sqlite3"));
    // The catalog is not tied to the database path, so it needs its own lock.
    if let Some(parent) = catalog_path.parent().filter(|p| !p.as_os_str().is_empty()) {
        std::fs::create_dir_all(parent)?;
    }
    communication::init_orchestrator_dir()?;
    let _catalog_lock = store::exclusive(
        &catalog_path.with_extension("json.lock"),
        "Another Agentworks process is already using this catalog",
    )
    .map_err(|e| e.to_string())?;
    let web_auth = web_auth::WebAuth::configure(
        tls.is_some(),
        catalog_path.with_extension("web-sign-ins.json"),
    )?;
    let mut store = store::Store::open(&db_path).map_err(|e| e.to_string())?;
    store
        .import_legacy(&db_path.with_file_name("legacy-sessions.json"))
        .map_err(|e| e.to_string())?;
    inbox_delivery::reconcile(&mut store).map_err(|(_, e)| e)?;
    event_compaction::startup(&mut store);
    let restored = store.load().map_err(|e| e.to_string())?;
    let scripts = scripting::start(&store)?;
    let attachment_root = db_path.with_extension("attachments");
    attachments::prune_orphans(
        &attachment_root,
        &restored.iter().map(|(m, _)| m.id.clone()).collect(),
    );
    attachments::init(attachment_root);
    model_catalog::init(db_path.with_extension("models.json"));
    // Kept beside the database but outside recovery snapshots, which copy only named files.
    secrets::init(
        std::env::var_os("AGENTWORKS_SECRETS_KEY_PATH")
            .map(PathBuf::from)
            .unwrap_or_else(|| db_path.with_extension("secrets.key")),
    );
    let mcp_listener = tokio::net::TcpListener::bind((std::net::Ipv4Addr::LOCALHOST, 0)).await?;
    let mcp_endpoint = mcp_listener.local_addr()?;
    // C-01: external stdio bridges discover this process's loopback endpoint here.
    controllers::publish_endpoint(db_path.with_extension("mcp-endpoint"), mcp_endpoint)?;
    let catalog = Arc::new(Mutex::new(Catalog::open(catalog_path)?));
    let app = App {
        sessions: Default::default(),
        discovery: Arc::new(tokio::sync::Semaphore::new(2)),
        roots: Arc::new(roots),
        port,
        bind,
        catalog: catalog.clone(),
        store: Arc::new(Mutex::new(store)),
        run_lock: Arc::new(tokio::sync::Mutex::new(())),
        workspace_lock: Arc::new(tokio::sync::Mutex::new(())),
        communication_lock: Arc::new(tokio::sync::Mutex::new(())),
        mcp_endpoint,
        restart: Arc::new(service_restart::Manager::new()),
        notifications: notifications::Hub::new(catalog),
        hosts: hosts::Hosts::new(),
        host_usage: Arc::new(host_usage::Hub::default()),
        account_quota: Arc::default(),
        router: Arc::default(),
        github: Arc::new(github::Hub::default()),
        web_auth: Arc::new(web_auth),

        scripts,
    };
    crate::scripting::bind_badge_sessions(&app.scripts, &app.sessions);
    if let Some(policy) = app
        .catalog
        .lock()
        .unwrap()
        .data
        .settings
        .timeouts
        .clone()
        .filter(|p| p.validate().is_ok())
    {
        timeouts::set_default(policy);
    }
    if let Some(enabled) = app.catalog.lock().unwrap().data.settings.claude_acp_v2 {
        agentworks_runtime::acp::set_claude_v2(enabled);
    }
    if let Some(enabled) = app.catalog.lock().unwrap().data.settings.codex_acp_v2 {
        agentworks_runtime::acp::set_codex_v2(enabled);
    }
    session_runtime::set_goose_tool_labels(
        app.catalog
            .lock()
            .unwrap()
            .data
            .settings
            .goose_tool_labels
            .unwrap_or(false),
    );
    mcp::set_session_servers(
        app.catalog
            .lock()
            .unwrap()
            .data
            .settings
            .session_mcp_servers
            .clone()
            .filter(|servers| {
                mcp::validate_session_servers(servers)
                    .inspect_err(|e| tracing::warn!("Ignoring saved session MCP servers: {e}"))
                    .is_ok()
            })
            .unwrap_or_default(),
    );
    let mut session_sources = Vec::new();
    for (metadata, mut data) in restored {
        if let Some(project) = data.project_id.clone() {
            // Mirrors the pre-explicit-folder fallback: a worktree's source checkout, else its cwd.
            let source = data
                .worktree
                .as_ref()
                .map_or_else(|| metadata.cwd.clone(), |w| w.main_top.clone());
            session_sources.push((project, metadata.host_id.clone(), source, metadata.created));
        }
        inbox_delivery::restore(&mut data);
        data.async_tasks.forget_finished_details();
        data.continuation.reconcile();
        lifecycle::settle_archived(&mut data);
        data.input_queue.recover();
        let pending = data.queued_prompt.take().is_some();
        let interrupted = data.turn_active
            || pending
            || matches!(data.status.as_str(), "running" | "waiting" | "cancelling");
        if let Some(project) = data.project_id.as_deref() {
            app.catalog
                .lock()
                .unwrap()
                .attach_location(project, &metadata.location_id)?;
        }
        data.status = "suspended".into();
        data.turn_active = false;
        data.inbox_turn = None;
        // One window at a time: all of them together would be the server's largest allocation.
        let recent = app.store.lock().unwrap().recent(&metadata.id);
        let (window, _) =
            store::window(recent.map_err(|e| e.to_string())?).map_err(|e| e.to_string())?;
        // U-05: rebuild derived progress from the retained event window.
        let replay: Vec<(u64, Value)> = window
            .iter()
            .filter(|e| e["kind"] == "acp")
            .filter_map(|e| Some((e["seq"].as_u64()?, e["data"].clone())))
            .collect();
        // Retained reports seed shared account quota with their original receipt times.
        let family = account_quota::family(&metadata.provider, data.model_provider.as_deref());
        for event in window
            .iter()
            .filter(|e| e["kind"] == "antigravity_quota" && metadata.provider == "antigravity")
        {
            app.account_quota
                .observe_antigravity(&metadata.host_id, &metadata.id, &event["data"]);
        }
        for event in window.iter().filter(|e| e["kind"] == "acp") {
            if let Some(time) = event["time"].as_u64() {
                app.account_quota.observe(
                    &metadata.host_id,
                    &family,
                    &metadata.id,
                    time,
                    &event["data"],
                );
            }
        }
        let (tx, _) = broadcast::channel(128);
        let s = Arc::new(Session {
            id: metadata.id,
            provider: metadata.provider,
            title: metadata.title,
            initial_model: metadata.initial_model,
            created: metadata.created,
            host_id: metadata.host_id,
            place: Place::at(metadata.cwd, metadata.location_id),
            data: Mutex::new(data),
            tx,
            commands: Mutex::new(None),
            store: app.store.clone(),
            approvals: Default::default(),
            worker: Default::default(),
            mcp_endpoint: app.mcp_endpoint,
            mcp_token: Mutex::new(Uuid::new_v4().to_string()),
            mcp_refresh_pending: std::sync::atomic::AtomicBool::new(false),
            mcp_upstreams: Default::default(),
            fresh_environment: Default::default(),
            notifications: app.notifications.clone(),
            scripts: app.scripts.clone(),
            account_quota: app.account_quota.clone(),
        });
        for (seq, data) in &replay {
            app.scripts
                .replay(&s.id, (&s.provider, &s.cwd()), &s.tx, *seq, data);
        }
        if interrupted {
            s.emit("interrupted",json!({"message":"The server stopped during this turn. It was not automatically retried. Check the last tool result before continuing."}));
        }
        s.status("suspended");
        app.sessions.lock().unwrap().insert(s.id.clone(), s);
    }
    match app
        .catalog
        .lock()
        .unwrap()
        .adopt_session_directories(&session_sources)
    {
        Ok(adopted) if !adopted.is_empty() => {
            eprintln!(
                "Restored project folders from session history for {} project(s)",
                adopted.len()
            )
        }
        Ok(_) => {}
        Err(e) => eprintln!("Could not restore project folders from session history: {e}"),
    }
    service_restart::initialize(&app)?;
    input_queue::initialize(&app)?;
    tokio::spawn(service_restart::scheduler(app.clone()));
    app.hosts.install();
    for host in app.catalog.lock().unwrap().data.hosts.clone() {
        app.hosts.start(host);
    }
    let scheduler = tokio::spawn(limit_resume::scheduler(app.clone()));
    let inbox_scheduler = tokio::spawn(inbox_delivery::scheduler(app.clone()));
    let input_scheduler = tokio::spawn(input_queue::scheduler(app.clone()));
    tokio::spawn(automations::scheduler(app.clone()));
    tokio::spawn(github_tracking::scheduler(app.clone()));
    tokio::spawn(scripting::actions::maintenance(app.clone()));
    agentworks_runtime::model_providers::install_key_store(Box::new(model_providers::VaultKeys(
        app.clone(),
    )));
    model_providers::migrate_keys(&app);
    github::octobot::sync(&app);
    tokio::spawn(idle_sleep::scheduler(app.clone()));
    secrets::set_lock_minutes(
        app.catalog
            .lock()
            .unwrap()
            .data
            .settings
            .secrets_lock_minutes
            .unwrap_or(catalog::DEFAULT_SECRETS_LOCK_MINUTES),
    );
    secrets::resume_rotation(&app).await;
    tokio::spawn(mcp::serve_bridge(app.clone(), mcp_listener));
    let router = Router::new()
        .route(
            "/api/service/restart",
            get(service_restart::status).post(service_restart::post),
        )
        .route("/api/service/restart/cancel", post(service_restart::cancel))
        .route("/", get(hosting::index))
        .route("/api/auth", get(web_auth::status))
        .route("/api/auth/login", post(web_auth::login))
        .route("/api/auth/logout", post(web_auth::logout))
        .route(
            "/login.js",
            get(|| async {
                (
                    [(header::CONTENT_TYPE, "text/javascript; charset=utf-8")],
                    include_str!("../../../web/login.js"),
                )
            }),
        )
        .route(
            "/app.js",
            get(|| async {
                (
                    [(header::CONTENT_TYPE, "text/javascript; charset=utf-8")],
                    include_str!("../../../web/app.js"),
                )
            }),
        )
        .route(
            "/shell.css",
            get(|| async {
                (
                    [(header::CONTENT_TYPE, "text/css; charset=utf-8")],
                    include_str!("../../../web/shell.css"),
                )
            }),
        )
        .route(
            "/style.css",
            get(|| async {
                (
                    [(header::CONTENT_TYPE, "text/css; charset=utf-8")],
                    include_str!("../../../web/style.css"),
                )
            }),
        )
        .route(
            "/context-menu.js",
            get(|| async {
                (
                    [(header::CONTENT_TYPE, "text/javascript; charset=utf-8")],
                    include_str!("../../../web/context-menu.js"),
                )
            }),
        )
        .route(
            "/flyout.js",
            get(|| async {
                (
                    [(header::CONTENT_TYPE, "text/javascript; charset=utf-8")],
                    include_str!("../../../web/flyout.js"),
                )
            }),
        )
        .route(
            "/side-panel.js",
            get(|| async {
                (
                    [(header::CONTENT_TYPE, "text/javascript; charset=utf-8")],
                    include_str!("../../../web/side-panel.js"),
                )
            }),
        )
        .route(
            "/resize-handle.js",
            get(|| async {
                (
                    [(header::CONTENT_TYPE, "text/javascript; charset=utf-8")],
                    include_str!("../../../web/resize-handle.js"),
                )
            }),
        )
        .route(
            "/sidebar-pin.js",
            get(|| async {
                (
                    [(header::CONTENT_TYPE, "text/javascript; charset=utf-8")],
                    include_str!("../../../web/sidebar-pin.js"),
                )
            }),
        )
        .route(
            "/hermes-settings.js",
            get(|| async {
                (
                    [(header::CONTENT_TYPE, "text/javascript; charset=utf-8")],
                    include_str!("../../../web/hermes-settings.js"),
                )
            }),
        )
        .route(
            "/background-jobs.js",
            get(|| async {
                (
                    [(header::CONTENT_TYPE, "text/javascript; charset=utf-8")],
                    include_str!("../../../web/background-jobs.js"),
                )
            }),
        )
        .route(
            "/acp-v2.js",
            get(|| async {
                (
                    [(header::CONTENT_TYPE, "text/javascript; charset=utf-8")],
                    include_str!("../../../web/acp-v2.js"),
                )
            }),
        )
        .route(
            "/subagents.js",
            get(|| async {
                (
                    [(header::CONTENT_TYPE, "text/javascript; charset=utf-8")],
                    include_str!("../../../web/subagents.js"),
                )
            }),
        )
        .route(
            "/usage-status.js",
            get(|| async {
                (
                    [(header::CONTENT_TYPE, "text/javascript; charset=utf-8")],
                    include_str!("../../../web/usage-status.js"),
                )
            }),
        )
        .route(
            "/notification-tray.js",
            get(|| async {
                (
                    [(header::CONTENT_TYPE, "text/javascript; charset=utf-8")],
                    include_str!("../../../web/notification-tray.js"),
                )
            }),
        )
        .route(
            "/notifications.js",
            get(|| async {
                (
                    [(header::CONTENT_TYPE, "text/javascript; charset=utf-8")],
                    include_str!("../../../web/notifications.js"),
                )
            }),
        )
        .route(
            "/image-viewer.js",
            get(|| async {
                (
                    [(header::CONTENT_TYPE, "text/javascript; charset=utf-8")],
                    include_str!("../../../web/image-viewer.js"),
                )
            }),
        )
        .route(
            "/model-catalog.js",
            get(|| async {
                (
                    [(header::CONTENT_TYPE, "text/javascript; charset=utf-8")],
                    include_str!("../../../web/model-catalog.js"),
                )
            }),
        )
        .route(
            "/model-providers.js",
            get(|| async {
                (
                    [(header::CONTENT_TYPE, "text/javascript; charset=utf-8")],
                    include_str!("../../../web/model-providers.js"),
                )
            }),
        )
        .route(
            "/session-model-provider.js",
            get(|| async {
                (
                    [(header::CONTENT_TYPE, "text/javascript; charset=utf-8")],
                    include_str!("../../../web/session-model-provider.js"),
                )
            }),
        )
        .route(
            "/additional-directories.js",
            get(|| async {
                (
                    [(header::CONTENT_TYPE, "text/javascript; charset=utf-8")],
                    include_str!("../../../web/additional-directories.js"),
                )
            }),
        )
        .route(
            "/directory-picker.js",
            get(|| async {
                (
                    [(header::CONTENT_TYPE, "text/javascript; charset=utf-8")],
                    include_str!("../../../web/directory-picker.js"),
                )
            }),
        )
        .route(
            "/create-place.js",
            get(|| async {
                (
                    [(header::CONTENT_TYPE, "text/javascript; charset=utf-8")],
                    include_str!("../../../web/create-place.js"),
                )
            }),
        )
        .route(
            "/create-sections.js",
            get(|| async {
                (
                    [(header::CONTENT_TYPE, "text/javascript; charset=utf-8")],
                    include_str!("../../../web/create-sections.js"),
                )
            }),
        )
        .route(
            "/attachments.js",
            get(|| async {
                (
                    [(header::CONTENT_TYPE, "text/javascript; charset=utf-8")],
                    include_str!("../../../web/attachments.js"),
                )
            }),
        )
        .route(
            "/chat-references.js",
            get(|| async {
                (
                    [(header::CONTENT_TYPE, "text/javascript; charset=utf-8")],
                    include_str!("../../../web/chat-references.js"),
                )
            }),
        )
        .route(
            "/workspace.js",
            get(|| async {
                (
                    [(header::CONTENT_TYPE, "text/javascript; charset=utf-8")],
                    include_str!("../../../web/workspace.js"),
                )
            }),
        )
        .route(
            "/worktree-controls.js",
            get(|| async {
                (
                    [(header::CONTENT_TYPE, "text/javascript; charset=utf-8")],
                    include_str!("../../../web/worktree-controls.js"),
                )
            }),
        )
        .route(
            "/input-queue.js",
            get(|| async {
                (
                    [(header::CONTENT_TYPE, "text/javascript; charset=utf-8")],
                    include_str!("../../../web/input-queue.js"),
                )
            }),
        )
        .route(
            "/questions.js",
            get(|| async {
                (
                    [(header::CONTENT_TYPE, "text/javascript; charset=utf-8")],
                    include_str!("../../../web/questions.js"),
                )
            }),
        )
        .route(
            "/tasks.js",
            get(|| async {
                (
                    [(header::CONTENT_TYPE, "text/javascript")],
                    include_str!("../../../web/tasks.js"),
                )
            }),
        )
        .route(
            "/task-mentions.js",
            get(|| async {
                (
                    [(header::CONTENT_TYPE, "text/javascript")],
                    include_str!("../../../web/task-mentions.js"),
                )
            }),
        )
        .route(
            "/mentions.js",
            get(|| async {
                (
                    [(header::CONTENT_TYPE, "text/javascript; charset=utf-8")],
                    include_str!("../../../web/mentions.js"),
                )
            }),
        )
        .route(
            "/parser-scripts.js",
            get(|| async {
                (
                    [(header::CONTENT_TYPE, "text/javascript; charset=utf-8")],
                    include_str!("../../../web/parser-scripts.js"),
                )
            }),
        )
        .route(
            "/mcp-servers.js",
            get(|| async {
                (
                    [(header::CONTENT_TYPE, "text/javascript; charset=utf-8")],
                    include_str!("../../../web/mcp-servers.js"),
                )
            }),
        )
        .route(
            "/info-tips.js",
            get(|| async {
                (
                    [(header::CONTENT_TYPE, "text/javascript; charset=utf-8")],
                    include_str!("../../../web/info-tips.js"),
                )
            }),
        )
        .route(
            "/secrets.js",
            get(|| async {
                (
                    [(header::CONTENT_TYPE, "text/javascript; charset=utf-8")],
                    include_str!("../../../web/secrets.js"),
                )
            }),
        )
        .route(
            "/timeout-controls.js",
            get(|| async {
                (
                    [(header::CONTENT_TYPE, "text/javascript; charset=utf-8")],
                    include_str!("../../../web/timeout-controls.js"),
                )
            }),
        )
        .route(
            "/diff.js",
            get(|| async {
                (
                    [(header::CONTENT_TYPE, "text/javascript; charset=utf-8")],
                    include_str!("../../../web/diff.js"),
                )
            }),
        )
        .route(
            "/session-badges.js",
            get(|| async {
                (
                    [(header::CONTENT_TYPE, "text/javascript; charset=utf-8")],
                    include_str!("../../../web/session-badges.js"),
                )
            }),
        )
        .route(
            "/github-browser.js",
            get(|| async {
                (
                    [(header::CONTENT_TYPE, "text/javascript; charset=utf-8")],
                    include_str!("../../../web/github-browser.js"),
                )
            }),
        )
        .route(
            "/github.js",
            get(|| async {
                (
                    [(header::CONTENT_TYPE, "text/javascript; charset=utf-8")],
                    include_str!("../../../web/github.js"),
                )
            }),
        )
        .route(
            "/git-context.js",
            get(|| async {
                (
                    [(header::CONTENT_TYPE, "text/javascript; charset=utf-8")],
                    include_str!("../../../web/git-context.js"),
                )
            }),
        )
        .route(
            "/workspace.css",
            get(|| async {
                (
                    [(header::CONTENT_TYPE, "text/css; charset=utf-8")],
                    include_str!("../../../web/workspace.css"),
                )
            }),
        )
        .route(
            "/inbox-delivery.js",
            get(|| async {
                (
                    [(header::CONTENT_TYPE, "text/javascript; charset=utf-8")],
                    include_str!("../../../web/inbox-delivery.js"),
                )
            }),
        )
        .route(
            "/communication.js",
            get(|| async {
                (
                    [(header::CONTENT_TYPE, "text/javascript; charset=utf-8")],
                    include_str!("../../../web/communication.js"),
                )
            }),
        )
        .route(
            "/palettes.js",
            get(|| async {
                (
                    [(header::CONTENT_TYPE, "text/javascript; charset=utf-8")],
                    include_str!("../../../web/palettes.js"),
                )
            }),
        )
        .route(
            "/mermaid.js",
            get(|| async {
                (
                    [(header::CONTENT_TYPE, "text/javascript; charset=utf-8")],
                    include_str!("../../../web/mermaid.js"),
                )
            }),
        )
        .route(
            "/mermaid-frame.html",
            get(|| async {
                (
                    [(header::CONTENT_TYPE, "text/html; charset=utf-8")],
                    include_str!("../../../web/mermaid-frame.html"),
                )
            }),
        )
        .route(
            "/mermaid-frame.bundle.js",
            get(|| async {
                (
                    [(header::CONTENT_TYPE, "text/javascript; charset=utf-8")],
                    include_str!("../../../web/mermaid-frame.bundle.js"),
                )
            }),
        )
        .route(
            "/markdown-composer.bundle.js",
            get(|| async {
                (
                    [(header::CONTENT_TYPE, "text/javascript; charset=utf-8")],
                    include_str!("../../../web/markdown-composer.bundle.js"),
                )
            }),
        )
        .route(
            "/markdown-composer-LICENSES.txt",
            get(|| async {
                (
                    [(header::CONTENT_TYPE, "text/plain; charset=utf-8")],
                    include_str!("../../../web/markdown-composer-LICENSES.txt"),
                )
            }),
        )
        .route(
            "/display-preferences.js",
            get(|| async {
                (
                    [(header::CONTENT_TYPE, "text/javascript; charset=utf-8")],
                    include_str!("../../../web/display-preferences.js"),
                )
            }),
        )
        .route(
            "/compaction.js",
            get(|| async {
                (
                    [(header::CONTENT_TYPE, "text/javascript; charset=utf-8")],
                    include_str!("../../../web/compaction.js"),
                )
            }),
        )
        .route(
            "/work-logs.js",
            get(|| async {
                (
                    [(header::CONTENT_TYPE, "text/javascript; charset=utf-8")],
                    include_str!("../../../web/work-logs.js"),
                )
            }),
        )
        .route("/api/locations", post(workspace::register_location))
        .route(
            "/api/directories",
            get(directories::browse).post(directories::create),
        )
        .route("/api/locations/{id}/files", get(workspace::list_files))
        .route("/api/locations/{id}/file", get(workspace::read_file))
        .route(
            "/api/automations",
            get(automations::list).post(automations::create),
        )
        .route(
            "/api/automations/{id}",
            axum::routing::put(automations::update).delete(automations::delete),
        )
        .route(
            "/api/automations/preview-script",
            post(automations::preview_script),
        )
        .route("/api/automations/{id}/script", get(automations::get_script))
        .route(
            "/api/automations/inspect-script",
            post(automations::inspect_script),
        )
        .route("/api/automations/{id}/run", post(automations::run))
        .route("/api/automations/{id}/runs", get(automations::runs))
        .route(
            "/api/automations/{id}/runs/{run_id}/log",
            get(automations::run_log),
        )
        .route(
            "/api/browser-errors",
            post(browser_errors::receive).layer(DefaultBodyLimit::max(64 * 1024)),
        )
        .route("/api/status", get(status))
        .route("/api/activity", get(activity))
        .route("/api/settings", get(get_settings).put(save_settings))
        .route(
            "/api/mcp/servers",
            get(mcp_upstreams::get).put(mcp_upstreams::save),
        )
        .route("/api/mcp/preview", post(mcp_upstreams::preview))
        .route("/api/roles", get(roles::get_roles).post(roles::create))
        .route(
            "/api/roles/{id}",
            axum::routing::put(roles::update).delete(roles::delete),
        )
        .route("/api/scripts", get(scripting::get_scripts))
        .route("/api/scripts/{name}/actions/{action}/run", post(scripting::actions::run))
        .route(
            "/api/scripts/{name}",
            axum::routing::put(scripting::put_script).delete(scripting::delete_script),
        )
        .route(
            "/api/scripts/{name}/enabled",
            axum::routing::put(scripting::put_enabled),
        )
        .route(
            "/api/scripts/{name}/priority",
            axum::routing::put(scripting::put_priority),
        )
        .route("/api/timeouts", get(get_timeouts).put(save_timeouts))
        .route("/api/secrets", get(secrets::list).post(secrets::create))
        .route("/api/secrets/status", get(secrets::get_status))
        .route("/api/secrets/unlock", post(secrets::unlock))
        .route("/api/secrets/lock", post(secrets::lock_now))
        .route(
            "/api/secrets/password",
            axum::routing::put(secrets::set_password),
        )
        .route("/api/secrets/rotate", post(secrets::rotate_key))
        .route("/api/secrets/passkeys", post(secrets::add_passkey))
        .route(
            "/api/secrets/passkeys/{id}",
            axum::routing::delete(secrets::remove_passkey),
        )
        .route(
            "/api/secrets/lock-timeout",
            axum::routing::put(secrets::set_lock_timeout),
        )
        .route(
            "/api/secrets/{id}",
            axum::routing::put(secrets::update).delete(secrets::delete),
        )
        .route(
            "/api/notifications",
            get(get_notifications).put(save_notifications),
        )
        .route("/api/notifications/events", get(notification_events))
        .route("/api/notifications/inbox", get(notification_inbox))
        .route(
            "/api/notifications/inbox/dismiss",
            post(dismiss_notifications),
        )
        .route(
            "/api/notifications/inbox/events",
            get(notification_inbox_events),
        )
        .route(
            "/api/sessions/{id}/timeouts",
            axum::routing::put(save_session_timeouts),
        )
        .route("/api/models", get(cached_models).post(discover_models))
        .route(
            "/api/model-providers",
            get(model_providers::list).post(model_providers::update),
        )
        .route("/api/external-sessions", post(list_external_sessions))
        .route("/api/sessions/import", post(import_session))
        .route("/api/dashboard/host-usage/events", get(host_usage::events))
        .route("/api/account-quota/events", get(account_quota::events))
        .route(
            "/api/sessions/{id}/quota/refresh",
            post(account_quota::refresh),
        )
        .route("/api/catalog", get(get_catalog))
        .route(
            "/api/orchestrator",
            get(orchestrator::get)
                .post(orchestrator::create)
                .delete(orchestrator::clear),
        )
        .route("/api/orchestrator/fork", post(orchestrator::fork))
        .route("/api/hosts", post(hosts::add))
        .route("/api/hosts/enroll/events", get(enrollment::upgrade))
        .route(
            "/host-enrollment.js",
            get(|| async {
                (
                    [(header::CONTENT_TYPE, "text/javascript; charset=utf-8")],
                    include_str!("../../../web/host-enrollment.js"),
                )
            }),
        )
        .route(
            "/vendor/xterm.mjs",
            get(|| async {
                (
                    [(header::CONTENT_TYPE, "text/javascript; charset=utf-8")],
                    include_str!("../../../web/vendor/xterm.mjs"),
                )
            }),
        )
        .route(
            "/vendor/xterm-addon-web-links.mjs",
            get(|| async {
                (
                    [(header::CONTENT_TYPE, "text/javascript; charset=utf-8")],
                    include_str!("../../../web/vendor/xterm-addon-web-links.mjs"),
                )
            }),
        )
        .route(
            "/vendor/xterm.css",
            get(|| async {
                (
                    [(header::CONTENT_TYPE, "text/css; charset=utf-8")],
                    include_str!("../../../web/vendor/xterm.css"),
                )
            }),
        )
        .route(
            "/vendor/xterm.LICENSE",
            get(|| async {
                (
                    [(header::CONTENT_TYPE, "text/plain; charset=utf-8")],
                    include_str!("../../../web/vendor/xterm.LICENSE"),
                )
            }),
        )
        .route(
            "/api/hosts/{id}",
            axum::routing::delete(hosts::remove).patch(hosts::update),
        )
        .route(
            "/api/hosts/{id}/environment",
            axum::routing::put(hosts::set_environment),
        )
        .route("/api/hosts/{id}/reconnect", post(hosts::reconnect))
        .route("/api/hosts/{id}/update-worker", post(enrollment::update))
        .route(
            "/api/hosts/{id}/terminal",
            post(terminal::open_host).delete(terminal::stop_host),
        )
        .route(
            "/api/hosts/{id}/terminal/events",
            get(terminal::host_events),
        )
        .route(
            "/api/hosts/{id}/roots",
            axum::routing::put(hosts::set_roots),
        )
        .route("/api/projects", post(create_project))
        .route(
            "/api/projects/{id}",
            axum::routing::patch(rename_project).delete(delete_project),
        )
        .route(
            "/api/projects/{id}/tasks",
            get(tasks::list).post(tasks::create),
        )
        .route(
            "/api/projects/{id}/tasks/{taskId}",
            get(tasks::get).put(tasks::update).delete(tasks::delete),
        )
        .route("/api/projects/{id}/archive", post(archive_project))
        .route(
            "/api/projects/{id}/workspace-policy",
            get(worktrees::get_policy).put(worktrees::put_policy),
        )
        .route("/api/worktrees/list", post(worktrees::list))
        .route(
            "/api/projects/{id}/controllers",
            get(controllers::list).post(controllers::create),
        )
        .route("/api/controllers/{id}/revoke", post(controllers::revoke))
        .route("/api/controllers/{id}/audit", get(controllers::audit))
        .route("/api/sessions/{id}/project", post(assign_project))
        .route("/api/sessions", get(list_sessions).post(create_session))
        .route(
            "/api/sessions/{id}",
            get(get_session)
                .patch(lifecycle::update)
                .delete(delete_session),
        )
        .route(
            "/api/sessions/{id}/secrets",
            get(secrets::get_assignments).put(secrets::set_assignments),
        )
        .route(
            "/api/sessions/{id}/agent-access",
            get(communication::get_access).put(communication::set_access),
        )
        .route(
            "/api/sessions/{id}/completion",
            get(completion::get_completion),
        )
        .route(
            "/api/sessions/{id}/inbox-delivery",
            get(inbox_delivery::get).put(inbox_delivery::configure),
        )
        .route("/api/sessions/{id}/peers", get(communication::get_peers))
        .route(
            "/api/sessions/{id}/mailbox",
            get(communication::get_mailbox).post(communication::post_message),
        )
        .route(
            "/api/sessions/{id}/mailbox/{message}/ack",
            post(communication::ack_message),
        )
        .route(
            "/api/sessions/{id}/mailbox/ack-all",
            post(communication::ack_all),
        )
        .route(
            "/api/sessions/{id}/agent-audit",
            get(communication::audit_log),
        )
        .route(
            "/api/sessions/{id}/continuation",
            axum::routing::put(limit_resume::configure),
        )
        .route("/api/sessions/{id}/prompt", post(prompt))
        .route(
            "/api/sessions/{id}/attachments",
            post(attachments::upload).layer(DefaultBodyLimit::max(attachments::MAX_IMAGE_BYTES)),
        )
        .route(
            "/api/sessions/{id}/attachments/{attachment}",
            get(attachments::content).delete(attachments::discard),
        )
        .route(
            "/api/sessions/{id}/queue",
            get(input_queue::get).post(input_queue::enqueue),
        )
        .route("/api/sessions/{id}/queue/resume", post(input_queue::resume))
        .route(
            "/api/sessions/{id}/queue/{item}",
            axum::routing::patch(input_queue::edit).delete(input_queue::remove),
        )
        .route(
            "/api/sessions/{id}/async-tasks/stop",
            post(async_tasks::stop),
        )
        .route("/api/sessions/{id}/cancel", post(cancel))
        .route("/api/sessions/{id}/stop", post(cancel))
        .route("/api/sessions/{id}/suspend", post(lifecycle::suspend))
        .route("/api/sessions/{id}/resume", post(resume))
        .route("/api/sessions/{id}/restart", post(restart))
        .route(
            "/api/sessions/{id}/codex-transcript",
            get(codex_transcript::info).delete(codex_transcript::delete_backups),
        )
        .route(
            "/api/sessions/{id}/codex-transcript/compact",
            post(codex_transcript::compact_now),
        )
        .route("/api/sessions/{id}/directory", post(relocation::change))
        .route(
            "/api/sessions/{id}/additional-directories",
            post(relocation::set_additional),
        )
        .route("/api/sessions/{id}/model", post(set_model))
        .route(
            "/api/sessions/{id}/model-provider",
            post(model_providers::rebind),
        )
        .route(
            "/api/sessions/{id}/configuration",
            get(session_config::get).post(session_config::set),
        )
        .route("/api/sessions/{id}/fork", post(fork_session))
        .route("/api/sessions/{id}/pair", post(pair_session))
        .route(
            "/api/sessions/{id}/permission-mode",
            get(permission_modes::get).post(permission_modes::set),
        )
        .route("/api/sessions/{id}/approvals/{approval}", post(approve))
        .route(
            "/api/sessions/{id}/questions/{question}",
            post(answer_question),
        )
        .route(
            "/api/model-providers/{id}/auth",
            post(terminal::open_provider_auth).delete(terminal::stop_provider_auth),
        )
        .route(
            "/api/model-providers/{id}/auth/events",
            get(terminal::provider_auth_events),
        )
        .route("/api/hermes/{id}/status", get(terminal::hermes_status))
        .route(
            "/api/hermes/{id}/auth",
            post(terminal::open_hermes_auth).delete(terminal::stop_hermes_auth),
        )
        .route(
            "/api/hermes/{id}/auth/events",
            get(terminal::hermes_auth_events),
        )
        .route(
            "/api/model-providers/{id}/codex-auth",
            post(codex_oauth::start)
                .get(codex_oauth::status)
                .delete(codex_oauth::disconnect),
        )
        .route(
            "/api/model-providers/{id}/codex-auth/device",
            post(codex_oauth::start_device),
        )
        .route(
            "/api/model-providers/{id}/codex-auth/cancel",
            post(codex_oauth::cancel),
        )
        .route("/api/sessions/{id}/terminal", post(terminal::open))
        .route("/api/sessions/{id}/terminal/events", get(terminal::events))
        .route("/api/sessions/{id}/events", get(events))
        .route("/api/sessions/{id}/history", get(transcript_history::older))
        .route(
            "/api/sessions/{id}/tools/{tool}",
            get(tool_bodies::tool_body),
        )
        .route("/api/sessions/{id}/file", get(file))
        .route("/api/sessions/{id}/workspace", get(git_context::workspace))
        .route("/api/sessions/{id}/worktree", get(worktree_cleanup::status))
        .route("/api/git/config", post(git_settings::repository))
        .route(
            "/api/github/connections",
            get(github::connections).post(github::save_connection),
        )
        .route("/api/github/verify", post(github::verify))
        .route(
            "/api/github/octobot",
            get(github::octobot::list).put(github::octobot::save),
        )
        .route(
            "/api/github/octobot/reconnect",
            post(github::octobot::reconnect),
        )
        .route(
            "/api/github/octobot/key",
            post(github::octobot::store_key).delete(github::octobot::remove_key),
        )
        .route("/api/github/pulls", get(github::pulls))
        .route("/api/github/sessions", get(github::sessions))
        .route(
            "/api/github/polling",
            axum::routing::put(github::save_polling),
        )
        .route(
            "/api/sessions/{id}/github/events",
            get(github_tracking::events),
        )
        .route("/api/sessions/{id}/badges", get(session_badges::list))
        .route(
            "/api/sessions/{id}/github",
            get(session_badges::context).post(github::save_binding),
        )
        .route(
            "/api/sessions/{id}/worktree/hooks/retry",
            post(git_settings::retry),
        )
        .route(
            "/api/sessions/{id}/worktree/remove",
            post(worktree_cleanup::remove),
        )
        .route("/api/sessions/{id}/diff", get(diff::view))
        .route("/api/markdown", post(markdown))
        .route("/api/markdown/batch", post(markdown_batch))
        .route("/api/sessions/{id}/user-format", post(format_user))
        .route("/{name}", get(hosting::asset));
    #[cfg(feature = "model-viewer")]
    let router = router.route("/model-viewer-assets/{*name}", get(model_viewer::asset));
    let router = router
        .layer(DefaultBodyLimit::max(128 * 1024))
        // Transcript pages, tool bodies and web assets over slow links. WebSocket
        // upgrades have no body and pass through; session events gzip themselves.
        .layer(tower_http::compression::CompressionLayer::new())
        .layer(middleware::from_fn_with_state(app.clone(), guard))
        .with_state(app.clone());
    let scheme = if tls.is_some() { "https" } else { "http" };
    println!("Agentworks listening on {bind}:{port}");
    println!("Local URL: {scheme}://127.0.0.1:{port}");
    if tls.as_ref().is_some_and(tls::Config::requires_client_cert) {
        println!("TLS client certificates required.");
    }
    if let Some(sign_in) = app.web_auth.describe() {
        println!("{sign_in}.");
    }
    println!(
        "Persistent sessions: {}. Ctrl-C to stop.",
        db_path.display()
    );
    // The listener is bound, so connections queue until serve() accepts them.
    service_restart::ready(&app);
    let listener = tls::Listener::new(listener, acceptor)?;
    axum::serve(
        listener,
        router.into_make_service_with_connect_info::<tls::ClientAddr>(),
    )
    .with_graceful_shutdown(async move {
            #[cfg(unix)]
            {
                let mut terminate=tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate()).expect("register SIGTERM handler");
                tokio::select!{_ = tokio::signal::ctrl_c()=>{}, _ = terminate.recv()=>{}}
            }
            #[cfg(not(unix))]
            let _ = tokio::signal::ctrl_c().await;
            scheduler.abort();
            terminal::shutdown().await;
            let _ = scheduler.await;
            input_scheduler.abort();
            let _ = input_scheduler.await;
            inbox_scheduler.abort();
            let _=inbox_scheduler.await;
            service_restart::begin_shutdown(&app);
            let _run=app.run_lock.lock().await;
            let sessions=app.sessions.lock().unwrap().values().cloned().collect::<Vec<_>>();
            futures::future::join_all(sessions.iter().map(|s| lifecycle::stop_worker(s))).await;
            app.hosts.stop_all();
            for s in &sessions {
                if s.data.lock().unwrap().turn_active {s.emit("interrupted",json!({"message":"Server stopped during a turn; it was not automatically retried."}));}
                s.clear_approvals();
                s.status("suspended");
            }
        })
        .await?;
    Ok(())
}

async fn guard(
    State(app): State<App>,
    headers: HeaderMap,
    req: axum::extract::Request,
    next: Next,
) -> Response {
    let host = headers
        .get(header::HOST)
        .and_then(|v| v.to_str().ok())
        .unwrap_or("");
    let direct_host = allowed_host(host, app.bind, app.port, app.web_auth.secure);
    let peer = req
        .extensions()
        .get::<axum::extract::ConnectInfo<tls::ClientAddr>>()
        .map(|info| info.0.0.ip());
    // Forwarded headers count only from a trusted proxy (any peer when none is configured).
    let proxied = app.web_auth.proxies.trusts(peer);
    let forwarded_origin = proxied
        .then(|| browser_origin::forwarded_origin(&headers))
        .flatten();
    let ws = req.uri().path().ends_with("/events");
    let origin = headers
        .get(header::ORIGIN)
        .and_then(|v| v.to_str().ok())
        .unwrap_or("");
    if ws {
        tracing::debug!(
            "WebSocket request path={:?} host={:?} origin={:?} x_forwarded_proto={:?} x_forwarded_host={:?} direct_host={} forwarded_origin={:?}",
            req.uri().path(),
            log_header(&headers, header::HOST),
            log_header(&headers, header::ORIGIN),
            log_header(&headers, "x-forwarded-proto"),
            log_header(&headers, "x-forwarded-host"),
            direct_host,
            forwarded_origin
        );
    }
    if !direct_host && forwarded_origin.is_none() {
        if ws {
            tracing::info!("WebSocket rejected reason=unrecognized_host");
        }
        return (StatusCode::FORBIDDEN, "Unrecognized host").into_response();
    }
    let write = !matches!(req.method().as_str(), "GET" | "HEAD");
    if write || ws {
        let scheme = if app.web_auth.secure { "https" } else { "http" };
        if !(direct_host && origin == format!("{scheme}://{host}"))
            && !(proxied && browser_origin::origin_matches_forwarded(&headers, origin))
        {
            if ws {
                tracing::info!(
                    "WebSocket rejected reason=origin_mismatch path={:?}",
                    req.uri().path()
                );
            }
            return (StatusCode::FORBIDDEN, "Same-origin requests required").into_response();
        }
    }
    if ws {
        tracing::debug!("WebSocket guard passed path={:?}", req.uri().path());
    }
    let mermaid_frame = req.uri().path() == "/mermaid-frame.html";
    let model_frame =
        cfg!(feature = "model-viewer") && req.uri().path() == "/model-viewer-frame.html";
    let denied = app
        .web_auth
        .deny(req.method(), req.uri().path(), req.headers(), peer);
    let mut response = match denied {
        Some(denied) => denied,
        None => next.run(req).await,
    };
    let h = response.headers_mut();
    h.insert(header::CACHE_CONTROL, "no-store".parse().unwrap());
    h.insert(header::X_CONTENT_TYPE_OPTIONS, "nosniff".parse().unwrap());
    h.insert(header::REFERRER_POLICY, "no-referrer".parse().unwrap());
    // xterm emits scoped style sheets and per-cell true-color style attributes.
    // Script execution remains restricted to bundled same-origin modules.
    // CAD importers use Emscripten bindings that generate JavaScript functions.
    // Allow evaluation only in the dedicated model frame, not in the app.
    let csp = if h
        .get(header::CONTENT_TYPE)
        .is_some_and(|value| value == "image/svg+xml")
    {
        // SVG files may also be navigated to directly. Isolate active content
        // from the application origin while allowing styles and embedded images.
        "sandbox; default-src 'none'; style-src 'unsafe-inline'; img-src data:; base-uri 'none'; form-action 'none'; frame-ancestors 'none'"
    } else if model_frame {
        "default-src 'none'; script-src 'self' 'unsafe-eval'; style-src 'unsafe-inline'; connect-src 'self' blob:; img-src 'self' blob: data:; worker-src 'self' blob:; object-src 'none'; base-uri 'none'; frame-ancestors 'self'; form-action 'none'"
    } else if mermaid_frame {
        "default-src 'none'; script-src 'self'; style-src 'unsafe-inline'; connect-src 'none'; img-src 'none'; font-src 'none'; object-src 'none'; frame-src 'none'; base-uri 'none'; frame-ancestors 'self'; form-action 'none'"
    } else {
        "default-src 'self'; script-src 'self'; style-src 'self' 'unsafe-inline'; img-src 'self' data:; connect-src 'self'; object-src 'none'; frame-src 'self'; base-uri 'none'; frame-ancestors 'none'; form-action 'self'"
    };
    h.insert(header::CONTENT_SECURITY_POLICY, csp.parse().unwrap());
    response
}

fn log_header(headers: &HeaderMap, name: impl axum::http::header::AsHeaderName) -> String {
    headers
        .get(name)
        .and_then(|value| value.to_str().ok())
        .map(|value| value.chars().take(256).collect())
        .unwrap_or_else(|| "<missing>".into())
}

fn allowed_host(host: &str, bind: IpAddr, port: u16, secure: bool) -> bool {
    let Ok(authority) = host.parse::<axum::http::uri::Authority>() else {
        return false;
    };
    if authority.host().contains('@') {
        return false;
    }
    let loopback = authority.host() == "localhost"
        || authority
            .host()
            .trim_matches(['[', ']'])
            .parse::<IpAddr>()
            .is_ok_and(|ip| ip.is_loopback());
    // An SSH tunnel's browser-facing port can differ from the listening port.
    // The write/WebSocket guard still enforces exact Origin/Host agreement.
    let default_port = if secure { 443 } else { 80 };
    if !loopback && authority.port_u16().unwrap_or(default_port) != port {
        return false;
    }
    if !bind.is_loopback() {
        return true;
    }
    authority.host() == "localhost"
        || authority
            .host()
            .trim_matches(['[', ']'])
            .parse::<IpAddr>()
            .is_ok_and(|ip| ip == bind)
}
async fn status(State(app): State<App>) -> Json<Value> {
    let defaults = app.catalog.lock().unwrap().data.settings.clone();
    let auth = if use_api_key() { "api_key" } else { "existing" };
    // Legacy `claude`/`codex` session IDs stay valid but are never offered for new sessions.
    let mut status = json!({"roots":effective_roots(&app),"defaultModels":defaults.default_models,"defaultModelProvider":defaults.default_model_provider,"defaultCommunicationRole":defaults.default_communication_role.unwrap_or_default(),"sessionRouting":defaults.session_routing.unwrap_or_default(),"providers":[
        {"id":"demo","name":"Demo agent","installed":true,"keyPresent":true},
        {"id":"claude-rust","name":"Claude","installed":installed("claude-rust"),"keyPresent":key_present("claude-rust"),"authMode":auth},
        {"id":"codex-rust","name":"Codex","installed":installed("codex-rust"),"keyPresent":key_present("codex-rust"),"authMode":auth},
        {"id":"goose","name":"Goose · embedded","installed":true,"keyPresent":true,"authMode":"configured"},
        {"id":"harness","name":"Agentworks harness (experimental)","installed":true,"keyPresent":true,"authMode":"configured"},
        {"id":"antigravity","name":"Antigravity","installed":installed("antigravity"),"keyPresent":true,"authMode":"existing"},
        {"id":"opencode","name":"OpenCode","installed":installed("opencode"),"keyPresent":true},
        {"id":"hermes","name":"Hermes · System","installed":installed("hermes"),"keyPresent":true,"authMode":"configured"},
        {"id":"hermes-managed","name":"Hermes · Managed","installed":installed("hermes-managed"),"keyPresent":true,"authMode":"configured"}
    ]});
    status["features"] = json!({"modelViewer": cfg!(feature = "model-viewer")});
    status["build"] = json!(agentworks_runtime::remote::BUILD);
    let hidden = defaults.hidden_providers.unwrap_or_default();
    let shown = defaults.shown_providers.unwrap_or_default();
    for p in status["providers"].as_array_mut().unwrap() {
        let id = p["id"].as_str().unwrap_or_default().to_string();
        p["roles"] = json!(roles::supported(&id));
        p["hidden"] = json!(agentworks_runtime::provider::hidden(&id, &hidden, &shown));
        p["optIn"] = json!(agentworks_runtime::provider::OPT_IN.contains(&id.as_str()));
        p["localOnly"] = json!(agentworks_runtime::provider::local_only(&id));
    }
    Json(status)
}
/// Harnesses that may run at once; suspended, failed and closed sessions don't count.
/// Read before taking the sessions lock, which is never held while locking the catalog.
fn active_limit(app: &App) -> usize {
    app.catalog
        .lock()
        .unwrap()
        .data
        .settings
        .max_active_sessions
        .unwrap_or(catalog::DEFAULT_ACTIVE_SESSIONS) as usize
}
fn effective_roots(app: &App) -> Vec<PathBuf> {
    app.catalog
        .lock()
        .unwrap()
        .data
        .settings
        .roots
        .clone()
        .unwrap_or_else(|| app.roots.as_ref().clone())
}
fn checked_cwd(app: &App, path: &str) -> Result<PathBuf, (StatusCode, String)> {
    let cwd = std::fs::canonicalize(path).map_err(|_| {
        fail(
            StatusCode::BAD_REQUEST,
            "Choose an existing project directory",
        )
    })?;
    // The orchestrator directory is never a working directory for anyone else, even
    // under a root; only the slot creates sessions there, bypassing this check.
    if communication::in_orchestrator_dir(&cwd) {
        return Err(fail(
            StatusCode::FORBIDDEN,
            "That directory belongs to the orchestrator",
        ));
    }
    if !cwd.is_dir() || !effective_roots(app).iter().any(|r| cwd.starts_with(r)) {
        return Err(fail(
            StatusCode::FORBIDDEN,
            "Project must be inside an allowed root directory",
        ));
    }
    Ok(cwd)
}
async fn get_settings(State(app): State<App>) -> Json<Value> {
    let roots = effective_roots(&app);
    let settings = app.catalog.lock().unwrap().data.settings.clone();
    Json(
        json!({"git":settings.git.unwrap_or_default(),"roots":roots,"maxActiveSessions":settings.max_active_sessions.unwrap_or(catalog::DEFAULT_ACTIVE_SESSIONS),"idleSleepMinutes":settings.idle_sleep_minutes.unwrap_or(catalog::DEFAULT_IDLE_SLEEP_MINUTES),"defaultModels":settings.default_models,"defaultModelProvider":settings.default_model_provider,"claudeDefaultPermissionMode":settings.claude_default_permission_mode.unwrap_or_default(),"codexDefaultPermissionMode":settings.codex_default_permission_mode.unwrap_or_default(),"antigravityDefaultPermissionMode":settings.antigravity_default_permission_mode.unwrap_or_default(),"gooseToolLabels":settings.goose_tool_labels.unwrap_or(false),"claudeAcpV2":agentworks_runtime::acp::claude_v2_enabled(),"codexAcpV2":agentworks_runtime::acp::codex_v2_enabled(),"defaultCommunicationRole":settings.default_communication_role.unwrap_or_default(),"hiddenProviders":settings.hidden_providers.unwrap_or_default(),"shownProviders":settings.shown_providers.unwrap_or_default(),"sessionRouting":settings.session_routing.unwrap_or_default(),"sessionMcpServers":settings.session_mcp_servers.unwrap_or_default()}),
    )
}

/// U-02 saved policy; browser capability and permission stay in the browser.
async fn get_notifications(State(app): State<App>) -> Json<Value> {
    let catalog = app.catalog.lock().unwrap();
    Json(json!({
        "settings":catalog.data.settings.notifications,
        "categories":notifications::Event::ALL.iter().map(|e|json!({"id":e,"label":e.label()})).collect::<Vec<_>>(),
        "projects":catalog.data.projects.iter().map(|p|json!({"id":p.id,"name":p.name})).collect::<Vec<_>>(),
    }))
}
async fn notification_inbox(State(app): State<App>) -> Json<Value> {
    Json(json!({"alerts":app.notifications.list()}))
}
#[derive(Deserialize)]
struct DismissNotifications {
    ids: Vec<String>,
    dismissed: bool,
}
async fn dismiss_notifications(
    State(app): State<App>,
    Json(request): Json<DismissNotifications>,
) -> ApiResult {
    if request.ids.len() > 10000 || request.ids.iter().any(|id| id.len() > 128) {
        return Err(fail(
            StatusCode::BAD_REQUEST,
            "Too many notification identifiers",
        ));
    }
    app.notifications
        .dismiss(&request.ids, request.dismissed)
        .map_err(|_| {
            fail(
                StatusCode::INTERNAL_SERVER_ERROR,
                "Could not save notification dismissal",
            )
        })?;
    Ok(Json(json!({"alerts":app.notifications.list()})))
}
async fn notification_inbox_events(State(app): State<App>, ws: WebSocketUpgrade) -> Response {
    let receiver = app.notifications.subscribe_inbox();
    ws.on_upgrade(move |socket| notification_socket(socket, receiver))
}
async fn save_notifications(
    State(app): State<App>,
    Json(settings): Json<notifications::Settings>,
) -> ApiResult {
    settings
        .validate()
        .map_err(|e| fail(StatusCode::BAD_REQUEST, e))?;
    app.catalog
        .lock()
        .unwrap()
        .notifications(settings.clone())
        .map_err(|_| {
            fail(
                StatusCode::INTERNAL_SERVER_ERROR,
                "Could not save notification settings",
            )
        })?;
    Ok(Json(json!({"settings":settings})))
}
async fn save_settings(State(app): State<App>, Json(mut settings): Json<Settings>) -> ApiResult {
    let _workspace = app.workspace_lock.lock().await;
    let roots = settings
        .roots
        .as_ref()
        .filter(|r| !r.is_empty() && r.len() <= 50)
        .ok_or_else(|| {
            fail(
                StatusCode::BAD_REQUEST,
                "Provide between 1 and 50 allowed root directories",
            )
        })?;
    let mut normalized = Vec::new();
    for root in roots {
        let path = std::fs::canonicalize(root).map_err(|_| {
            fail(
                StatusCode::BAD_REQUEST,
                "Every root must be an existing directory",
            )
        })?;
        if !path.is_dir() {
            return Err(fail(
                StatusCode::BAD_REQUEST,
                "Every root must be a directory",
            ));
        }
        if !normalized.contains(&path) {
            normalized.push(path);
        }
    }
    // Refused whether or not the slot is filled: the directory is fixed at startup, so no
    // saved root can ever contain it, and slot create/fork need no lock against this save.
    if let Some(root) = communication::root_over_orchestrator_dir(&normalized) {
        return Err(fail(
            StatusCode::BAD_REQUEST,
            format!(
                "The root {} contains the orchestrator directory; choose a narrower root or set AGENTWORKS_ORCHESTRATOR_DIR elsewhere",
                root.display()
            ),
        ));
    }
    if settings
        .max_active_sessions
        .is_some_and(|n| !(1..=catalog::MAX_ACTIVE_SESSIONS).contains(&n))
    {
        return Err(fail(
            StatusCode::BAD_REQUEST,
            format!(
                "Allow between 1 and {} active sessions",
                catalog::MAX_ACTIVE_SESSIONS
            ),
        ));
    }
    if settings.idle_sleep_minutes.is_some_and(|n| {
        n != 0 && !(catalog::MIN_IDLE_SLEEP_MINUTES..=catalog::MAX_IDLE_SLEEP_MINUTES).contains(&n)
    }) {
        return Err(fail(
            StatusCode::BAD_REQUEST,
            "Sleep idle sessions after 1 hour to 7 days, or never",
        ));
    }
    if let Some(id) = settings.default_model_provider.as_deref() {
        let profiles = agentworks_runtime::model_providers::list_profiles()
            .map_err(|message| fail(StatusCode::BAD_REQUEST, message))?;
        if !profiles.iter().any(|profile| profile.id == id) {
            return Err(fail(
                StatusCode::BAD_REQUEST,
                "Model provider profile not found",
            ));
        }
    }
    for (provider, model) in &settings.default_models {
        if !agentworks_runtime::remote::PROVIDERS.contains(&provider.as_str())
            || model.is_empty()
            || model.len() > 256
        {
            return Err(fail(
                StatusCode::BAD_REQUEST,
                "Invalid provider or model ID",
            ));
        }
        if provider == "opencode" && !agentworks_runtime::provider::is_free_model(model) {
            return Err(fail(
                StatusCode::BAD_REQUEST,
                "OpenCode is restricted to advertised free models",
            ));
        }
    }
    if settings.hidden_providers.as_ref().is_some_and(|hidden| {
        hidden
            .iter()
            .any(|p| !agentworks_runtime::remote::PROVIDERS.contains(&p.as_str()))
    }) {
        return Err(fail(StatusCode::BAD_REQUEST, "Unknown harness"));
    }
    if settings.shown_providers.as_ref().is_some_and(|shown| {
        shown
            .iter()
            .any(|p| !agentworks_runtime::provider::OPT_IN.contains(&p.as_str()))
    }) {
        return Err(fail(StatusCode::BAD_REQUEST, "Unknown opt-in harness"));
    }
    if let Some(routing) = settings.session_routing.as_mut() {
        routing::validate_settings(routing)?;
    }
    settings.roots = Some(normalized);
    persist_settings(&app, |current| {
        // Older settings forms may omit these controls; keep their saved defaults.
        settings.claude_default_permission_mode = settings
            .claude_default_permission_mode
            .or(current.claude_default_permission_mode);
        settings.codex_default_permission_mode = settings
            .codex_default_permission_mode
            .or(current.codex_default_permission_mode);
        settings.antigravity_default_permission_mode = settings
            .antigravity_default_permission_mode
            .or(current.antigravity_default_permission_mode);
        settings.goose_tool_labels = settings.goose_tool_labels.or(current.goose_tool_labels);
        settings.claude_acp_v2 = settings.claude_acp_v2.or(current.claude_acp_v2);
        settings.codex_acp_v2 = settings.codex_acp_v2.or(current.codex_acp_v2);
        settings.default_communication_role = settings
            .default_communication_role
            .or(current.default_communication_role);
        settings.timeouts = settings.timeouts.take().or(current.timeouts.clone());
        settings.max_active_sessions = settings.max_active_sessions.or(current.max_active_sessions);
        settings.idle_sleep_minutes = settings.idle_sleep_minutes.or(current.idle_sleep_minutes);
        settings.notifications = current.notifications.clone();
        // Set from Settings → Secrets, which saves on its own.
        settings.secrets_lock_minutes = current.secrets_lock_minutes;
        settings.mcp_servers = current.mcp_servers.clone();
        settings.session_mcp_servers = settings
            .session_mcp_servers
            .take()
            .or_else(|| current.session_mcp_servers.clone());
        settings.git = settings.git.take().or(current.git.clone());
        settings.hidden_providers = settings
            .hidden_providers
            .take()
            .or(current.hidden_providers.clone());
        settings.shown_providers = settings
            .shown_providers
            .take()
            .or(current.shown_providers.clone());
        settings.session_routing = settings
            .session_routing
            .take()
            .or_else(|| current.session_routing.clone());
        settings
    })?;
    Ok(get_settings(State(app.clone())).await)
}
async fn get_timeouts() -> Json<Value> {
    Json(json!({"default":timeouts::default_policy()}))
}
async fn save_timeouts(State(app): State<App>, Json(policy): Json<timeouts::Policy>) -> ApiResult {
    let _workspace = app.workspace_lock.lock().await;
    persist_settings(&app, |current| catalog::Settings {
        timeouts: Some(policy),
        ..current.clone()
    })?;
    Ok(get_timeouts().await)
}
#[derive(Deserialize)]
struct SessionTimeouts {
    policy: Option<timeouts::Policy>,
}
/// Applies to the next turn launch; a running turn keeps its fixed policy.
async fn save_session_timeouts(
    State(app): State<App>,
    Path(id): Path<String>,
    Json(req): Json<SessionTimeouts>,
) -> ApiResult {
    if let Some(policy) = &req.policy {
        policy
            .validate()
            .map_err(|e| fail(StatusCode::BAD_REQUEST, e))?;
    }
    let _run = app.run_lock.lock().await;
    let s = session(&app, &id)?;
    let effective = {
        let mut data = s.data.lock().unwrap();
        let mut next = data.clone();
        next.timeouts = req.policy;
        // Commit before publishing: a failed save is never acknowledged or applied.
        s.store
            .lock()
            .unwrap()
            .save_state(&s.id, &next)
            .map_err(|_| {
                fail(
                    StatusCode::INSUFFICIENT_STORAGE,
                    "Could not save session timeouts",
                )
            })?;
        *data = next;
        timeouts::effective(data.timeouts.clone())
    };
    let result = json!({"timeouts":s.data.lock().unwrap().timeouts,"effective":effective,"appliesTo":"nextTurn"});
    // Emitting persists session state and shows the change in the transcript.
    s.emit("timeout_settings", result.clone());
    Ok(Json(result))
}
/// Single validated write path: merge, persist, then publish the effective
/// default under the catalog lock so saved and effective policy never diverge.
fn persist_settings(
    app: &App,
    build: impl FnOnce(&Settings) -> Settings,
) -> Result<(), (StatusCode, String)> {
    let mut catalog = app.catalog.lock().unwrap();
    let next = build(&catalog.data.settings);
    if let Some(policy) = &next.timeouts {
        policy
            .validate()
            .map_err(|e| fail(StatusCode::BAD_REQUEST, e))?;
    }
    if let Some(git) = &next.git {
        git.validate()
            .map_err(|e| fail(StatusCode::BAD_REQUEST, e))?;
    }
    if let Some(servers) = &next.session_mcp_servers {
        mcp::validate_session_servers(servers).map_err(|e| fail(StatusCode::BAD_REQUEST, e))?;
    }
    let policy = next.timeouts.clone().unwrap_or_default();
    let goose_tool_labels = next.goose_tool_labels.unwrap_or(false);
    let claude_acp_v2 = next
        .claude_acp_v2
        .unwrap_or_else(agentworks_runtime::acp::claude_v2_enabled);
    let codex_acp_v2 = next
        .codex_acp_v2
        .unwrap_or_else(agentworks_runtime::acp::codex_v2_enabled);
    let session_servers = next.session_mcp_servers.clone().unwrap_or_default();
    catalog
        .settings(next)
        .map_err(|_| fail(StatusCode::INTERNAL_SERVER_ERROR, "Could not save settings"))?;
    timeouts::set_default(policy);
    session_runtime::set_goose_tool_labels(goose_tool_labels);
    agentworks_runtime::acp::set_claude_v2(claude_acp_v2);
    agentworks_runtime::acp::set_codex_v2(codex_acp_v2);
    mcp::set_session_servers(session_servers);
    Ok(())
}
#[derive(Deserialize)]
struct ModelDiscovery {
    provider: String,
    #[serde(default, rename = "modelProvider")]
    model_provider: Option<String>,
    cwd: String,
    #[serde(default, rename = "hostId")]
    host_id: Option<String>,
}
async fn discover_models(State(app): State<App>, Json(req): Json<ModelDiscovery>) -> ApiResult {
    let _workspace = app.workspace_lock.lock().await;
    service_restart::allow_start(&app)?;
    let remote = req.host_id.as_deref().filter(|h| *h != "local");
    if !agentworks_runtime::remote::PROVIDERS.contains(&req.provider.as_str())
        || (remote.is_none() && !installed(&req.provider))
    {
        return Err(fail(
            StatusCode::BAD_REQUEST,
            "Provider is unknown or not installed",
        ));
    }
    if remote.is_none() && use_api_key() && !key_present(&req.provider) {
        return Err(fail(StatusCode::CONFLICT, "Provider API key is missing"));
    }
    let cwd = if let Some(host) = remote {
        let create = Create {
            provider: req.provider.clone(),
            cwd: req.cwd.clone(),
            ..Default::default()
        };
        hosts::session_directory(&app, host, &create).await?
    } else {
        checked_cwd(&app, &req.cwd)?
    };
    let _permit = app.discovery.clone().try_acquire_owned().map_err(|_| {
        fail(
            StatusCode::TOO_MANY_REQUESTS,
            "Model discovery is busy; try again shortly",
        )
    })?;
    let link = remote
        .map(|h| {
            app.hosts.live(h).ok_or_else(|| {
                fail(
                    StatusCode::CONFLICT,
                    "Host disconnected during model discovery",
                )
            })
        })
        .transpose()?;
    model_providers::selected(
        &app,
        remote.unwrap_or("local"),
        &req.provider,
        req.model_provider.as_deref(),
    )
    .await?;
    if let Some(id) = req
        .model_provider
        .as_deref()
        .filter(|id| model_providers::is_endpoint_profile(id))
    {
        let models =
            model_providers::endpoint_models(id, remote.unwrap_or("local"), link.as_deref())
                .await
                .map_err(|error| fail(StatusCode::BAD_GATEWAY, error))?;
        let models = if req.provider == "opencode" {
            model_providers::as_opencode_models(models)
        } else {
            models
        };
        model_catalog::record(remote.unwrap_or("local"), &req.provider, Some(id), &models);
        return Ok(Json(models));
    }
    let models = session_runtime::discover_on(
        &req.provider,
        cwd,
        link,
        req.model_provider.as_deref(),
        remote.unwrap_or("local"),
    )
    .await
    .map_err(|e| {
        fail(
            StatusCode::BAD_GATEWAY,
            hosts::diagnostic(
                &app,
                remote.unwrap_or("local"),
                &req.provider,
                &e.to_string(),
            ),
        )
    })?;
    model_catalog::record(
        remote.unwrap_or("local"),
        &req.provider,
        req.model_provider.as_deref(),
        &models,
    );
    Ok(Json(models))
}
/// Last known model list per host, harness and model provider; never starts a harness.
async fn cached_models() -> Json<Value> {
    Json(json!({"entries": model_catalog::entries()}))
}
#[derive(Deserialize)]
struct ExternalList {
    #[serde(default, rename = "hostId")]
    host_id: Option<String>,
    #[serde(default, rename = "hostProfile")]
    host_profile: bool,
    provider: String,
    cwd: Option<String>,
    cursor: Option<String>,
}
async fn list_external_sessions(
    State(app): State<App>,
    Json(req): Json<ExternalList>,
) -> ApiResult {
    let host = req.host_id.as_deref().unwrap_or("local");
    let remote = host != "local";
    if !agentworks_runtime::remote::PROVIDERS.contains(&req.provider.as_str())
        || (!remote && !installed(&req.provider))
    {
        return Err(fail(
            StatusCode::BAD_REQUEST,
            "Provider is unknown or not installed",
        ));
    }
    if !remote && use_api_key() && !key_present(&req.provider) {
        return Err(fail(StatusCode::CONFLICT, "Provider API key is missing"));
    }
    if req.cursor.as_ref().is_some_and(|c| c.len() > 4096) {
        return Err(fail(StatusCode::BAD_REQUEST, "Invalid page cursor"));
    }
    let cwd = match req.cwd.filter(|s| !s.trim().is_empty()) {
        Some(path) => Some(hosts::directory_on(&app, host, &req.provider, &path).await?),
        None => None,
    };
    let _permit = app.discovery.clone().try_acquire_owned().map_err(|_| {
        fail(
            StatusCode::TOO_MANY_REQUESTS,
            "Harness discovery is busy; try again shortly",
        )
    })?;
    let mut response =
        hosts::list_sessions(&app, host, &req.provider, cwd, req.cursor, req.host_profile).await?;
    let mut visible = Vec::new();
    let sessions: Vec<_> = app.sessions.lock().unwrap().values().cloned().collect();
    for item in response["sessions"].as_array().into_iter().flatten() {
        let Some(path) = item["cwd"].as_str() else {
            continue;
        };
        let Ok(path) = hosts::directory_on(&app, host, &req.provider, path).await else {
            continue;
        };
        let mut item = item.clone();
        item["cwd"] = json!(path);
        if let Some(existing) = sessions.iter().find(|s| {
            if cli_provider(&s.provider) != cli_provider(&req.provider) || s.host_id != host {
                return false;
            }
            let data = s.data.lock().unwrap();
            data.opencode_host == (req.provider == "opencode" && req.host_profile)
                && data.provider_session_id.as_deref() == item["sessionId"].as_str()
        }) {
            item["agentworksId"] = json!(existing.id);
            item["archived"] = existing.meta()["archived"].clone();
            item["title"] = json!(existing.display_title());
        }
        visible.push(item);
    }
    response["sessions"] = json!(visible);
    Ok(Json(response))
}
#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct ImportSession {
    host_id: Option<String>,
    #[serde(default)]
    host_profile: bool,
    provider: String,
    provider_session_id: String,
    cwd: String,
    title: Option<String>,
    project_id: Option<String>,
}
async fn import_session(State(app): State<App>, Json(req): Json<ImportSession>) -> ApiResult {
    if req.provider_session_id.is_empty()
        || req.provider_session_id.len() > 256
        || req.provider_session_id.chars().any(char::is_control)
    {
        return Err(fail(StatusCode::BAD_REQUEST, "Invalid harness session ID"));
    }
    create_session(
        State(app),
        Json(Create {
            resume_policy: None,
            inherited_resume: None,
            workspace: None,
            request_id: None,
            agent_access: None,
            role: None,
            inherited_role: None,
            provider: req.provider.clone(),
            cwd: req.cwd,
            title: req.title,
            model: Some(String::new()),
            model_provider: None,
            project_id: req.project_id,
            host_id: req.host_id,
            external_id: Some(req.provider_session_id),
            external_host: req.provider == "opencode" && req.host_profile,
            automation: None,
            queued_prompt: None,
            control_origin: None,
            fork: None,
            ..Default::default()
        }),
    )
    .await
}
async fn get_catalog(State(app): State<App>) -> Json<Value> {
    // Resolved before the catalog guard; it reads sessions and grants.
    let orchestrator = communication::orchestrator(&app).map(|s| s.id.clone());
    let catalog = app.catalog.lock().unwrap();
    let mut hosts = vec![json!({"id":"local","name":"Local","status":"connected","kind":"local"})];
    hosts.extend(
        catalog
            .data
            .hosts
            .iter()
            .map(|h| hosts::view(&app.hosts, h)),
    );
    Json(json!({
        "hosts": hosts,
        "projects": catalog.data.projects,
        "locations": catalog.data.locations,
        "orchestratorId": orchestrator,
    }))
}
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ProjectName {
    name: String,
    slug: Option<String>,
    #[serde(default, rename = "tasksEnabled")]
    tasks_enabled: Option<bool>,
    #[serde(
        default,
        rename = "defaultCommunicationRole",
        deserialize_with = "communication::role_patch"
    )]
    default_communication_role: Option<Option<communication::Role>>,
    #[serde(
        default,
        rename = "sessionRouting",
        deserialize_with = "routing::project_patch"
    )]
    session_routing: Option<Option<routing::ProjectSettings>>,
    /// Project directories by host id. A host left out keeps its directory;
    /// `null` clears that host's directory.
    #[serde(default, rename = "defaultLocations")]
    default_locations: BTreeMap<String, Option<String>>,
    /// Complete ordered folder list. An empty list explicitly clears it.
    directories: Option<Vec<ProjectDirectory>>,
}
#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct ProjectDirectory {
    host_id: String,
    path: String,
}
async fn requested_project_locations(
    app: &App,
    req: &ProjectName,
) -> Result<Vec<(String, Option<PathBuf>)>, (StatusCode, String)> {
    let Some(directories) = &req.directories else {
        return project_locations(app, &req.default_locations).await;
    };
    if !req.default_locations.is_empty() {
        return Err(fail(
            StatusCode::BAD_REQUEST,
            "Use directories or defaultLocations, not both",
        ));
    }
    let mut checked = Vec::new();
    for directory in directories {
        if directory.path.trim().is_empty() {
            return Err(fail(
                StatusCode::BAD_REQUEST,
                "Choose a folder for every project directory",
            ));
        }
        checked.extend(
            project_locations(
                app,
                &BTreeMap::from([(directory.host_id.clone(), Some(directory.path.clone()))]),
            )
            .await?,
        );
    }
    Ok(checked)
}
/// Validates each requested project directory on its host before anything is
/// saved. `None` clears that host's directory.
async fn project_locations(
    app: &App,
    locations: &BTreeMap<String, Option<String>>,
) -> Result<Vec<(String, Option<PathBuf>)>, (StatusCode, String)> {
    let mut checked = Vec::with_capacity(locations.len());
    for (host, path) in locations {
        let Some(path) = path else {
            checked.push((host.clone(), None));
            continue;
        };
        let path = if host == "local" {
            checked_cwd(app, path)?
        } else {
            tokio::time::timeout(
                std::time::Duration::from_secs(12),
                hosts::remote_directory(app, host, path),
            )
            .await
            .map_err(|_| {
                fail(
                    StatusCode::REQUEST_TIMEOUT,
                    "Remote directory validation timed out",
                )
            })??
        };
        checked.push((host.clone(), Some(path)));
    }
    Ok(checked)
}
fn save_project(
    app: &App,
    id: Option<&str>,
    mut req: ProjectName,
    locations: Vec<(String, Option<PathBuf>)>,
) -> ApiResult {
    if let Some(Some(sr)) = req.session_routing.as_mut() {
        routing::validate_project_settings(sr)?;
    }
    let mut catalog = app.catalog.lock().unwrap();
    let mut project = catalog
        .project_with_options(
            id,
            &req.name,
            req.default_communication_role,
            req.slug.as_deref(),
            req.tasks_enabled,
        )
        .map_err(|e| fail(StatusCode::BAD_REQUEST, e))?;
    if let Some(sr) = req.session_routing {
        project = catalog
            .set_project_session_routing(&project.id, sr)
            .map_err(|e| fail(StatusCode::INTERNAL_SERVER_ERROR, e))?;
    }
    let mut directory_ids = Vec::new();
    for (host, path) in locations {
        let location = match path {
            Some(path) => Some(catalog.location_on(&host, &path).map_err(|_| {
                fail(
                    StatusCode::INTERNAL_SERVER_ERROR,
                    "Could not save project directory",
                )
            })?),
            None => None,
        };
        if req.directories.is_some() {
            if let Some(location) = location {
                directory_ids.push(location.id);
            }
        } else {
            project = catalog
                .set_default_location(&project.id, &host, location.as_ref().map(|l| l.id.as_str()))
                .map_err(|e| fail(StatusCode::INTERNAL_SERVER_ERROR, e))?;
        }
    }
    if req.directories.is_some() {
        project = catalog
            .set_directories(&project.id, directory_ids)
            .map_err(|e| fail(StatusCode::INTERNAL_SERVER_ERROR, e))?;
    }
    Ok(Json(json!(project)))
}
async fn create_project(State(app): State<App>, Json(req): Json<ProjectName>) -> ApiResult {
    let locations = requested_project_locations(&app, &req).await?;
    let _gate = app.communication_lock.lock().await;
    save_project(&app, None, req, locations)
}
async fn rename_project(
    State(app): State<App>,
    Path(id): Path<String>,
    Json(req): Json<ProjectName>,
) -> ApiResult {
    let locations = requested_project_locations(&app, &req).await?;
    let _gate = app.communication_lock.lock().await;
    save_project(&app, Some(&id), req, locations)
}
/// What happens to a project's sessions when the project is archived or deleted.
/// The default applies the same operation; `ungroup` moves them to Ungrouped instead.
#[derive(Clone, Copy, Default, PartialEq, Deserialize)]
#[serde(rename_all = "lowercase")]
enum ProjectSessions {
    #[default]
    Cascade,
    Ungroup,
}
#[derive(Default, Deserialize)]
struct ProjectRemoval {
    #[serde(default)]
    sessions: ProjectSessions,
}
fn project_sessions(app: &App, id: &str) -> Vec<Arc<Session>> {
    app.sessions
        .lock()
        .unwrap()
        .values()
        .filter(|s| s.data.lock().unwrap().project_id.as_deref() == Some(id))
        .cloned()
        .collect()
}
/// Callers hold the communication and run locks.
fn ungroup_sessions(
    app: &App,
    sessions: &[Arc<Session>],
    reason: &str,
) -> Result<(), (StatusCode, String)> {
    for s in sessions {
        s.data.lock().unwrap().project_id = None;
        inbox_delivery::drop_from_sender(app, s, reason)?;
        s.emit("session_updated", json!({"projectId":null}));
    }
    Ok(())
}
async fn delete_project(
    State(app): State<App>,
    Path(id): Path<String>,
    Query(req): Query<ProjectRemoval>,
) -> ApiResult {
    let _gate = app.communication_lock.lock().await;
    let _run = app.run_lock.lock().await;
    let _workspace = app.workspace_lock.lock().await;
    if !app.catalog.lock().unwrap().contains(&id) {
        return Err(fail(StatusCode::BAD_REQUEST, "Project not found"));
    }
    app.store
        .lock()
        .unwrap()
        .detach_automation_project(&id)
        .map_err(|_| {
            fail(
                StatusCode::INTERNAL_SERVER_ERROR,
                "Could not update automation projects",
            )
        })?;
    let affected = project_sessions(&app, &id);
    if req.sessions == ProjectSessions::Cascade {
        // Delete sessions before the project so a failure leaves a retryable project.
        for s in &affected {
            inbox_delivery::drop_from_sender(&app, s, "Project deletion requested")?;
            let _ = lifecycle::suspend_locked(s).await?;
            git_settings::exit_locked(&app, s, "delete").await?;
            delete_session_locked(&app, s).await?;
        }
    }
    app.catalog
        .lock()
        .unwrap()
        .remove(&id)
        .map_err(|e| fail(StatusCode::BAD_REQUEST, e))?;
    // Controllers are scoped to exactly one project and do not outlive it.
    app.store.lock().unwrap().revoke_project_controllers(&id)?;
    if req.sessions == ProjectSessions::Ungroup {
        ungroup_sessions(&app, &affected, "Project deleted")?;
    }
    Ok(Json(json!({"ok":true})))
}
#[derive(Deserialize)]
struct ProjectArchive {
    archived: bool,
    #[serde(default)]
    sessions: ProjectSessions,
}
/// Archiving cascades to sessions (or ungroups them); unarchiving restores the
/// project and the sessions still inside it. Archiving stops terminals.
async fn archive_project(
    State(app): State<App>,
    Path(id): Path<String>,
    Json(req): Json<ProjectArchive>,
) -> ApiResult {
    let _gate = app.communication_lock.lock().await;
    let _run = app.run_lock.lock().await;
    if !app.catalog.lock().unwrap().contains(&id) {
        return Err(fail(StatusCode::BAD_REQUEST, "Project not found"));
    }
    let affected = project_sessions(&app, &id);
    // Refuse before the first session changes, so a project never ends up half archived.
    if req.archived && req.sessions == ProjectSessions::Cascade {
        for s in &affected {
            if !s.data.lock().unwrap().lifecycle.archived {
                lifecycle::between_turns(s)?;
            }
        }
    }
    if req.archived && req.sessions == ProjectSessions::Ungroup {
        ungroup_sessions(&app, &affected, "Project archived")?;
    } else {
        for s in &affected {
            let (was_archived, hooks) = {
                let data = s.data.lock().unwrap();
                (
                    data.lifecycle.archived,
                    data.worktree.as_ref().is_some_and(|o| o.hooks.is_some()),
                )
            };
            if req.archived && !was_archived {
                git_settings::exit(&app, s, "archive", &[]).await?;
            }
            if !req.archived && was_archived && hooks {
                worktree_cleanup::restore(&app, s).await?;
            }
            let _ = lifecycle::apply(&app, s, None, Some(req.archived)).await?;
        }
    }
    let project = app
        .catalog
        .lock()
        .unwrap()
        .set_archived(&id, req.archived)
        .map_err(|e| fail(StatusCode::INTERNAL_SERVER_ERROR, e))?;
    Ok(Json(json!(project)))
}
#[derive(Deserialize)]
struct ProjectChoice {
    #[serde(rename = "projectId")]
    project_id: Option<String>,
}
async fn assign_project(
    State(app): State<App>,
    Path(id): Path<String>,
    Json(req): Json<ProjectChoice>,
) -> ApiResult {
    let _gate = app.communication_lock.lock().await;
    let _run = app.run_lock.lock().await;
    let s = session(&app, &id)?;
    let partner = s
        .data
        .lock()
        .unwrap()
        .pair
        .as_ref()
        .and_then(|p| session(&app, &p.partner_id).ok());
    let mut catalog = app.catalog.lock().unwrap();
    if req.project_id.is_some() && catalog.data.orchestrator.as_deref() == Some(&s.id) {
        return Err(fail(
            StatusCode::CONFLICT,
            "The orchestrator cannot join a project; clear its slot first",
        ));
    }
    if req
        .project_id
        .as_deref()
        .is_some_and(|id| !catalog.contains(id))
    {
        return Err(fail(StatusCode::BAD_REQUEST, "Project not found"));
    }
    if let Some(project) = req.project_id.as_deref() {
        catalog
            .attach_location(project, &s.location_id())
            .map_err(|_| {
                fail(
                    StatusCode::INTERNAL_SERVER_ERROR,
                    "Could not save project directory",
                )
            })?;
        if let Some(partner) = partner.as_ref() {
            catalog
                .attach_location(project, &partner.location_id())
                .map_err(|_| {
                    fail(
                        StatusCode::INTERNAL_SERVER_ERROR,
                        "Could not save project directory",
                    )
                })?;
        }
    }
    drop(catalog);
    inbox_delivery::drop_from_sender(&app, &s, "Sender moved to another project")?;
    if let Some(partner) = partner.as_ref() {
        inbox_delivery::drop_from_sender(&app, partner, "Sender moved to another project")?;
    }
    s.data.lock().unwrap().project_id = req.project_id.clone();
    s.emit("session_updated", json!({"projectId":req.project_id}));
    if let Some(partner) = partner.as_ref() {
        partner.data.lock().unwrap().project_id = req.project_id.clone();
        partner.emit("session_updated", json!({"projectId":req.project_id}));
    }
    Ok(Json(s.meta()))
}
async fn list_sessions(
    State(app): State<App>,
    Query(query): Query<lifecycle::Filter>,
) -> Json<Value> {
    let mut list: Vec<_> = app
        .sessions
        .lock()
        .unwrap()
        .values()
        .map(|s| s.meta())
        .filter(|s| query.includes(s["archived"].as_bool().unwrap_or(false)))
        .collect();
    list.sort_by_key(|s| std::cmp::Reverse(s["created"].as_u64().unwrap_or(0)));
    Json(json!(list))
}
async fn activity(State(app): State<App>) -> Json<Value> {
    // The async preparation guard releases on success, failure and cancellation.
    // It also covers brief policy/root edits, conservatively reporting those as busy.
    let workspace_preparing = app.workspace_lock.try_lock().is_err() || worktrees::populating();
    let sessions: Vec<_> = app
        .sessions
        .lock()
        .unwrap()
        .values()
        .map(|s| {
            // Match snapshot's lock order so approval and turn state are read together.
            let approvals = s.approvals.lock().unwrap();
            let data = s.data.lock().unwrap();
            let busy = data.turn_active
                || !approvals.is_empty()
                || matches!(
                    data.status.as_str(),
                    "starting" | "resuming" | "configuring" | "cancelling"
                );
            json!({"id":s.id,"title":data.lifecycle.title.as_deref().unwrap_or(&s.title),"provider":s.provider,"status":data.status,
            "turnRunning":data.turn_active,"pendingApprovals":approvals.len(),"canClose":!busy,"continuation":data.continuation})
        })
        .collect();
    let busy: Vec<_> = sessions
        .iter()
        .filter(|s| s["canClose"] == false)
        .cloned()
        .collect();
    let scheduled: Vec<_> = sessions
        .iter()
        .filter(|s| s["continuation"]["dueAt"].is_number())
        .cloned()
        .collect();
    let unfinished: Vec<_> = sessions
        .iter()
        .filter(|s| s["continuation"]["limited"] == true)
        .cloned()
        .collect();
    let active = sessions.iter().filter(|s| s["turnRunning"] == true).count();
    let approvals: u64 = sessions
        .iter()
        .filter_map(|s| s["pendingApprovals"].as_u64())
        .sum();
    Json(
        json!({"safeToClose":busy.is_empty() && !workspace_preparing,"workspacePreparing":workspace_preparing,"activeTurns":active,"pendingApprovals":approvals,
        "busySessions":busy,"scheduledContinuations":scheduled,"unfinishedLimitedSessions":unfinished,"sessions":sessions}),
    )
}
#[derive(Deserialize)]
struct SessionQuery {
    /// `meta`: session metadata only, e.g. to check that a session still exists.
    view: Option<String>,
}
async fn get_session(
    State(app): State<App>,
    Path(id): Path<String>,
    Query(query): Query<SessionQuery>,
) -> ApiResult {
    let s = session(&app, &id)?;
    Ok(Json(match query.view.as_deref() {
        Some("meta") => s.meta(),
        _ => s.snapshot(),
    }))
}

/// L-08: creation options default to the parent's; a stable requestId is required.
/// The endpoint can
/// also be used directly. The child is always a new session under normal project
/// policy; conversation forking and worktree creation stay separate choices.
#[derive(Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct Fork {
    boundary_seq: Option<u64>,
    context: Option<String>,
    summary: Option<String>,
    title: Option<String>,
    provider: Option<String>,
    model: Option<String>,
    #[serde(default, rename = "modelProvider", deserialize_with = "profile_choice")]
    model_provider: Option<Option<String>>,
    #[serde(rename = "projectId")]
    project_id: Option<String>,
    #[serde(rename = "hostId")]
    host_id: Option<String>,
    cwd: Option<String>,
    workspace: Option<worktrees::Workspace>,
    #[serde(rename = "agentAccess")]
    agent_access: Option<communication::Access>,
    #[serde(rename = "requestId")]
    request_id: Option<String>,
    #[serde(rename = "resumePolicy")]
    resume_policy: Option<limit_resume::PolicyInput>,
}

fn profile_choice<'de, D: serde::Deserializer<'de>>(
    deserializer: D,
) -> Result<Option<Option<String>>, D::Error> {
    Option::<String>::deserialize(deserializer).map(Some)
}

async fn fork_session(
    State(app): State<App>,
    Path(id): Path<String>,
    Json(req): Json<Fork>,
) -> ApiResult {
    communication::not_slotted(&app, &*session(&app, &id)?, "Forking")?;
    fork_session_inner(&app, &id, req, false).await
}
/// `orchestrator_slot` is set only by the orchestrator slot's own fork.
async fn fork_session_inner(app: &App, id: &str, req: Fork, orchestrator_slot: bool) -> ApiResult {
    let _run = app.run_lock.lock().await;
    fork_session_locked(app, id, req, orchestrator_slot).await
}
/// The caller holds `run_lock`.
async fn fork_session_locked(app: &App, id: &str, req: Fork, orchestrator_slot: bool) -> ApiResult {
    let app = app.clone();
    let id = id.to_owned();
    service_restart::allow_start(&app)?;
    limit_resume::new_policy(req.resume_policy.clone())?;
    // Read-only: the parent's transcript is snapshotted without sending anything, so
    // a running turn is never interrupted and pending work is never copied.
    let _workspace = app.workspace_lock.lock().await;
    let request_id = req
        .request_id
        .as_deref()
        .filter(|id| !id.is_empty() && id.len() <= 100 && !id.chars().any(char::is_control))
        .ok_or_else(|| {
            fail(
                StatusCode::BAD_REQUEST,
                "Fork creation requires a stable requestId",
            )
        })?;
    let key = format!("fork:{id}:{request_id}");
    let payload = serde_json::to_string(&req).unwrap();
    let prior = app
        .store
        .lock()
        .unwrap()
        .reserve_creation(&key, &payload)
        .map_err(|e| fail(StatusCode::CONFLICT, e.to_string()))?;
    if let Some(child) = prior {
        return session(&app, &child).map(|s| Json(s.meta()));
    }
    let parent = session(&app, &id)?;
    let target_host = req
        .host_id
        .clone()
        .unwrap_or_else(|| parent.host_id.clone());
    if target_host != parent.host_id && req.cwd.is_none() {
        return Err(fail(
            StatusCode::BAD_REQUEST,
            "Choose a working directory on the target host for a cross-host fork",
        ));
    }
    let mut seed = fork::seed(
        &parent,
        req.boundary_seq,
        req.context.as_deref().unwrap_or("auto"),
        req.summary.as_deref(),
    )?;
    let parent_profile = parent.data.lock().unwrap().model_provider.clone();
    let (title, inherited_model, project_id, inherited_role) = {
        let data = parent.data.lock().unwrap();
        (
            data.lifecycle
                .title
                .clone()
                .unwrap_or_else(|| parent.title.clone()),
            data.goose_binding_model
                .clone()
                .filter(|_| data.goose_override_session_provider)
                .or_else(|| data.models["currentValue"].as_str().map(str::to_owned))
                .or_else(|| parent.initial_model.clone()),
            req.project_id.clone().or_else(|| data.project_id.clone()),
            // Every fork keeps the parent's exact role snapshot.
            data.role.clone(),
        )
    };
    let effective_cwd = req
        .cwd
        .unwrap_or_else(|| parent.cwd().to_string_lossy().into_owned());
    let effective_title = req
        .title
        .unwrap_or_else(|| format!("{title} (fork)"))
        .chars()
        .take(80)
        .collect::<String>();
    let routing_mode = routing::effective_mode(&app, project_id.as_deref());
    let requested_provider = req.provider.as_deref().unwrap_or("");
    let (provider, model_provider, routed_model, already_routed) =
        if !orchestrator_slot && routing::should_route(routing_mode, requested_provider, false) {
            let decision = routing::route(
                &app,
                &routing::RouteInput {
                    project_id: project_id.as_deref(),
                    host_id: &target_host,
                    title: Some(&effective_title),
                    description: None,
                    prompt: None,
                    role_name: inherited_role.as_ref().map(|r| r.name.as_str()),
                    role_description: None,
                    requires_role_support: inherited_role.is_some(),
                    cwd: &effective_cwd,
                },
            )
            .await?;
            (
                decision.provider.clone(),
                decision.model_provider.clone(),
                decision.model.clone(),
                Some(decision),
            )
        } else {
            let provider = req
                .provider
                .clone()
                .unwrap_or_else(|| parent.provider.clone());
            let model_provider = req.model_provider.clone().unwrap_or_else(|| {
                if provider == parent.provider && target_host == parent.host_id {
                    parent_profile.clone()
                } else {
                    None
                }
            });
            (provider, model_provider, req.model, None)
        };
    let same_model_provider = model_provider == parent_profile;
    // Native history belongs to one host/provider. Cross-host/provider forks
    // retain the recorded transcript/summary and open a fresh native session.
    if target_host != parent.host_id || provider != parent.provider || !same_model_provider {
        seed.lineage.source_session_id = None;
        seed.lineage.source_message_id = None;
    }
    // A model only carries over to the same harness; another agent advertises
    // its own models and would reject a foreign ID.
    let final_model = routed_model.or_else(|| {
        (already_routed.is_none() && provider == parent.provider && same_model_provider)
            .then_some(inherited_model)
            .flatten()
    });
    let result = create_session_inner(
        &app,
        Create {
            resume_policy: req.resume_policy,
            inherited_resume: None,
            workspace: req.workspace,
            request_id: req.request_id,
            agent_access: req.agent_access,
            role: None,
            inherited_role,
            provider: provider.clone(),
            cwd: effective_cwd,
            title: Some(effective_title),
            model: final_model,
            model_provider,
            model_provider_input: Default::default(),
            project_id,
            host_id: Some(target_host),
            prompt: None,
            description: None,
            external_id: None,
            external_host: false,
            automation: None,
            queued_prompt: None,
            control_origin: None,
            fork: Some(seed),
            already_routed,
            orchestrator_slot,
            pair_parent: None,
            secrets: secrets::fork_grants(&app, &parent.id)?,
        },
        Some(&key),
    )
    .await;
    if let Err((_, message)) = &result {
        let _ = app.store.lock().unwrap().creation_error(&key, message);
    }
    result
}

#[derive(Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct PairRequest {
    title: Option<String>,
    provider: Option<String>,
    model: Option<String>,
    #[serde(default, rename = "modelProvider", deserialize_with = "profile_choice")]
    model_provider: Option<Option<String>>,
    cwd: Option<String>,
    role: Option<String>,
    reason: Option<String>,
    prompt: Option<String>,
    #[serde(rename = "requestId")]
    request_id: Option<String>,
    #[serde(rename = "resumePolicy")]
    resume_policy: Option<limit_resume::PolicyInput>,
}

#[derive(Clone)]
struct PairSeed {
    parent_id: String,
    reason: Option<String>,
}

async fn pair_session(
    State(app): State<App>,
    Path(id): Path<String>,
    Json(req): Json<PairRequest>,
) -> ApiResult {
    let _gate = app.communication_lock.lock().await;
    let (result, parent, parent_had_communicate) = {
        let _run = app.run_lock.lock().await;
        let _workspace = app.workspace_lock.lock().await;
        service_restart::allow_start(&app)?;
        limit_resume::new_policy(req.resume_policy.clone())?;
        let request_id = req
            .request_id
            .as_deref()
            .filter(|id| !id.is_empty() && id.len() <= 100 && !id.chars().any(char::is_control))
            .ok_or_else(|| {
                fail(
                    StatusCode::BAD_REQUEST,
                    "Pair creation requires a stable requestId",
                )
            })?;
        let reason = req
            .reason
            .as_deref()
            .map(str::trim)
            .filter(|r| !r.is_empty())
            .map(str::to_owned);
        if reason.as_ref().is_some_and(|r| r.chars().count() > 500) {
            return Err(fail(
                StatusCode::BAD_REQUEST,
                "Pair reason must be at most 500 characters",
            ));
        }
        let key = format!("pair:{id}:{request_id}");
        let payload = serde_json::to_string(&req).unwrap();
        let prior = app
            .store
            .lock()
            .unwrap()
            .reserve_creation(&key, &payload)
            .map_err(|e| fail(StatusCode::CONFLICT, e.to_string()))?;
        if let Some(child) = prior {
            return session(&app, &child).map(|s| Json(s.meta()));
        }
        let parent = session(&app, &id)?;
        communication::not_slotted(&app, &parent, "Pairing")?;
        let parent_cwd = parent.cwd().to_string_lossy().into_owned();
        if req
            .cwd
            .as_deref()
            .map(str::trim)
            .filter(|c| !c.is_empty())
            .is_some_and(|c| c != parent_cwd.as_str())
        {
            return Err(fail(
                StatusCode::BAD_REQUEST,
                "Pair sessions must use the parent session's working directory",
            ));
        }
        let (parent_title, project_id) = {
            let data = parent.data.lock().unwrap();
            if data.lifecycle.archived {
                return Err(fail(
                    StatusCode::CONFLICT,
                    "Unarchive this session before pairing it",
                ));
            }
            if data.pair.is_some() {
                return Err(fail(
                    StatusCode::CONFLICT,
                    "This session already has a paired session",
                ));
            }
            (
                data.lifecycle
                    .title
                    .clone()
                    .unwrap_or_else(|| parent.title.clone()),
                data.project_id.clone(),
            )
        };
        let parent_had_communicate = communication::access(&app, &parent)
            .map(|a| a.communicate)
            .unwrap_or(false);
        let provider = req
            .provider
            .as_deref()
            .map(str::trim)
            .unwrap_or("")
            .to_owned();
        if (provider.is_empty() || provider == "auto")
            && routing::effective_mode(&app, project_id.as_deref()) == routing::Mode::Off
        {
            return Err(fail(
                StatusCode::BAD_REQUEST,
                "Choose an agent harness for the pair session",
            ));
        }
        let effective_title = req
            .title
            .filter(|t| !t.trim().is_empty())
            .unwrap_or_else(|| format!("{parent_title} (pair)"))
            .chars()
            .take(80)
            .collect::<String>();
        let model_provider = req.model_provider.flatten();
        let result = create_session_inner(
            &app,
            Create {
                resume_policy: req.resume_policy,
                inherited_resume: None,
                workspace: Some(worktrees::Workspace {
                    mode: worktrees::Mode::Directory,
                    path: None,
                    branch: None,
                    base_ref: None,
                    pull_request: None,
                }),
                request_id: req.request_id,
                // Pair child can message its parent, and never receives coordinator grants.
                agent_access: Some(communication::Role::Participant.access()),
                role: req.role,
                inherited_role: None,
                provider,
                cwd: parent_cwd,
                title: Some(effective_title),
                model: req.model,
                model_provider,
                model_provider_input: Default::default(),
                project_id,
                host_id: Some(parent.host_id.clone()),
                prompt: req.prompt,
                description: None,
                external_id: None,
                external_host: false,
                automation: None,
                queued_prompt: None,
                control_origin: None,
                fork: None,
                already_routed: None,
                orchestrator_slot: false,
                pair_parent: Some(PairSeed {
                    parent_id: parent.id.clone(),
                    reason,
                }),
                secrets: Vec::new(),
            },
            Some(&key),
        )
        .await;
        if let Err((_, message)) = &result {
            let _ = app.store.lock().unwrap().creation_error(&key, message);
        }
        (result, parent, parent_had_communicate)
    };
    if result.is_ok() && !parent_had_communicate {
        let _ = communication::refresh_harness(&app, &parent, false).await;
    }
    result
}

#[derive(Default, Deserialize)]
struct CreateModelProvider {
    #[serde(default, rename = "modelProvider", deserialize_with = "profile_choice")]
    choice: Option<Option<String>>,
}

#[derive(Default, Serialize, Deserialize)]
struct Create {
    #[serde(rename = "resumePolicy")]
    resume_policy: Option<limit_resume::PolicyInput>,
    #[serde(skip)]
    inherited_resume: Option<limit_resume::State>,
    workspace: Option<worktrees::Workspace>,
    #[serde(rename = "requestId")]
    request_id: Option<String>,
    #[serde(rename = "agentAccess")]
    agent_access: Option<communication::Access>,
    /// Role library ID; its text is captured when the session is created.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    role: Option<String>,
    /// A fork's copy of its parent's role; never set by a client.
    #[serde(skip)]
    inherited_role: Option<agentworks_session::model::RoleSnapshot>,
    #[serde(default)]
    provider: String,
    cwd: String,
    title: Option<String>,
    model: Option<String>,
    #[serde(rename = "modelProvider", skip_deserializing)]
    model_provider: Option<String>,
    // Wire-only presence tracking; internal callers keep using model_provider.
    #[serde(flatten, skip_serializing)]
    model_provider_input: CreateModelProvider,
    #[serde(rename = "projectId")]
    project_id: Option<String>,
    #[serde(rename = "hostId")]
    host_id: Option<String>,
    /// Optional initial prompt sent when the session starts (and scored by the router).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    prompt: Option<String>,
    /// Optional task description used by the router without sending a prompt.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    description: Option<String>,
    #[serde(skip)]
    external_id: Option<String>,
    #[serde(skip)]
    external_host: bool,
    #[serde(skip)]
    automation: Option<automations::Origin>,
    #[serde(skip)]
    queued_prompt: Option<String>,
    #[serde(skip)]
    control_origin: Option<communication::ControlOrigin>,
    /// L-08 prepared carry-over; built by the fork endpoint, never by a client.
    #[serde(skip)]
    fork: Option<fork::Seed>,
    #[serde(skip)]
    already_routed: Option<agentworks_session::model::RoutingDecision>,
    /// Created by the orchestrator slot: the only way into the orchestrator directory.
    #[serde(skip)]
    orchestrator_slot: bool,
    /// Built by the pair endpoint; never deserialized from clients.
    #[serde(skip)]
    pair_parent: Option<PairSeed>,
    /// Secrets the session starts with: passed on by the session starting it, or a
    /// fork's copy of its parent's. Never set by a client.
    #[serde(skip)]
    secrets: Vec<secrets::Granted>,
}
impl Create {
    fn read_model_provider_input(&mut self) {
        if let Some(choice) = &self.model_provider_input.choice {
            self.model_provider = choice.clone();
        }
    }

    fn apply_default_model_provider(
        &mut self,
        default: Option<&str>,
        routed: bool,
        authorize: impl Fn(&str, &str) -> Result<(), String>,
    ) -> Result<(), String> {
        self.read_model_provider_input();
        if self.provider == "goose"
            && self.model_provider.is_none()
            && self.model_provider_input.choice.is_none()
            && self.external_id.is_none()
            && self.fork.is_none()
            && !routed
        {
            // A global preference is not an explicit request: unavailable profiles
            // fall back to this host's environment. Keep the raw saved identity
            // unchanged so its saved model cannot leak into that fallback.
            self.model_provider = default
                .filter(|id| authorize(id, self.host_id.as_deref().unwrap_or("local")).is_ok())
                .map(str::to_owned);
        }
        if let Some(id) = self.model_provider.as_deref() {
            // Explicit (including internal/routed) choices must never fall back.
            authorize(id, self.host_id.as_deref().unwrap_or("local"))?;
        }
        Ok(())
    }
}

async fn create_session(State(app): State<App>, Json(mut req): Json<Create>) -> ApiResult {
    req.read_model_provider_input();
    limit_resume::new_policy(req.resume_policy.clone())?;
    let _workspace = app.workspace_lock.lock().await;
    service_restart::allow_start(&app)?;
    let key = worktrees::creation_key(&req)?;
    if let Some(key) = &key {
        let payload = worktrees::creation_payload(&req);
        let prior = app
            .store
            .lock()
            .unwrap()
            .reserve_creation(key, &payload)
            .map_err(|e| fail(StatusCode::CONFLICT, e.to_string()))?;
        if let Some(id) = prior {
            return session(&app, &id)
                .map(|s| Json(s.meta()))
                .map_err(|_| fail(StatusCode::GONE, "Previously created session was deleted"));
        }
    }
    let result = create_session_inner(&app, req, key.as_deref()).await;
    if let (Some(key), Err((_, message))) = (&key, &result) {
        let _ = app.store.lock().unwrap().creation_error(key, message);
    }
    result
}
/// The saved model belongs to the saved provider selection, including the host
/// environment (None). Other profiles retain their own model defaults.
fn initial_session_model(
    explicit: Option<String>,
    profile: Option<&Value>,
    saved_model: Option<&String>,
    selected_profile: Option<&str>,
    saved_profile: Option<&str>,
) -> Option<String> {
    let matching_default = saved_model.filter(|_| selected_profile == saved_profile);
    if let Some(profile) = profile {
        explicit
            .filter(|model| !model.is_empty())
            .or_else(|| matching_default.filter(|model| !model.is_empty()).cloned())
            .or_else(|| profile["defaultModel"].as_str().map(str::to_owned))
    } else {
        // Preserve the empty-model sentinel used when importing existing sessions.
        explicit
            .or_else(|| matching_default.cloned())
            .filter(|model| !model.is_empty())
    }
}

fn initial_agent_access(
    explicit: Option<communication::Access>,
    project_role: communication::Role,
) -> Option<communication::Access> {
    Some(explicit.unwrap_or_else(|| project_role.access()))
}

#[tracing::instrument(name = "create", skip_all, fields(host = %hosts::name(app, req.host_id.as_deref().unwrap_or("local")), provider = %req.provider))]
async fn create_session_inner(app: &App, mut req: Create, creation_key: Option<&str>) -> ApiResult {
    let started = std::time::Instant::now();
    if req.cwd.trim().is_empty()
        && req.host_id.is_none()
        && let Some(location) = app
            .catalog
            .lock()
            .unwrap()
            .first_directory(req.project_id.as_deref())
    {
        req.host_id = Some(location.host_id);
        req.cwd = location.path.to_string_lossy().into_owned();
    }
    // A request without a directory starts in the project's directory on that host.
    if req.cwd.trim().is_empty() {
        let host = req.host_id.as_deref().unwrap_or("local");
        req.cwd = app
            .catalog
            .lock()
            .unwrap()
            .default_location(req.project_id.as_deref(), host)
            .map(|l| l.path.to_string_lossy().into_owned())
            .ok_or_else(|| {
                fail(
                    StatusCode::BAD_REQUEST,
                    "Choose a working directory; this project has no directory on that host",
                )
            })?;
    }
    if req.model.as_ref().is_some_and(|m| m.len() > 256) {
        return Err(fail(StatusCode::BAD_REQUEST, "Model ID is too long"));
    }
    if req
        .prompt
        .as_ref()
        .is_some_and(|p| p.chars().count() > 100_000)
    {
        return Err(fail(StatusCode::BAD_REQUEST, "Initial prompt is too long"));
    }
    if req
        .description
        .as_ref()
        .is_some_and(|d| d.chars().count() > 8192)
    {
        return Err(fail(StatusCode::BAD_REQUEST, "Description is too long"));
    }
    if req.queued_prompt.is_none()
        && let Some(prompt) = req.prompt.as_ref().filter(|p| !p.trim().is_empty())
    {
        req.queued_prompt = Some(prompt.clone());
    }
    if req
        .project_id
        .as_deref()
        .is_some_and(|id| !app.catalog.lock().unwrap().contains(id))
    {
        return Err(fail(StatusCode::BAD_REQUEST, "Project not found"));
    }
    let host_id = req.host_id.as_deref().unwrap_or("local");
    let routing_mode = routing::effective_mode(app, req.project_id.as_deref());
    let routing_decision = if let Some(decision) = req.already_routed.take() {
        Some(decision)
    } else if !req.orchestrator_slot
        && !(req.pair_parent.is_some()
            && !req.provider.trim().is_empty()
            && req.provider != "auto")
        && routing::should_route(routing_mode, &req.provider, req.external_id.is_some())
    {
        let requested_role = if let Some(role) = &req.inherited_role {
            Some((role.name.clone(), None))
        } else if let Some(role_id) = req.role.as_deref().filter(|r| !r.is_empty()) {
            let role = roles::get(&app.store.lock().unwrap(), role_id)
                .map_err(|_| fail(StatusCode::INTERNAL_SERVER_ERROR, "Could not read role"))?
                .ok_or_else(|| fail(StatusCode::BAD_REQUEST, "Role not found"))?;
            Some((role.name, Some(role.description)))
        } else {
            None
        };
        let decision = routing::route(
            app,
            &routing::RouteInput {
                project_id: req.project_id.as_deref(),
                host_id,
                title: req.title.as_deref(),
                description: req.description.as_deref(),
                prompt: req.queued_prompt.as_deref().or(req.prompt.as_deref()),
                role_name: requested_role.as_ref().map(|(n, _)| n.as_str()),
                role_description: requested_role.as_ref().and_then(|(_, d)| d.as_deref()),
                requires_role_support: requested_role.is_some(),
                cwd: &req.cwd,
            },
        )
        .await?;
        req.provider = decision.provider.clone();
        req.model = decision.model.clone();
        req.model_provider = decision.model_provider.clone();
        req.model_provider_input = Default::default();
        Some(decision)
    } else {
        None
    };
    if !agentworks_runtime::remote::PROVIDERS.contains(&req.provider.as_str()) {
        return Err(fail(StatusCode::BAD_REQUEST, "Unknown provider"));
    }
    let default_profile = app
        .catalog
        .lock()
        .unwrap()
        .data
        .settings
        .default_model_provider
        .clone();
    req.apply_default_model_provider(
        default_profile.as_deref(),
        routing_decision.is_some(),
        agentworks_runtime::model_providers::authorize,
    )
    .map_err(|error| fail(StatusCode::BAD_REQUEST, error))?;
    let model_profile = model_providers::selected(
        app,
        req.host_id.as_deref().unwrap_or("local"),
        &req.provider,
        req.model_provider.as_deref(),
    )
    .await?;
    if req.provider == "opencode"
        && req.model_provider.is_some()
        && (req.external_id.is_some() || req.external_host)
    {
        return Err(fail(
            StatusCode::BAD_REQUEST,
            "Imported OpenCode sessions keep their own model; start a new session to use a model provider",
        ));
    }
    tracing::debug!(
        elapsed_ms = agentworks_runtime::log::ms(started),
        "Selected the model provider"
    );
    // Checked before any workspace is prepared, so a bad role leaves nothing behind.
    let role = match req.inherited_role.clone() {
        Some(role) => Some(role),
        None => roles::resolve(
            &app.store.lock().unwrap(),
            req.role.as_deref(),
            &req.provider,
        )?,
    };
    if role.is_some() && !roles::supported(&req.provider) {
        return Err(fail(
            StatusCode::BAD_REQUEST,
            "Forks must keep their parent's role. Choose an agent that accepts role instructions",
        ));
    }
    let remote_host = req.host_id.clone().filter(|id| id != "local");
    if remote_host.is_none() && use_api_key() && !key_present(&req.provider) {
        return Err(fail(
            StatusCode::CONFLICT,
            "Set this provider's API key in the server environment, then restart Agentworks.",
        ));
    }
    if remote_host.is_none() && !installed(&req.provider) {
        return Err(fail(
            StatusCode::CONFLICT,
            match req.provider.as_str() {
                "antigravity" => {
                    "Antigravity CLI is not installed on PATH. Install agy or set AGENTWORKS_ANTIGRAVITY_PATH, then sign in with agy."
                }
                "opencode" => {
                    "OpenCode is not installed on PATH. Set AGENTWORKS_OPENCODE_PATH if needed."
                }
                "hermes" | "hermes-managed" => {
                    "Hermes is not installed on PATH. Install Hermes Agent or set AGENTWORKS_HERMES_PATH."
                }
                "codex" | "codex-rust" => {
                    "Native Codex is not installed on PATH. Install Codex or set CODEX_PATH."
                }
                _ => {
                    "Native Claude Code is not installed on PATH. Install Claude Code or set CLAUDE_CODE_EXECUTABLE."
                }
            },
        ));
    }
    let step = std::time::Instant::now();
    let source = match &remote_host {
        Some(host) => tokio::time::timeout(
            std::time::Duration::from_secs(12),
            hosts::session_directory(app, host, &req),
        )
        .await
        .map_err(|_| {
            fail(
                StatusCode::REQUEST_TIMEOUT,
                "Remote directory validation timed out",
            )
        })??,
        None if req.orchestrator_slot && req.project_id.is_none() => {
            communication::orchestrator_dir()
                .map(std::path::Path::to_path_buf)
                .ok_or_else(|| {
                    fail(
                        StatusCode::SERVICE_UNAVAILABLE,
                        "The orchestrator directory is unavailable",
                    )
                })?
        }
        None => checked_cwd(app, &req.cwd)?,
    };
    tracing::info!(
        elapsed_ms = agentworks_runtime::log::ms(step),
        "Checked the directory"
    );
    // Registered imports/resume retain their original context, even after policy changes.
    if let Some(external) = &req.external_id {
        let existing = app
            .sessions
            .lock()
            .unwrap()
            .values()
            .find(|s| {
                let d = s.data.lock().unwrap();
                s.host_id == remote_host.as_deref().unwrap_or("local")
                    && cli_provider(&s.provider) == cli_provider(&req.provider)
                    && d.opencode_host == req.external_host
                    && d.provider_session_id.as_ref() == Some(external)
            })
            .cloned();
        if let Some(existing) = existing {
            if existing.cwd() != source {
                return Err(fail(
                    StatusCode::CONFLICT,
                    "This harness session is already registered with a different directory",
                ));
            }
            return Ok(Json(existing.meta()));
        }
    }
    worktrees::verify_import(app, &req, &source).await?;
    let limit = active_limit(app);
    if app
        .sessions
        .lock()
        .unwrap()
        .values()
        .filter(|s| {
            !matches!(
                s.data.lock().unwrap().status.as_str(),
                "suspended" | "error" | "closed"
            )
        })
        .count()
        >= limit
    {
        return Err(fail(
            StatusCode::CONFLICT,
            format!("Limit: {limit} active harnesses. Suspend idle sessions first."),
        ));
    }
    // Prepare workspaces on the machine that owns their files.
    let step = std::time::Instant::now();
    let (cwd, owned_worktree) = if req.pair_parent.is_some() {
        // Pair sessions share the parent's existing directory directly without a new worktree.
        (source, None)
    } else if let Some(host) = remote_host.as_deref() {
        hosts::prepare_workspace(app, host, &req, source, creation_key).await?
    } else if req.orchestrator_slot {
        // The orchestrator directory is used as is: no worktree, no further root check.
        (source, None)
    } else {
        tokio::time::timeout(
            std::time::Duration::from_secs(120),
            worktrees::prepare(app, &req, source, creation_key),
        )
        .await
        .map_err(|_| {
            fail(
                StatusCode::CONFLICT,
                "Workspace preparation timed out; inspect retained branch and files before retrying",
            )
        })??
    };
    tracing::info!(
        elapsed_ms = agentworks_runtime::log::ms(step),
        worktree = owned_worktree.is_some(),
        "Prepared the workspace"
    );
    let mut catalog = app.catalog.lock().unwrap();
    if req
        .project_id
        .as_deref()
        .is_some_and(|id| !catalog.contains(id))
    {
        return Err(fail(StatusCode::BAD_REQUEST, "Project not found"));
    }
    let location = catalog
        .location_on(remote_host.as_deref().unwrap_or("local"), &cwd)
        .map_err(|_| {
            fail(
                StatusCode::INTERNAL_SERVER_ERROR,
                "Could not save project location",
            )
        })?;
    if let Some(project) = req.project_id.as_deref() {
        catalog
            .attach_location(project, &location.id)
            .map_err(|_| {
                fail(
                    StatusCode::INTERNAL_SERVER_ERROR,
                    "Could not save project directory",
                )
            })?;
    }
    // Browser, MCP-created, and automation sessions all inherit the explicit
    // project/global default role without copying controller or author grants.
    let initial_access = initial_agent_access(
        req.agent_access.clone(),
        catalog.communication_role(req.project_id.as_deref()),
    );
    let (tx, _) = broadcast::channel(128);
    let title = req
        .title
        .filter(|s| !s.trim().is_empty())
        .unwrap_or_else(|| format!("{} session", req.provider))
        .chars()
        .take(80)
        .collect();
    let fork = req.fork;
    let pair_parent = req.pair_parent;
    let initial_secrets = req.secrets;
    let s = Arc::new(Session {
        id: Uuid::new_v4().to_string(),
        provider: req.provider.clone(),
        host_id: location.host_id,
        place: Place::at(cwd, location.id),
        title,
        initial_model: initial_session_model(
            req.model,
            model_profile.as_ref(),
            catalog.data.settings.default_models.get(&req.provider),
            req.model_provider.as_deref(),
            if req.provider == "goose" {
                catalog.data.settings.default_model_provider.as_deref()
            } else {
                None
            },
        )
        .map(|model| {
            // OpenCode names a profile's models `agentworks/<model>`; profiles and API
            // callers name the endpoint's own ID.
            if req.provider == "opencode"
                && model_profile.is_some()
                && agentworks_runtime::model_providers::opencode_endpoint_model(&model).is_none()
            {
                agentworks_runtime::model_providers::opencode_model(&model)
            } else {
                model
            }
        }),
        created: SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_millis() as u64,
        data: Mutex::new(SessionData {
            script_badges: Default::default(),
            badge_revision: 0,
            model_provider: req.model_provider,
            lifecycle: Default::default(),
            inbox_turn: None,
            status: "starting".into(),
            seq: 0,
            events: VecDeque::new(),
            live_notices: Vec::new(),
            bytes: 0,
            parked: false,
            requests: HashSet::new(),
            last_prompt: None,
            goose_store_profile: None,
            goose_override_session_provider: false,
            goose_binding_pending: false,
            goose_binding_model: None,
            models: Value::Null,
            permission_modes: Value::Null,
            session_config: Value::Null,
            agent_capabilities: Value::Null,
            acp_protocol_version: None,
            async_tasks: Default::default(),
            provider_history_deleted: false,
            provider_history_delete_pending: false,
            initial_claude_permission_mode: permission_modes::initial_claude_default(
                &req.provider,
                req.external_id.is_some(),
                catalog.data.settings.claude_default_permission_mode,
            ),
            initial_codex_permission_mode: permission_modes::initial_codex_default(
                &req.provider,
                req.external_id.is_some(),
                catalog.data.settings.codex_default_permission_mode,
            ),
            initial_antigravity_permission_mode: permission_modes::initial_antigravity_default(
                &req.provider,
                req.external_id.is_some(),
                catalog.data.settings.antigravity_default_permission_mode,
            ),
            available_commands: json!([]),
            turn_active: false,
            project_id: req.project_id,
            provider_session_id: req.external_id.clone(),
            external: req.external_id.is_some(),
            import_pending: req.external_id.is_some(),
            opencode_host: req.external_host,
            automation: req.automation,
            queued_prompt: req.queued_prompt,
            input_queue: Default::default(),
            control_origin: req.control_origin,
            storage_error: None,
            continuation: req
                .inherited_resume
                .unwrap_or(limit_resume::new_policy(req.resume_policy)?),
            timeouts: None,
            lineage: Default::default(),
            carried_context: None,
            pair: None,
            additional_directories: Vec::new(),
            prompt_capabilities: Value::Null,
            worktree: owned_worktree,
            role,
            routing: routing_decision,
            native_rename: false,
            startup: None,
        }),
        tx,
        commands: Mutex::new(None),
        store: app.store.clone(),
        approvals: Default::default(),
        worker: Default::default(),
        mcp_endpoint: app.mcp_endpoint,
        mcp_token: Mutex::new(Uuid::new_v4().to_string()),
        mcp_refresh_pending: std::sync::atomic::AtomicBool::new(false),
        mcp_upstreams: Default::default(),
        fresh_environment: Default::default(),
        notifications: app.notifications.clone(),
        scripts: app.scripts.clone(),
        account_quota: app.account_quota.clone(),
    });
    // Event publication takes session state before the catalog. Release the
    // catalog before reading other sessions, so turn completion can run while
    // another session is created.
    drop(catalog);
    let limit = active_limit(app);
    {
        let mut sessions = app.sessions.lock().unwrap();
        if let Some(id) = &req.external_id
            && let Some(existing) = sessions.values().find(|s| {
                if cli_provider(&s.provider) != cli_provider(&req.provider)
                    || s.host_id != remote_host.as_deref().unwrap_or("local")
                {
                    return false;
                }
                let data = s.data.lock().unwrap();
                data.opencode_host == req.external_host
                    && data.provider_session_id.as_ref() == Some(id)
            })
        {
            if existing.cwd() != s.cwd() {
                return Err(fail(
                    StatusCode::CONFLICT,
                    "This harness session is already registered with a different directory",
                ));
            }
            return Ok(Json(existing.meta()));
        }
        if sessions
            .values()
            .filter(|s| {
                !matches!(
                    s.data.lock().unwrap().status.as_str(),
                    "suspended" | "error" | "closed"
                )
            })
            .count()
            >= limit
        {
            return Err(fail(
                StatusCode::CONFLICT,
                format!(
                    "Limit: {limit} active harnesses. Restart the server to suspend idle sessions first."
                ),
            ));
        }
        if let Some(seed) = fork {
            fork::apply(&s, seed, &s.cwd())?;
        }
        let mut pair_commit = None;
        if let Some(pair_seed) = pair_parent {
            let parent = sessions
                .get(&pair_seed.parent_id)
                .cloned()
                .ok_or_else(|| fail(StatusCode::NOT_FOUND, "Parent session not found"))?;
            let parent_data = parent.data.lock().unwrap();
            if parent_data.lifecycle.archived {
                return Err(fail(
                    StatusCode::CONFLICT,
                    "Unarchive this session before pairing it",
                ));
            }
            if parent_data.pair.is_some() {
                return Err(fail(
                    StatusCode::CONFLICT,
                    "This session already has a paired session",
                ));
            }
            let mut next_parent = parent_data.clone();
            next_parent.pair = Some(PairMeta {
                partner_id: s.id.clone(),
                role: PairRole::Parent,
            });
            let model_note = s
                .initial_model
                .as_deref()
                .map(|m| format!(" ({}, model {m})", s.provider))
                .unwrap_or_else(|| format!(" ({})", s.provider));
            let reason_note = pair_seed
                .reason
                .as_deref()
                .filter(|r| !r.is_empty())
                .map(|r| format!(" Reason: {r}"))
                .unwrap_or_default();
            let note = format!(
                "Agentworks attached a pair session ({}, “{}”{}) sharing your working directory ({}). Only you and the human can message it directly (via send_message); other agents cannot.{}",
                s.id,
                s.title,
                model_note,
                s.cwd().display(),
                reason_note
            );
            next_parent.carried_context = Some(match next_parent.carried_context.take() {
                Some(pending) => format!("{pending}\n\n{note}"),
                None => note,
            });
            s.data.lock().unwrap().pair = Some(PairMeta {
                partner_id: parent.id.clone(),
                role: PairRole::Child,
            });
            drop(parent_data);
            pair_commit = Some((parent, next_parent, pair_seed.reason));
        }
        worktrees::arm_creation(app, creation_key)?;
        app.store
            .lock()
            .unwrap()
            .insert_granting_paired(
                &s.metadata(),
                &s.data.lock().unwrap(),
                initial_access.as_ref(),
                creation_key,
                &secrets::initial_grants(&initial_secrets),
                pair_commit
                    .as_ref()
                    .map(|(parent, next_parent, _)| (parent.id.as_str(), next_parent)),
            )
            .map_err(|_| {
                fail(
                    StatusCode::INSUFFICIENT_STORAGE,
                    "Could not save this session to disk",
                )
            })?;
        if let Some((parent, next_parent, reason)) = pair_commit {
            *parent.data.lock().unwrap() = next_parent;
            let meta = parent.meta();
            parent.emit("session_updated", json!({"pair": meta["pair"]}));
            parent.emit(
                "pair_attached",
                json!({
                    "partnerId": s.id,
                    "partnerTitle": s.title,
                    "provider": s.provider,
                    "model": s.initial_model,
                    "cwd": s.cwd(),
                    "reason": reason,
                }),
            );
        }
        sessions.insert(s.id.clone(), s.clone());
    }
    s.emit("status", json!({"status":"starting"}));
    tracing::info!(
        session = %s.id,
        total_ms = agentworks_runtime::log::ms(started),
        "Created the session"
    );
    start_worker(app, &s);
    Ok(Json(s.meta()))
}
fn start_worker(app: &App, s: &Arc<Session>) {
    *s.mcp_token.lock().unwrap() = Uuid::new_v4().to_string();
    s.mcp_upstreams.revoke();
    let mut handle = s.worker.lock().unwrap();
    if let Some(worker) = handle.take() {
        worker.abort();
    }
    let (commands, rx) = mpsc::channel(8);
    *s.commands.lock().unwrap() = Some(commands);
    let worker_s = s.clone();
    let app_for_diagnostics = app.clone();
    // A root span: a resume or restart has no create request to nest under.
    let span = tracing::info_span!(parent: None, "session", id = %s.id, host = %hosts::name(app, &s.host_id), provider = %s.provider);
    let worker = tokio::spawn(async move {
        if let Err(message) = worktrees::populate(&app_for_diagnostics, &worker_s).await {
            tracing::warn!("Could not create the worktree: {message}");
            worker_s.emit("error", json!({"message":message}));
            worker_s.status("error");
            return;
        }
        let entered = {
            let started = std::time::Instant::now();
            let _run = app_for_diagnostics.run_lock.lock().await;
            let _workspace = app_for_diagnostics.workspace_lock.lock().await;
            let locked = std::time::Instant::now();
            if worker_s.data.lock().unwrap().worktree.as_ref().is_some_and(|o| {
                o.hooks
                    .as_ref()
                    .is_some_and(|h| h.enter != agentworks_workspace::hooks::Status::Succeeded)
            }) {
                worker_s.startup("Running worktree enter hooks");
            }
            let entered = git_settings::run(&app_for_diagnostics, &worker_s, "enter", "create").await;
            tracing::info!(
                wait_ms = locked.duration_since(started).as_millis() as u64,
                elapsed_ms = agentworks_runtime::log::ms(locked),
                "Ran the enter hook"
            );
            entered
        };
        if let Err((_, message)) = entered {
            tracing::warn!("The enter hook failed: {message}");
            worker_s.emit("error", json!({"message":message}));
            worker_s.status("error");
            return;
        }
        if let Err(error) = session_runtime::run(worker_s.clone(), rx).await {
            tracing::warn!("The session stopped: {error}");
            // A model provider key it needs was locked: start it once secrets are unlocked.
            if error.to_string().contains("Secrets are locked") {
                secrets::start_after_unlock(&worker_s.id);
            }
            worker_s.clear_approvals();
            // A dropped host link is handled like a server restart: the turn
            // is not retried and the session resumes once the host is back.
            if worker_s.host_id != "local"
                && hosts::registry().is_some_and(|h| h.live(&worker_s.host_id).is_none())
            {
                let was_active = std::mem::take(&mut worker_s.data.lock().unwrap().turn_active);
                worker_s
                    .data
                    .lock()
                    .unwrap()
                    .input_queue
                    .block("Remote host disconnected; inspect, then resume the queue.");
                let _ = if was_active {
                    inbox_delivery::cancel(
                        &worker_s,
                        "Remote host disconnected during a turn; inspect before resuming",
                    )
                } else {
                    inbox_delivery::interrupt_inflight(
                        &worker_s,
                        "Remote host disconnected; queued wakes are held until it reconnects",
                    )
                };
                worker_s.emit("interrupted",json!({"message":if was_active {"The connection to this session's host dropped during a turn. It was not retried. Resume once the host reconnects, and check the last tool result before continuing."} else {"The connection to this session's host dropped. Resume once the host reconnects."}}));
                worker_s.status("suspended");
                return;
            }
            {
                let mut data = worker_s.data.lock().unwrap();
                if data.continuation.phase.as_deref() == Some("opening") {
                    data.continuation.due_at = None;
                    data.continuation.phase = Some("paused".into());
                    data.continuation.reason=Some("Native resume failed; no fresh context substituted. Resume deliberately after inspection".into());
                }
            }
            worker_s.emit(
                "error",
                json!({"message":hosts::diagnostic(&app_for_diagnostics, &worker_s.host_id, &worker_s.provider, &error.to_string())}),
            );
            worker_s.status("error");
        }
    }.instrument(span));
    *handle = Some(worker);
}
async fn resume(State(app): State<App>, Path(id): Path<String>) -> ApiResult {
    let _run = app.run_lock.lock().await;
    service_restart::allow_start(&app)?;
    let s = session(&app, &id)?;
    resume_locked(&app, &s).await
}
/// A fresh harness process for an idle session, which re-reads the login
/// environment and harness configuration. Between turns only: a running turn
/// would be cut short. A stopped session is simply resumed.
async fn restart(State(app): State<App>, Path(id): Path<String>) -> ApiResult {
    let _run = app.run_lock.lock().await;
    service_restart::allow_start(&app)?;
    let s = session(&app, &id)?;
    let running = {
        let data = s.data.lock().unwrap();
        match data.status.as_str() {
            "idle" if !data.turn_active => true,
            "suspended" | "error" => false,
            _ => {
                return Err(fail(
                    StatusCode::CONFLICT,
                    "Restart the harness between turns: wait for this turn to finish, or stop it",
                ));
            }
        }
    };
    if running {
        lifecycle::stop_worker(&s).await;
        s.clear_approvals();
        s.status("suspended");
    }
    s.fresh_environment
        .store(true, std::sync::atomic::Ordering::SeqCst);
    resume_locked(&app, &s).await
}
async fn resume_locked(app: &App, s: &Arc<Session>) -> ApiResult {
    if s.data.lock().unwrap().lifecycle.archived {
        return Err(fail(
            StatusCode::CONFLICT,
            "This session is archived; unarchive it before resuming",
        ));
    }
    if let Some(profile) = s.data.lock().unwrap().model_provider.as_deref() {
        agentworks_runtime::model_providers::authorize(profile, &s.host_id)
            .map_err(|e| fail(StatusCode::FORBIDDEN, e))?;
    }

    if s.data
        .lock()
        .unwrap()
        .worktree
        .as_ref()
        .is_some_and(|w| w.removed.is_some())
    {
        return Err(fail(
            StatusCode::CONFLICT,
            "This session's worktree was removed on archive; unarchive it to recreate the worktree",
        ));
    }
    let res = {
        let data = s.data.lock().unwrap();
        data.provider_history_deleted || data.provider_history_delete_pending
    };
    if res {
        return Err(fail(
            StatusCode::CONFLICT,
            "Provider-history deletion was requested; inspect or retry deletion before continuing",
        ));
    }
    if s.host_id == "local" {
        if !installed(&s.provider) || !s.cwd().is_dir() {
            return Err(fail(
                StatusCode::CONFLICT,
                "Harness or working directory is unavailable on this host",
            ));
        }
    } else if !app
        .hosts
        .live(&s.host_id)
        .is_some_and(|live| live.has_provider(&s.provider))
    {
        // The worker checks the directory itself when it starts the adapter.
        return Err(fail(
            StatusCode::CONFLICT,
            "This session's host is not connected, or no longer offers this harness",
        ));
    }
    let limit = active_limit(app);
    {
        let sessions = app.sessions.lock().unwrap();
        let mut data = s.data.lock().unwrap();
        if !matches!(data.status.as_str(), "suspended" | "error") {
            return Ok(Json(json!({"accepted":true})));
        }
        if data.storage_error.is_some() {
            return Err(fail(
                StatusCode::INSUFFICIENT_STORAGE,
                "Session storage is unavailable",
            ));
        }
        // Exclude this session to avoid taking its data lock twice.
        if sessions
            .values()
            .filter(|other| {
                other.id != s.id
                    && !matches!(
                        other.data.lock().unwrap().status.as_str(),
                        "suspended" | "error" | "closed"
                    )
            })
            .count()
            >= limit
        {
            return Err(fail(
                StatusCode::CONFLICT,
                format!("Limit: {limit} active harnesses"),
            ));
        }
        data.lifecycle.suspended = false;
        data.lifecycle.asleep = false;
        data.status = "resuming".into();
    }
    lifecycle::stop_worker(s).await;
    s.status("resuming");
    start_worker(app, s);
    Ok(Json(json!({"accepted":true})))
}
#[derive(Deserialize)]
struct Prompt {
    #[serde(skip)]
    initiated_by: Option<String>,
    /// C-01 controller display name; sessions are resolved by ID in the browser.
    #[serde(skip)]
    initiator_title: Option<String>,
    text: String,
    #[serde(rename = "requestId")]
    request_id: String,
    /// Uploaded attachment IDs; empty keeps the text-only prompt path.
    #[serde(default)]
    attachments: Vec<String>,
}
async fn prompt(
    State(app): State<App>,
    Path(id): Path<String>,
    Json(req): Json<Prompt>,
) -> ApiResult {
    if req.text.trim().is_empty()
        || req.text.len() > 32768
        || req.request_id.len() > 100
        || req.request_id.is_empty()
    {
        return Err(fail(
            StatusCode::BAD_REQUEST,
            "Enter a message of up to 32 KB and a request ID",
        ));
    }
    let s = session(&app, &id)?;
    let _run = loop {
        // Opening a dormant session leaves it released; the first prompt resumes it.
        if idle_sleep::dormant(&s) {
            idle_sleep::wake_for_prompt(&app, &s).await?;
        }
        let run = app.run_lock.lock().await;
        service_restart::allow_start(&app)?;
        // The idle sweep may have won run_lock after the first check.
        if idle_sleep::dormant(&s) {
            drop(run);
            continue;
        }
        break run;
    };
    // L-05: a request ID bound into the explicit queue is never also sent directly.
    match input_queue::check_binding(&s, &req.request_id, &req.text)? {
        input_queue::Bound::Duplicate(_) => {
            return Ok(Json(
                json!({"accepted":true,"duplicate":true,"queued":true}),
            ));
        }
        input_queue::Bound::Conflict => return Err(input_queue::conflict()),
        input_queue::Bound::New => {}
    }
    let attachments = if req.attachments.is_empty() {
        Vec::new()
    } else {
        attachments::prepare_for(&s, &req.attachments, &req.request_id)?
    };
    accept_prompt(
        &s,
        req.text,
        req.request_id,
        req.initiated_by,
        req.initiator_title,
        attachments,
    )
}
/// Shared turn acceptance for direct prompts and L-05 queued dispatch. Callers hold
/// `run_lock` and have passed `service_restart::allow_start`.
fn accept_prompt(
    s: &Session,
    text: String,
    request_id: String,
    initiated_by: Option<String>,
    initiator_title: Option<String>,
    attachments: Vec<(attachments::Meta, attachments::Payload)>,
) -> ApiResult {
    let rename = native_rename::parse(&s.provider, &text);
    {
        let mut data = s.data.lock().unwrap();
        if data.requests.contains(&request_id) {
            return Ok(Json(json!({"accepted":true,"duplicate":true})));
        }
        if let Some(profile) = data.model_provider.as_deref() {
            agentworks_runtime::model_providers::authorize(profile, &s.host_id)
                .map_err(|e| fail(StatusCode::FORBIDDEN, e))?;
        }
        if data.status != "idle" {
            return Err(fail(
                StatusCode::CONFLICT,
                "Wait for this session to become idle",
            ));
        }
        // Bind before dispatch so an interrupted or cancelled turn never resends them.
        if !attachments.is_empty() {
            let metas: Vec<_> = attachments.iter().map(|(m, _)| m.clone()).collect();
            attachments::consume_for(s, &metas, &request_id)?;
        }
        data.inbox_turn = None;
        let commands = data.available_commands.clone();
        data.continuation.begin_turn(&s.provider, &commands, &text);
        data.input_queue.begin_turn(&text);
        data.status = "running".into();
        data.turn_active = true;
        data.native_rename = rename.is_some();
        data.requests.insert(request_id.clone());
    }
    // Claude stores the named title as given; a bare `/rename` reports its choice later.
    if let Some(Some(title)) = rename {
        native_rename::adopt(s, title);
    }
    let mut user = json!({"text":text,"requestId":request_id,"initiatedBy":initiated_by,"initiatorTitle":initiator_title});
    let command = if attachments.is_empty() {
        session_runtime::Command::Prompt(text)
    } else {
        user["attachments"] = attachments.iter().map(|(m, _)| m.public()).collect();
        session_runtime::Command::AttachedPrompt {
            text,
            attachments: attachments.into_iter().map(|(_, p)| p).collect(),
        }
    };
    s.emit("user", user);
    s.emit("status", json!({"status":"running"}));
    if let Err(error) = s.send_prompt_command(command, &request_id) {
        s.status("error");
        return Err(error);
    }
    Ok(Json(json!({"accepted":true})))
}
#[derive(Default, Deserialize)]
struct CancelTarget {
    #[serde(rename = "userSeq")]
    user_seq: Option<u64>,
}
async fn cancel(
    State(app): State<App>,
    Path(id): Path<String>,
    Query(target): Query<CancelTarget>,
) -> ApiResult {
    let _run = app.run_lock.lock().await;
    let s = session(&app, &id)?;
    // Bind browser Stop to the displayed turn before any side effects. The run
    // lock prevents another prompt being accepted while this cancellation queues.
    let stopped_prompt = {
        let data = s.data.lock().unwrap();
        let window = s.window(&data);
        let user = data
            .last_prompt
            .as_ref()
            .or_else(|| window.iter().rev().find(|e| e["kind"] == "user"));
        if target.user_seq.is_some() && user.and_then(|e| e["seq"].as_u64()) != target.user_seq {
            return Err(fail(
                StatusCode::CONFLICT,
                "The displayed turn changed; inspect before stopping",
            ));
        }
        user.cloned()
    };
    let restart_error = service_restart::stop_requester(&app, &id).err();
    let inbox_error = inbox_delivery::stop(&s, "Explicit Stop").err();
    let status = {
        let mut data = s.data.lock().unwrap();
        data.continuation.stop("Explicit Stop");
        data.input_queue
            .block("Explicit Stop; inspect, then resume.");
        let status = data.status.clone();
        if matches!(status.as_str(), "running" | "waiting") {
            data.status = "cancelling".into();
        }
        status
    };
    s.emit("continuation", json!({"decision":"Explicit Stop"}));
    if matches!(status.as_str(), "running" | "waiting") {
        s.emit("status", json!({"status":"cancelling"}));
    }
    // ACP cancellation does not rewind provider history. Keep all events and
    // persist a recovery marker, even if completion won the notification race.
    if let Some(user) = stopped_prompt.filter(|_| {
        matches!(status.as_str(), "running" | "waiting" | "cancelling")
            || (status == "idle" && target.user_seq.is_some())
    }) {
        s.emit("stop_requested", json!({"userSeq":user["seq"],"requestId":user["data"]["requestId"],"text":user["data"]["text"],"attachments":user["data"]["attachments"].as_array().map_or(0,|a|a.len()),"alreadyFinished":!matches!(status.as_str(), "running" | "waiting" | "cancelling"),"historyRewound":false}));
    }
    if matches!(status.as_str(), "starting" | "resuming" | "configuring") {
        let _ = lifecycle::suspend_locked(&s).await?;
    } else if status == "running" || status == "waiting" {
        if let Err(error) = s.send_command(session_runtime::Command::Cancel) {
            let _ = lifecycle::suspend_locked(&s).await?;
            return Err(error);
        }
        s.clear_approvals();
    }
    if s.data.lock().unwrap().storage_error.is_some() {
        return Err(fail(
            StatusCode::INSUFFICIENT_STORAGE,
            "Stop requested, but saving failed; inspect server storage",
        ));
    }
    if let Some(error) = inbox_error {
        return Err(error);
    }
    if let Some(error) = restart_error {
        return Err(error);
    }
    Ok(Json(json!({"ok":true})))
}
#[derive(Deserialize)]
struct ModelChoice {
    model: String,
}
async fn set_model(
    State(app): State<App>,
    Path(id): Path<String>,
    Json(req): Json<ModelChoice>,
) -> ApiResult {
    let _run = app.run_lock.lock().await;
    service_restart::allow_start(&app)?;
    let s = session(&app, &id)?;
    {
        let mut data = s.data.lock().unwrap();
        if data.status != "idle" {
            return Err(fail(
                StatusCode::CONFLICT,
                "Choose a model while the session is idle",
            ));
        }
        if !data.models["options"]
            .as_array()
            .is_some_and(|options| options.iter().any(|o| o["value"] == req.model))
        {
            return Err(fail(
                StatusCode::BAD_REQUEST,
                "Choose one of this session's advertised models",
            ));
        }
        data.status = "configuring".into();
    }
    s.emit("status", json!({"status":"configuring"}));
    if let Err(error) = s.send_command(session_runtime::Command::Model(req.model)) {
        s.status("error");
        return Err(error);
    }
    Ok(Json(json!({"accepted":true})))
}
#[derive(Default, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct DeleteOptions {
    #[serde(default)]
    provider_history: bool,
}
async fn delete_session(
    State(app): State<App>,
    Path(id): Path<String>,
    Query(options): Query<DeleteOptions>,
) -> ApiResult {
    let _gate = app.communication_lock.lock().await;
    let _run = app.run_lock.lock().await;
    let s = session(&app, &id)?;
    communication::not_slotted(&app, &s, "Deleting")?;
    inbox_delivery::drop_from_sender(&app, &s, "Sender deleted")?;
    let _ = lifecycle::suspend_locked(&s).await?;
    git_settings::exit(&app, &s, "delete", &[]).await?;
    if options.provider_history {
        // Stop the active adapter before asking a separate connection to delete
        // its durable session, so it cannot rewrite history after deletion.
        if let Err(error) = session_runtime::delete_provider_history(&s).await {
            let message = agentworks_runtime::provider::safe_error(&error.to_string());
            s.emit("session_updated", s.meta());
            s.emit("provider_history_delete_failed", json!({"message":message}));
            return Err(fail(StatusCode::BAD_GATEWAY, message));
        }
    }
    delete_session_locked(&app, &s).await?;
    Ok(Json(json!({"ok":true})))
}
/// Deletes the orchestrator for its slot. The caller holds the communication and run locks;
/// this stops the harness first, and deletion empties the slot.
async fn delete_slot_session(app: &App, s: &Session) -> Result<(), (StatusCode, String)> {
    inbox_delivery::drop_from_sender(app, s, "Sender deleted")?;
    let _ = lifecycle::suspend_locked(s).await?;
    git_settings::exit(app, s, "delete", &[]).await?;
    delete_session_locked(app, s).await
}
/// Callers hold the communication and run locks, have stopped the harness, and completed exit hooks.
async fn delete_session_locked(app: &App, s: &Session) -> Result<(), (StatusCode, String)> {
    inbox_delivery::drop_from_sender(app, s, "Sender deleted")?;
    let partner = s
        .data
        .lock()
        .unwrap()
        .pair
        .as_ref()
        .and_then(|p| session(app, &p.partner_id).ok());
    // The secret copies this session passed on are revoked in the same commit.
    let revoked = secrets::delete_session(app, &s.id)?;
    terminal::stop(&s.id, true).await;
    attachments::delete_session(&s.id);
    secrets::forget(&s.id);
    app.sessions.lock().unwrap().remove(&s.id);
    if let Some(partner) = partner {
        let mut data = partner.data.lock().unwrap();
        let mut next = data.clone();
        next.pair = None;
        if let Err(err) = app.store.lock().unwrap().save_state(&partner.id, &next) {
            tracing::warn!("Could not clear pair link on {}: {err}", partner.id);
        } else {
            *data = next;
            drop(data);
            partner.emit("session_updated", json!({"pair": Value::Null}));
        }
    }
    // The revoked copies are already gone. Notices and harness restarts follow once the
    // deletion has finished: a restart needs the run lock the caller holds.
    if !revoked.is_empty() {
        let app = app.clone();
        tokio::spawn(async move {
            let _gate = app.communication_lock.lock().await;
            if let Err((_, error)) = secrets::apply_revoked(&app, revoked).await {
                tracing::warn!("Could not update sessions after revoking secrets: {error}");
            }
        });
    }
    app.scripts.forget(&s.id);
    s.status("closed");
    // Deleting the orchestrator empties its slot.
    let slotted = app.catalog.lock().unwrap().data.orchestrator.as_deref() == Some(&s.id);
    if slotted {
        app.catalog
            .lock()
            .unwrap()
            .set_orchestrator(None)
            .map_err(|_| {
                fail(
                    StatusCode::INTERNAL_SERVER_ERROR,
                    "The session was deleted, but the orchestrator slot could not be emptied",
                )
            })?;
    }
    Ok(())
}
#[derive(Deserialize)]
struct Decision {
    #[serde(rename = "optionId")]
    option_id: String,
}
async fn approve(
    State(app): State<App>,
    Path((id, approval_id)): Path<(String, String)>,
    Json(req): Json<Decision>,
) -> ApiResult {
    let _run = app.run_lock.lock().await;
    let s = session(&app, &id)?;
    let option = req.option_id.clone();
    resolve_approval(
        &s,
        &approval_id,
        "Approval",
        |a| {
            if a.kind != "permission"
                || !a.request["options"]
                    .as_array()
                    .is_some_and(|opts| opts.iter().any(|o| o["optionId"] == option))
            {
                return Err(fail(StatusCode::BAD_REQUEST, "Invalid approval option"));
            }
            Ok(json!(option))
        },
        json!({"id":approval_id,"optionId":req.option_id}),
    )?;
    Ok(Json(json!({"ok":true})))
}
/// L-02: answer, skip (`decline`) or cancel a pending question. Validation is
/// authoritative here; a retried `submissionId` is acknowledged without re-sending.
async fn answer_question(
    State(app): State<App>,
    Path((id, question_id)): Path<(String, String)>,
    Json(req): Json<elicitation::Answer>,
) -> ApiResult {
    let _run = app.run_lock.lock().await;
    let s = session(&app, &id)?;
    if let Some(action) = elicitation::delivered(&id, &question_id, &req.submission_id) {
        return Ok(Json(json!({"ok":true,"duplicate":true,"action":action})));
    }
    let result = resolve_approval(
        &s,
        &question_id,
        "Question",
        |a| {
            if a.kind != "question" {
                return Err(fail(StatusCode::BAD_REQUEST, "Not a question"));
            }
            elicitation::response(&a.request, a.unsupported.is_some(), &req)
                .map_err(|e| fail(StatusCode::BAD_REQUEST, e))
        },
        json!({"id":question_id,"action":req.action}),
    );
    if let Err((StatusCode::CONFLICT, _)) = &result {
        return Err(fail(
            StatusCode::CONFLICT,
            "This question was already answered elsewhere or withdrawn because the turn ended",
        ));
    }
    result?;
    elicitation::remember(&id, &question_id, &req.submission_id, &req.action);
    Ok(Json(json!({"ok":true,"action":req.action})))
}
/// Validate and remove one pending approval/question, hand the answer to the agent
/// and restore `running` when nothing else is pending.
fn resolve_approval(
    s: &Session,
    approval_id: &str,
    noun: &str,
    answer: impl FnOnce(&Approval) -> Result<Value, (StatusCode, String)>,
    resolved: Value,
) -> Result<(), (StatusCode, String)> {
    let (approval, value) = {
        let mut pending = s.approvals.lock().unwrap();
        let a = pending
            .get(approval_id)
            .ok_or_else(|| fail(StatusCode::CONFLICT, format!("{noun} is no longer pending")))?;
        let value = answer(a)?;
        (pending.remove(approval_id).unwrap(), value)
    };
    let approvals = s.approvals.lock().unwrap();
    let running = {
        let mut data = s.data.lock().unwrap();
        let running = approvals.is_empty() && data.turn_active && data.status == "waiting";
        if running {
            data.status = "running".into();
        }
        running
    };
    drop(approvals);
    approval.answer.send(Some(value)).map_err(|_| {
        fail(
            StatusCode::CONFLICT,
            format!("Agent no longer awaits this {}", noun.to_lowercase()),
        )
    })?;
    s.emit("approval_resolved", resolved);
    if running {
        // The prompt may have completed immediately after receiving the answer.
        s.emit("status", json!({"status":"running"}));
    }
    Ok(())
}
#[derive(Deserialize)]
struct EventsQuery {
    /// Last event sequence the browser applied; resumes without a full replay.
    after: Option<u64>,
}
/// WebSocket subprotocol under which large session messages are gzip binary frames.
const GZIP_SUBPROTOCOL: &str = "agentworks.gzip";
async fn events(
    State(app): State<App>,
    Path(id): Path<String>,
    Query(query): Query<EventsQuery>,
    ws: WebSocketUpgrade,
) -> Result<Response, (StatusCode, String)> {
    let s = match session(&app, &id) {
        Ok(session) => session,
        Err(error) => {
            tracing::info!(session = %id, "Session WebSocket route rejected reason=session_not_found");
            return Err(error);
        }
    };
    let ws = ws.protocols([GZIP_SUBPROTOCOL]);
    let gzip = ws.selected_protocol().is_some();
    Ok(ws.on_upgrade(move |socket| {
        tracing::debug!(session = %s.id, "Session WebSocket upgraded");
        event_socket(socket, s, query.after, gzip)
    }))
}

/// U-02 cross-session stream. Carries only noteworthy, policy-allowed events and
/// deliberately no snapshot: a reconnect must not replay notices already seen.
async fn notification_events(
    State(app): State<App>,
    ws: WebSocketUpgrade,
) -> Result<Response, (StatusCode, String)> {
    let receiver = app.notifications.subscribe();
    Ok(ws.on_upgrade(move |socket| notification_socket(socket, receiver)))
}
async fn notification_socket(socket: WebSocket, mut rx: broadcast::Receiver<Value>) {
    let (mut sink, mut stream) = socket.split();
    loop {
        tokio::select! {
            next=rx.recv()=>{
                // Disconnect lagging consumers rather than blocking producers.
                // Inbox clients reload durable state when they reconnect; optional
                // browser popups deliberately have no historical backlog.
                let Ok(event)=next else {break};
                if sink.send(Message::Text(event.to_string().into())).await.is_err(){break;}
            }
            incoming=stream.next()=>match incoming {
                Some(Ok(Message::Ping(data)))=>{if sink.send(Message::Pong(data)).await.is_err(){break;}}
                Some(Ok(Message::Close(_)))|None|Some(Err(_))=>break,
                _=>{}
            }
        }
    }
}
/// Messages at least this large are gzipped for clients that ask for it.
const SOCKET_COMPRESS_MIN: usize = 8 * 1024;
/// A session event as a WebSocket message: text, or a gzip binary frame when large.
/// permessage-deflate is not available in tungstenite, so compression is explicit.
async fn socket_message(value: &Value, gzip: bool) -> Message {
    let text = value.to_string();
    if !gzip || text.len() < SOCKET_COMPRESS_MIN {
        return Message::Text(text.into());
    }
    let compressed = tokio::task::spawn_blocking(move || {
        use std::io::Write;
        let mut encoder = flate2::write::GzEncoder::new(
            Vec::with_capacity(text.len() / 6),
            flate2::Compression::new(6),
        );
        encoder
            .write_all(text.as_bytes())
            .and_then(|()| encoder.finish())
            .map_err(|_| text)
    })
    .await;
    match compressed {
        Ok(Ok(bytes)) => Message::Binary(bytes.into()),
        Ok(Err(text)) => Message::Text(text.into()),
        Err(_) => Message::Text(value.to_string().into()),
    }
}
fn accepts_live_notice(data: &SessionData) -> bool {
    !data.lifecycle.suspended && !matches!(data.status.as_str(), "error" | "closed" | "suspended")
}

fn should_forward_event(event: &Value, seq: &mut u64) -> bool {
    let n = event["seq"].as_u64().unwrap_or(0);
    // L-05 hook: queue state is broadcast unsequenced (not stored in event history).
    // U-05: derived tool progress and headers reuse their source event's seq and are never stored.
    // Transient ACP notices are broadcast unsequenced so they are never persisted as transcript history.
    if matches!(
        event["kind"].as_str(),
        Some(
            "input_queue"
                | "tool_progress"
                | "tool_header"
                | "session_badges"
                | "github_event"
                | "github_context"
        )
    ) || (event["kind"] == "acp" && event["data"]["sessionUpdate"] == "notice")
    {
        return true;
    }
    if n <= *seq {
        return false;
    }
    *seq = n;
    true
}
async fn event_socket(socket: WebSocket, s: Arc<Session>, after: Option<u64>, gzip: bool) {
    let mut rx = s.tx.subscribe();
    let (mut sink, mut stream) = socket.split();
    let snapshot = s.browser_snapshot(after);
    let mut seq = snapshot["seq"].as_u64().unwrap_or(0);
    if sink
        .send(socket_message(&snapshot, gzip).await)
        .await
        .is_err()
    {
        return;
    }
    loop {
        tokio::select! {
            next=rx.recv()=>{
                let event=match next {Ok(event)=>event,Err(broadcast::error::RecvError::Lagged(_))=>s.browser_snapshot(None),Err(_)=>break};
                if should_forward_event(&event, &mut seq) {
                    let closed = event["kind"] == "status"
                        && (event["data"]["status"] == "closed"
                            || event["data"]["status"] == "suspended");
                    if sink.send(socket_message(&event, gzip).await).await.is_err() {
                        break;
                    }
                    if closed {
                        let _ = sink.send(Message::Close(None)).await;
                        break;
                    }
                }
            }
            incoming=stream.next()=>match incoming {
                Some(Ok(Message::Ping(data)))=>{if sink.send(Message::Pong(data)).await.is_err(){break;}}
                Some(Ok(Message::Close(_)))|None|Some(Err(_))=>break,
                _=>{}
            }
        }
    }
}
#[derive(Deserialize)]
struct FileQuery {
    path: String,
    download: Option<bool>,
}
async fn file(
    State(app): State<App>,
    Path(id): Path<String>,
    Query(req): Query<FileQuery>,
) -> Result<Response, (StatusCode, String)> {
    let s = session(&app, &id)?;
    let cwd = s.cwd().to_string_lossy().into_owned();
    workspace::serve_file(&app, &s.host_id, &cwd, &req.path, req.download, true).await
}

#[derive(Deserialize)]
struct Markdown {
    text: String,
    #[serde(default, rename = "replyBlocks")]
    reply_blocks: bool,
    #[serde(default)]
    user: bool,
    /// Agent messages name their session so its `chat.agent` formatters apply.
    #[serde(default, rename = "sessionId")]
    session_id: Option<String>,
}
/// Renders one message, applying its session's `chat.agent` (or user) formatters.
/// Blocking: formatters run scripts. A formatter that panics leaves the text as written.
fn render_message(app: &App, req: Markdown) -> Value {
    let session = req
        .session_id
        .as_deref()
        .and_then(|id| app.sessions.lock().unwrap().get(id).cloned());
    let text = match session {
        Some(s) => {
            let apply = if req.user {
                chat::apply_user_in_session
            } else {
                chat::apply_in_session
            };
            std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                apply(
                    &app.scripts,
                    &s.id,
                    &s.provider,
                    &s.cwd().to_string_lossy(),
                    &req.text,
                )
            }))
            .unwrap_or_else(|_| req.text.clone())
        }
        None => req.text,
    };
    let marker = format!("awmermaid-{}", &Uuid::new_v4().simple().to_string()[..16]);
    if !req.reply_blocks {
        return json!({"html":render_markdown_with_marker(&text, &marker), "mermaidClass":format!("language-{marker}")});
    }
    let (html, blocks) = render_reply_markdown_with_marker(&text, &marker);
    json!({"html":html, "blocks":blocks, "replyClass":format!("awreply-{marker}"), "mermaidClass":format!("language-{marker}")})
}
async fn markdown(State(app): State<App>, Json(req): Json<Markdown>) -> ApiResult {
    tokio::task::spawn_blocking(move || Json(render_message(&app, req)))
        .await
        .map_err(|_| {
            fail(
                StatusCode::INTERNAL_SERVER_ERROR,
                "Markdown rendering failed",
            )
        })
}
#[derive(Deserialize)]
struct MarkdownBatch {
    items: Vec<Markdown>,
}
/// Most messages rendered in one batch request.
const MARKDOWN_BATCH: usize = 200;
/// Opening a transcript renders every message; one round trip serves them all.
async fn markdown_batch(State(app): State<App>, Json(req): Json<MarkdownBatch>) -> ApiResult {
    if req.items.len() > MARKDOWN_BATCH {
        return Err(fail(
            StatusCode::BAD_REQUEST,
            format!("At most {MARKDOWN_BATCH} messages per batch"),
        ));
    }
    tokio::task::spawn_blocking(move || {
        let results: Vec<Value> = req
            .items
            .into_iter()
            .map(|item| render_message(&app, item))
            .collect();
        Json(json!({ "results": results }))
    })
    .await
    .map_err(|_| {
        fail(
            StatusCode::INTERNAL_SERVER_ERROR,
            "Markdown rendering failed",
        )
    })
}
#[derive(Deserialize)]
struct UserFormat {
    text: String,
}
/// `chat.user` formatting of a user message. Each line a formatter rewrote is
/// sanitized HTML; null lines are shown as typed. `lines` is null when no
/// `chat.user` formatter is enabled.
async fn format_user(
    State(app): State<App>,
    Path(id): Path<String>,
    Json(req): Json<UserFormat>,
) -> ApiResult {
    let s = session(&app, &id)?;
    let hub = app.scripts.clone();
    let (provider, cwd) = (s.provider.clone(), s.cwd().to_string_lossy().into_owned());
    let lines = tokio::task::spawn_blocking(move || {
        chat::format_in_session(&hub, Some(&s.id), "chat.user", &provider, &cwd, &req.text)
    })
    .await
    .unwrap_or(None)
    .map(|lines| {
        lines
            .into_iter()
            .map(|line| line.map(|markdown| inline_html(&markdown)))
            .collect::<Vec<_>>()
    });
    Ok(Json(json!({ "lines": lines })))
}
#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn new_goose_sessions_distinguish_omitted_profile_from_host_environment() {
        for (extra, expected) in [
            (json!({}), Some("saved")),
            (json!({"modelProvider":null}), None),
            (json!({"modelProvider":"explicit"}), Some("explicit")),
        ] {
            let mut input = json!({"provider":"goose","cwd":"/tmp"});
            input
                .as_object_mut()
                .unwrap()
                .extend(extra.as_object().unwrap().clone());
            let mut request: Create = serde_json::from_value(input).unwrap();
            request
                .apply_default_model_provider(Some("saved"), false, |_, _| Ok(()))
                .unwrap();
            assert_eq!(request.model_provider.as_deref(), expected);
        }
        assert!(
            serde_json::from_value::<Create>(json!({
                "provider":"goose","cwd":"/tmp","modelProvider":42
            }))
            .is_err()
        );
        for (provider, routed, external) in [
            ("claude-rust", false, false),
            ("goose", true, false),
            ("goose", false, true),
        ] {
            let mut request = Create {
                provider: provider.into(),
                external_id: external.then(|| "imported".into()),
                ..Default::default()
            };
            request
                .apply_default_model_provider(Some("saved"), routed, |_, _| Ok(()))
                .unwrap();
            assert!(request.model_provider.is_none());
        }
        let mut internal = Create {
            provider: "goose".into(),
            model_provider: Some("internal".into()),
            ..Default::default()
        };
        internal
            .apply_default_model_provider(Some("saved"), false, |_, _| Ok(()))
            .unwrap();
        assert_eq!(internal.model_provider.as_deref(), Some("internal"));
    }

    #[test]
    fn remote_host_unavailable_default_falls_back_without_its_saved_model() {
        // The saved global profile is local-only; another profile is available
        // on the remote host. Exercise the same authorization boundary as create.
        let authorize = |id: &str, host: &str| {
            if (id == "saved" && host == "local") || (id == "remote" && host == "remote-host") {
                Ok(())
            } else {
                Err("This provider is not available on this host".to_owned())
            }
        };
        let saved_model = "saved-profile-model".to_owned();
        for (choice, explicit_model, expected_profile, expected_model, denied) in [
            (json!({}), None, None, None, false),
            (
                json!({}),
                Some("requested-model"),
                None,
                Some("requested-model"),
                false,
            ),
            (json!({"modelProvider": null}), None, None, None, false),
            (
                json!({"modelProvider": null}),
                Some("requested-model"),
                None,
                Some("requested-model"),
                false,
            ),
            (
                json!({"modelProvider": "remote"}),
                None,
                Some("remote"),
                Some("remote-profile-model"),
                false,
            ),
            (
                json!({"modelProvider": "remote"}),
                Some("requested-model"),
                Some("remote"),
                Some("requested-model"),
                false,
            ),
            (
                json!({"modelProvider": "saved"}),
                None,
                Some("saved"),
                None,
                true,
            ),
            (
                json!({"modelProvider": "saved"}),
                Some("requested-model"),
                Some("saved"),
                None,
                true,
            ),
        ] {
            let mut input = json!({"provider":"goose", "cwd":"/tmp", "hostId":"remote-host", "model":explicit_model});
            input
                .as_object_mut()
                .unwrap()
                .extend(choice.as_object().unwrap().clone());
            let mut request: Create = serde_json::from_value(input).unwrap();
            let result = request.apply_default_model_provider(Some("saved"), false, authorize);
            assert_eq!(request.model_provider.as_deref(), expected_profile);
            if denied {
                assert_eq!(
                    result.unwrap_err(),
                    "This provider is not available on this host"
                );
                continue;
            }
            result.unwrap();
            let profile = request
                .model_provider
                .as_ref()
                .map(|_| json!({"defaultModel":"remote-profile-model"}));
            assert_eq!(
                initial_session_model(
                    request.model,
                    profile.as_ref(),
                    Some(&saved_model),
                    request.model_provider.as_deref(),
                    Some("saved")
                )
                .as_deref(),
                expected_model,
            );
        }
        // The global default still applies where it is authorized.
        let mut local: Create =
            serde_json::from_value(json!({"provider":"goose", "cwd":"/tmp"})).unwrap();
        local
            .apply_default_model_provider(Some("saved"), false, authorize)
            .unwrap();
        assert_eq!(local.model_provider.as_deref(), Some("saved"));
    }

    #[test]
    fn saved_model_applies_only_to_the_matching_provider_selection() {
        let profile = json!({"defaultModel":"profile-model"});
        let saved_model = "saved-model".to_owned();
        for (selected, saved, expected) in [
            (Some("saved"), Some("saved"), Some("saved-model")),
            (Some("other"), Some("saved"), Some("profile-model")),
            (Some("other"), None, Some("profile-model")),
            (None, None, Some("saved-model")),
            (None, Some("saved"), None),
        ] {
            let selected_profile = selected.map(|_| &profile);
            assert_eq!(
                initial_session_model(None, selected_profile, Some(&saved_model), selected, saved)
                    .as_deref(),
                expected
            );
            assert_eq!(
                initial_session_model(
                    Some("explicit".into()),
                    selected_profile,
                    Some(&saved_model),
                    selected,
                    saved
                )
                .as_deref(),
                Some("explicit")
            );
        }
        assert_eq!(
            initial_session_model(None, Some(&profile), None, Some("saved"), Some("saved"))
                .as_deref(),
            Some("profile-model")
        );
        assert_eq!(
            initial_session_model(Some(String::new()), None, Some(&saved_model), None, None),
            None
        );
    }

    #[test]
    fn project_request_ticket_opt_in_is_optional_and_camel_case() {
        for (value, expected) in [
            (json!({"name":"Rename"}), None),
            (json!({"name":"Enabled","tasksEnabled":true}), Some(true)),
            (json!({"name":"Disabled","tasksEnabled":false}), Some(false)),
        ] {
            let request: ProjectName = serde_json::from_value(value).unwrap();
            assert_eq!(request.tasks_enabled, expected);
        }
        assert!(
            serde_json::from_value::<ProjectName>(json!({"name":"Bad","tasks_enabled":true}))
                .is_err()
        );
        assert!(
            serde_json::from_value::<ProjectName>(json!({"name":"Bad","tasksEnabled":"true"}))
                .is_err()
        );
    }
    #[test]
    fn agent_sessions_use_project_role_without_inheriting_controller_grants() {
        let participant = initial_agent_access(None, communication::Role::Participant)
            .expect("participant role should be materialized");
        assert!(participant.communicate);
        assert!(!participant.start_sessions);
        assert!(!participant.prompt_sessions);
        assert!(!participant.cancel_sessions);
        assert!(!participant.run_automations);
        assert!(!participant.restart_service);

        let coordinator = initial_agent_access(None, communication::Role::Coordinator)
            .expect("explicit project coordinator role should be materialized");
        assert!(coordinator.start_sessions);
        assert!(coordinator.archive_sessions);
        assert!(!coordinator.restart_service);

        let off = initial_agent_access(None, communication::Role::Off)
            .expect("off role should be materialized");
        assert!(!off.enabled());
        let preserved = initial_agent_access(
            Some(communication::Access::default()),
            communication::Role::Coordinator,
        )
        .expect("explicit access should win over defaults");
        assert!(!preserved.enabled());
    }

    #[test]
    fn host_checks_follow_bind_address() {
        let local = "127.0.0.1".parse().unwrap();
        let network = "0.0.0.0".parse().unwrap();
        assert!(allowed_host("127.0.0.1:4317", local, 4317, false));
        assert!(!allowed_host("agentbox:4317", local, 4317, false));
        assert!(allowed_host("localhost:5555", local, 4317, false));
        assert!(allowed_host("127.0.0.1:5555", local, 4317, false));
        assert!(!allowed_host("localhost.evil:5555", local, 4317, false));
        assert!(allowed_host("agentbox:4317", network, 4317, false));
        assert!(allowed_host("100.64.1.2:4317", network, 4317, false));
        assert!(!allowed_host("agentbox:9999", network, 4317, false));
        assert!(!allowed_host("", network, 4317, false));
        assert!(allowed_host("agentbox", network, 443, true));
        assert!(!allowed_host("agentbox", network, 443, false));
    }

    #[test]
    fn unsequenced_acp_notices_forward_over_event_socket_without_clobbering_seq() {
        let mut seq = 5;
        let notice = json!({"kind":"acp","data":{"sessionUpdate":"notice","_noticeId":"n1","severity":"warning","title":"2 MCP servers unavailable"}});
        assert!(should_forward_event(&notice, &mut seq));
        assert_eq!(seq, 5);

        let stale_acp =
            json!({"seq":5,"kind":"acp","data":{"sessionUpdate":"agent_message_chunk"}});
        assert!(!should_forward_event(&stale_acp, &mut seq));

        let next_acp = json!({"seq":6,"kind":"acp","data":{"sessionUpdate":"agent_message_chunk"}});
        assert!(should_forward_event(&next_acp, &mut seq));
        assert_eq!(seq, 6);
    }

    #[test]
    fn suspended_or_inactive_sessions_do_not_accept_live_notices() {
        let mut data: SessionData = serde_json::from_value(json!({
            "status":"running","seq":0,"requests":[],"models":null,
            "available_commands":[],"turn_active":false
        }))
        .unwrap();
        assert!(accepts_live_notice(&data));
        data.lifecycle.suspended = true;
        assert!(!accepts_live_notice(&data));
        data.lifecycle.suspended = false;
        for inactive in ["suspended", "closed", "error"] {
            data.status = inactive.into();
            assert!(!accepts_live_notice(&data), "{inactive}");
        }
    }

    struct PairTestFixture {
        app: App,
        root: PathBuf,
    }
    impl Drop for PairTestFixture {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.root);
        }
    }
    impl PairTestFixture {
        fn new() -> Self {
            let root =
                std::env::temp_dir().join(format!("pair-session-{}", uuid::Uuid::new_v4()));
            std::fs::create_dir_all(&root).unwrap();
            let root = root.canonicalize().unwrap();
            let store = Arc::new(Mutex::new(
                store::Store::open(&root.join("db.sqlite3")).unwrap(),
            ));
            let catalog = Arc::new(Mutex::new(
                Catalog::open(root.join("catalog.json")).unwrap(),
            ));
            let app = App {
                sessions: Default::default(),
                roots: Arc::new(vec![root.clone()]),
                port: 4519,
                bind: "127.0.0.1".parse().unwrap(),
                catalog: catalog.clone(),
                discovery: Arc::new(tokio::sync::Semaphore::new(1)),
                store,
                run_lock: Default::default(),
                workspace_lock: Default::default(),
                communication_lock: Default::default(),
                mcp_endpoint: "127.0.0.1:4519".parse().unwrap(),
                restart: Arc::new(service_restart::Manager::new()),
                notifications: notifications::Hub::new(catalog),
                hosts: hosts::Hosts::new(),
                host_usage: Arc::default(),
                account_quota: Arc::default(),
                router: Arc::default(),
                github: Arc::default(),
                web_auth: Default::default(),
                scripts: agentworks_scripting::Hub::empty(),
            };
            service_restart::initialize(&app).unwrap();
            Self { app, root }
        }
        fn project(&self, name: &str) -> String {
            let mut catalog = self.app.catalog.lock().unwrap();
            let p = catalog.project(None, name, None).unwrap();
            p.id
        }
        fn session(
            &self,
            id: &str,
            project_id: Option<&str>,
            access: Option<communication::Access>,
        ) -> Arc<Session> {
            let mut d: SessionData = serde_json::from_value(json!({
                "status":"suspended","seq":0,"requests":[],"models":null,
                "available_commands":[],"turn_active":false
            }))
            .unwrap();
            d.project_id = project_id.map(str::to_owned);
            d.lifecycle.suspended = true;
            let meta = store::Metadata {
                id: id.into(),
                provider: "demo".into(),
                cwd: self.root.clone(),
                title: id.into(),
                initial_model: None,
                created: 1,
                host_id: "local".into(),
                location_id: "loc".into(),
            };
            self.app
                .store
                .lock()
                .unwrap()
                .insert(&meta, &d, access.as_ref(), None)
                .unwrap();
            let s = Arc::new(Session {
                id: id.into(),
                provider: "demo".into(),
                title: id.into(),
                initial_model: None,
                created: 1,
                host_id: "local".into(),
                place: Place::at(self.root.clone(), "loc".into()),
                data: Mutex::new(d),
                tx: broadcast::channel(16).0,
                commands: Mutex::new(None),
                store: self.app.store.clone(),
                approvals: Default::default(),
                worker: Default::default(),
                mcp_endpoint: self.app.mcp_endpoint,
                mcp_token: Mutex::new("tok".into()),
                mcp_refresh_pending: Default::default(),
                mcp_upstreams: Default::default(),
                fresh_environment: Default::default(),
                notifications: self.app.notifications.clone(),
                scripts: self.app.scripts.clone(),
                account_quota: self.app.account_quota.clone(),
            });
            self.app
                .sessions
                .lock()
                .unwrap()
                .insert(id.into(), s.clone());
            s
        }
    }

    #[tokio::test]
    async fn pair_session_links_both_sides_isolates_child_and_couples_lifecycle() {
        let f = PairTestFixture::new();
        let proj_a = f.project("Alpha");
        let proj_b = f.project("Beta");
        // Parent starts with communication Off to verify pair-only communication still works.
        let parent = f.session("parent", Some(&proj_a), Some(communication::Role::Off.access()));
        let peer = f.session(
            "peer",
            Some(&proj_a),
            Some(communication::Role::Participant.access()),
        );
        let coordinator = f.session(
            "coord",
            Some(&proj_a),
            Some(communication::Role::Coordinator.access()),
        );
        let orch = f.session("orch", None, Some(communication::Role::Coordinator.access()));
        f.app.catalog.lock().unwrap().set_orchestrator(Some("orch".into())).unwrap();

        // Orchestrator cannot be paired.
        let err = pair_session(
            State(f.app.clone()),
            Path("orch".into()),
            Json(serde_json::from_value(json!({
                "provider":"demo","requestId":"r-orch"
            })).unwrap()),
        )
        .await
        .unwrap_err();
        assert_eq!(err.0, StatusCode::CONFLICT);

        // Create pair on parent.
        let Json(created) = pair_session(
            State(f.app.clone()),
            Path("parent".into()),
            Json(serde_json::from_value(json!({
                "provider":"demo","reason":"Review auth edits","requestId":"r-1"
            })).unwrap()),
        )
        .await
        .unwrap();
        let child_id = created["id"].as_str().unwrap().to_owned();
        let child = session(&f.app, &child_id).unwrap();
        assert_eq!(created["cwd"], f.root.to_string_lossy().as_ref());
        assert_eq!(created["projectId"], proj_a);
        assert_eq!(created["pair"]["partnerId"], "parent");
        assert_eq!(created["pair"]["role"], "child");

        // Parent received the pair link and carried_context note.
        {
            let pd = parent.data.lock().unwrap();
            assert_eq!(
                pd.pair,
                Some(PairMeta {
                    partner_id: child_id.clone(),
                    role: PairRole::Parent,
                })
            );
            let ctx = pd.carried_context.as_deref().unwrap();
            assert!(ctx.contains(&child_id));
            assert!(ctx.contains("Review auth edits"));
        }

        // Idempotent retry returns the same child.
        let Json(retry) = pair_session(
            State(f.app.clone()),
            Path("parent".into()),
            Json(serde_json::from_value(json!({
                "provider":"demo","reason":"Review auth edits","requestId":"r-1"
            })).unwrap()),
        )
        .await
        .unwrap();
        assert_eq!(retry["id"], child_id);

        // 1:1 limit: neither parent nor child can be paired again.
        for target in ["parent", child_id.as_str()] {
            let err = pair_session(
                State(f.app.clone()),
                Path(target.into()),
                Json(serde_json::from_value(json!({
                    "provider":"demo","requestId":format!("r-again-{target}")
                })).unwrap()),
            )
            .await
            .unwrap_err();
            assert_eq!(err.0, StatusCode::CONFLICT);
        }

        // Discovery isolation: child sees only parent; peer/coord/orch never see child; parent sees child.
        let child_peers = communication::peers(&f.app, &child).unwrap();
        let child_peer_ids: Vec<_> = child_peers["sessions"]
            .as_array()
            .unwrap()
            .iter()
            .map(|s| s["id"].as_str().unwrap())
            .collect();
        assert_eq!(child_peer_ids, ["parent"]);
        assert!(child_peers["orchestrator"].is_null());

        for third_party in [&peer, &coordinator, &orch] {
            let listed = communication::peers(&f.app, third_party).unwrap();
            assert!(
                !listed["sessions"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .any(|s| s["id"] == child_id),
                "third party {} should not see pair child",
                third_party.id
            );
        }
        let parent_peers = communication::peers(&f.app, &parent).unwrap();
        assert_eq!(
            parent_peers["sessions"]
                .as_array()
                .unwrap()
                .iter()
                .map(|s| s["id"].as_str().unwrap())
                .collect::<Vec<_>>(),
            vec![child_id.as_str()]
        );

        // Messaging isolation: third parties cannot message child; child cannot message third parties.
        for third_party in [&peer, &coordinator, &orch] {
            let err = communication::send(
                &f.app,
                third_party,
                serde_json::from_value(json!({
                    "recipient": child_id, "text": "hi", "requestId": format!("m-{}", third_party.id)
                }))
                .unwrap(),
            )
            .unwrap_err();
            assert_eq!(err.0, StatusCode::FORBIDDEN);
            let err = communication::send(
                &f.app,
                &child,
                serde_json::from_value(json!({
                    "recipient": third_party.id, "text": "hi", "requestId": format!("c-{}", third_party.id)
                }))
                .unwrap(),
            )
            .unwrap_err();
            assert_eq!(err.0, StatusCode::FORBIDDEN);
        }

        // Parent <-> child messaging succeeds even with parent general communication Off.
        communication::send(
            &f.app,
            &parent,
            serde_json::from_value(json!({
                "recipient": child_id, "text": "please review", "requestId": "p-to-c"
            }))
            .unwrap(),
        )
        .unwrap();
        communication::send(
            &f.app,
            &child,
            serde_json::from_value(json!({
                "recipient": "parent", "text": "looks good", "requestId": "c-to-p"
            }))
            .unwrap(),
        )
        .unwrap();

        // Child cannot be elevated to coordinator.
        let err = communication::set_access(
            State(f.app.clone()),
            Path(child_id.clone()),
            Json(communication::Role::Coordinator.access()),
        )
        .await
        .unwrap_err();
        assert_eq!(err.0, StatusCode::CONFLICT);

        // Project move keeps both together.
        let _ = assign_project(
            State(f.app.clone()),
            Path(child_id.clone()),
            Json(ProjectChoice {
                project_id: Some(proj_b.clone()),
            }),
        )
        .await
        .unwrap();
        assert_eq!(parent.data.lock().unwrap().project_id.as_deref(), Some(proj_b.as_str()));
        assert_eq!(child.data.lock().unwrap().project_id.as_deref(), Some(proj_b.as_str()));

        // Archiving refuses if either side is mid-turn.
        parent.data.lock().unwrap().turn_active = true;
        let err = lifecycle::update(
            State(f.app.clone()),
            Path(child_id.clone()),
            Json(lifecycle::Update::archive()),
        )
        .await
        .unwrap_err();
        assert_eq!(err.0, StatusCode::CONFLICT);
        assert!(!child.data.lock().unwrap().lifecycle.archived);
        parent.data.lock().unwrap().turn_active = false;

        // Archiving child archives both; unarchiving parent restores both.
        let _ = lifecycle::update(
            State(f.app.clone()),
            Path(child_id.clone()),
            Json(lifecycle::Update::archive()),
        )
        .await
        .unwrap();
        assert!(parent.data.lock().unwrap().lifecycle.archived);
        assert!(child.data.lock().unwrap().lifecycle.archived);

        let _ = lifecycle::update(
            State(f.app.clone()),
            Path("parent".into()),
            Json(serde_json::from_value(json!({"archived":false})).unwrap()),
        )
        .await
        .unwrap();
        assert!(!parent.data.lock().unwrap().lifecycle.archived);
        assert!(!child.data.lock().unwrap().lifecycle.archived);

        // Deleting child unlinks parent cleanly.
        {
            let _gate = f.app.communication_lock.lock().await;
            let _run = f.app.run_lock.lock().await;
            delete_session_locked(&f.app, &child).await.unwrap();
        }
        assert!(parent.data.lock().unwrap().pair.is_none());
    }

    #[tokio::test]
    async fn pair_session_rejects_mismatched_cwd_and_rolls_back_on_parent_save_failure() {
        let f = PairTestFixture::new();
        let other_dir = f.root.join("other-dir");
        std::fs::create_dir(&other_dir).unwrap();
        let parent = f.session("parent", None, None);

        // Mismatched cwd must be rejected rather than creating a pair in another directory.
        let err = pair_session(
            State(f.app.clone()),
            Path("parent".into()),
            Json(serde_json::from_value(json!({
                "provider":"demo","cwd":other_dir,"requestId":"r-bad-cwd"
            })).unwrap()),
        )
        .await
        .unwrap_err();
        assert_eq!(err.0, StatusCode::BAD_REQUEST);
        assert!(parent.data.lock().unwrap().pair.is_none());
        assert_eq!(f.app.sessions.lock().unwrap().len(), 1);

        // Simulate a persistence failure when updating the parent row in SQLite.
        f.app
            .store
            .lock()
            .unwrap()
            .test_connection()
            .execute_batch(
                "CREATE TRIGGER fail_parent_pair_update BEFORE UPDATE ON sessions \
                 WHEN NEW.id = 'parent' BEGIN SELECT RAISE(FAIL, 'disk full'); END;",
            )
            .unwrap();
        let err = pair_session(
            State(f.app.clone()),
            Path("parent".into()),
            Json(serde_json::from_value(json!({
                "provider":"demo","reason":"Should roll back","requestId":"r-fail-parent"
            })).unwrap()),
        )
        .await
        .unwrap_err();
        assert_eq!(err.0, StatusCode::INSUFFICIENT_STORAGE);

        // Neither memory nor SQLite retains any child session or partial pair link.
        assert_eq!(f.app.sessions.lock().unwrap().len(), 1);
        assert!(parent.data.lock().unwrap().pair.is_none());
        assert!(parent.data.lock().unwrap().carried_context.is_none());
        let row_count: i64 = f
            .app
            .store
            .lock()
            .unwrap()
            .test_connection()
            .query_row("SELECT COUNT(*) FROM sessions", [], |r| r.get(0))
            .unwrap();
        assert_eq!(row_count, 1);
        let stored_state: String = f
            .app
            .store
            .lock()
            .unwrap()
            .test_connection()
            .query_row("SELECT state FROM sessions WHERE id='parent'", [], |r| {
                r.get(0)
            })
            .unwrap();
        let parsed_parent: SessionData = serde_json::from_str(&stored_state).unwrap();
        assert!(parsed_parent.pair.is_none());
        assert!(parsed_parent.carried_context.is_none());
    }
}
