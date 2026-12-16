//! The harness as an ACP v1 agent on stdio: `agentworks harness-acp`.
//!
//! Sessions are history files under `<home>/sessions`; loading one replays
//! it as session updates. Model and reasoning effort are session config
//! options. The model list comes from the Rig catalog: providers with a key
//! in the environment, plus the ChatGPT plan's models when Agentworks manages
//! a ChatGPT sign-in for this session (a `chatgpt_codex` model provider), in
//! which case each turn asks the client for a fresh access token.
use crate::{
    agent::{AGENT, Agent, Error as TurnError, Meter, SYSTEM_PROMPT, Update},
    history::{History, Item, Part},
    mcp::McpServers,
    project::{Homes, Project},
    provider::{self, Connection, Effort, Event, Finish, ModelInfo, ResponseObserver, RigModel},
    quota::Quota,
    tasks::{Event as TaskEvent, Tasks},
    tools::{self, Tools},
};
use agent_client_protocol::{
    Agent as AgentRole, Client, ConnectionTo, Error, Stdio, UntypedMessage,
};
use serde_json::{Value, json};
use std::{
    collections::{HashMap, HashSet},
    path::{Path, PathBuf},
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering},
    },
};
use tokio::sync::{Mutex as AsyncMutex, mpsc, oneshot};

type Result<T> = std::result::Result<T, Error>;

/// `agentworks_runtime::codex_auth::TOKEN_METHOD`, named here so the harness
/// does not depend on the runtime crate.
const TOKEN_METHOD: &str = "_agentworks/codex/token";
const EFFORTS: [(&str, &str); 5] = [
    ("default", "Model default"),
    ("low", "Low"),
    ("medium", "Medium"),
    ("high", "High"),
    ("max", "Max"),
];

fn failure(message: impl ToString) -> Error {
    Error::internal_error().data(message.to_string())
}

fn invalid(message: impl ToString) -> Error {
    Error::invalid_params().data(message.to_string())
}

fn message(method: &str, params: Value) -> UntypedMessage {
    UntypedMessage {
        method: method.into(),
        params,
    }
}

fn field<'a>(params: &'a Value, key: &str) -> Result<&'a str> {
    params[key]
        .as_str()
        .ok_or_else(|| invalid(format!("Missing {key}")))
}

/// How this process reaches models.
#[derive(Clone, Debug)]
pub struct Settings {
    /// Where session histories are kept.
    pub home: PathBuf,
    /// Agentworks hands out ChatGPT access tokens on request.
    pub managed_chatgpt: bool,
    /// The model new sessions start on, when available.
    pub default_model: Option<String>,
    /// A model provider profile this harness cannot use yet.
    pub unsupported_profile: Option<String>,
    /// An OpenAI-compatible endpoint profile.
    pub endpoint: Option<Endpoint>,
}

/// An OpenAI-compatible endpoint from a model provider profile.
#[derive(Clone, Debug)]
pub struct Endpoint {
    pub base_url: String,
    pub api_key: Option<String>,
}

impl Settings {
    /// From the environment Agentworks starts the harness with.
    pub fn from_env() -> Self {
        let var = |name: &str| std::env::var(name).ok().filter(|v| !v.is_empty());
        // Agentworks applies a model provider profile as Goose settings.
        let profile = var("GOOSE_PROVIDER");
        let managed_chatgpt = var("AGENTWORKS_CODEX_MANAGED").as_deref() == Some("1")
            && profile.as_deref() == Some("chatgpt_codex");
        // An OpenAI-compatible profile names its endpoint.
        let endpoint = var("OPENAI_BASE_URL")
            .filter(|_| profile.as_deref() == Some("openai"))
            .map(|base_url| Endpoint {
                base_url,
                api_key: var("OPENAI_API_KEY"),
            });
        let unsupported_profile = profile
            .filter(|kind| kind != "chatgpt_codex" && !(kind == "openai" && endpoint.is_some()));
        let profile_model = var("GOOSE_MODEL").filter(|_| managed_chatgpt || endpoint.is_some());
        let home = var("AGENTWORKS_HARNESS_HOME")
            .map(PathBuf::from)
            .or_else(|| {
                var("HOME")
                    .or_else(|| var("USERPROFILE"))
                    .map(|home| PathBuf::from(home).join(".agentworks-harness"))
            })
            .unwrap_or_else(|| PathBuf::from(".agentworks-harness"));
        Self {
            home,
            managed_chatgpt,
            default_model: var("AGENTWORKS_HARNESS_MODEL").or(profile_model),
            unsupported_profile,
            endpoint,
        }
    }
}

struct Session {
    cwd: PathBuf,
    /// The servers the client gave the session.
    mcp: Arc<McpServers>,
    /// Problems to show at the start of the next prompt.
    notices: Mutex<Vec<String>>,
    /// Background work; it outlives turns but not the session.
    tasks: Arc<Tasks>,
    /// Keeps task updates behind the tool call that started their task.
    gate: Arc<Mutex<CallGate>>,
    state: AsyncMutex<State>,
    /// Set while a prompt runs; `session/cancel` fires it.
    cancel: Mutex<Option<oneshot::Sender<()>>>,
}

/// Instructions the client gives the session, such as an Agentworks role.
#[derive(Clone, Debug, PartialEq)]
enum Instructions {
    /// Added after the harness's own system prompt.
    Append(String),
    /// Used instead of it.
    Override(String),
}

impl Instructions {
    /// `systemPrompt` of a new or load request; absent is `None`.
    fn parse(value: &Value) -> Result<Option<Self>> {
        if value.is_null() {
            return Ok(None);
        }
        let mut text = Vec::new();
        for block in value["content"].as_array().into_iter().flatten() {
            match block["type"].as_str() {
                Some("text") => text.push(block["text"].as_str().unwrap_or_default()),
                _ => return Err(invalid("A system prompt may only hold text")),
            }
        }
        let text = text.join("\n\n");
        match value["mode"].as_str().unwrap_or("append") {
            "append" => Ok(Some(Self::Append(text))),
            "override" => Ok(Some(Self::Override(text))),
            other => Err(invalid(format!("Unknown system prompt mode {other}"))),
        }
    }

    /// The harness's prompt with the working directory and project's section,
    /// then the client's instructions; an override replaces all of it.
    fn system_prompt(instructions: Option<&Self>, project: &Project, cwd: &Path) -> String {
        let base = format!(
            "{SYSTEM_PROMPT}\n\nWorking directory: {}{}",
            cwd.display(),
            project.prompt_section()
        );
        match instructions {
            None => base,
            Some(Self::Append(text)) => format!("{base}\n\n{text}"),
            Some(Self::Override(text)) => text.clone(),
        }
    }
}

struct State {
    history: History,
    /// Instruction files and skills, read when the session opened.
    project: Project,
    instructions: Option<Instructions>,
    /// The model option's value; see [`ModelInfo::value`].
    model: String,
    effort: Option<Effort>,
    meter: Meter,
}

struct Server {
    settings: Settings,
    /// The client takes AIR `asyncTasks` updates.
    async_tasks: AtomicBool,
    /// The client shows live terminal output (`terminal_output_delta`).
    terminal: AtomicBool,
    /// ChatGPT subscription limits seen in replies; one account per process.
    quota: Arc<Mutex<Quota>>,
    models: Vec<ModelInfo>,
    sessions: Mutex<HashMap<String, Arc<Session>>>,
}

impl Server {
    fn sessions_dir(&self) -> PathBuf {
        self.settings.home.join("sessions")
    }

    fn session(&self, params: &Value) -> Result<Arc<Session>> {
        let id = field(params, "sessionId")?;
        self.sessions
            .lock()
            .unwrap()
            .get(id)
            .cloned()
            .ok_or_else(|| invalid(format!("Unknown session {id}")))
    }

    fn default_model(&self) -> Result<String> {
        if let Some(kind) = &self.settings.unsupported_profile {
            return Err(failure(format!(
                "The Agentworks harness cannot use `{kind}` model providers yet; choose a \
                 ChatGPT provider or host environment configuration."
            )));
        }
        let wanted = self.settings.default_model.as_deref();
        wanted
            .filter(|w| self.models.iter().any(|m| m.value == *w))
            .or_else(|| self.models.first().map(|m| m.value.as_str()))
            .map(str::to_owned)
            .ok_or_else(|| {
                failure(
                    "No model is available. Choose a ChatGPT model provider for this session, \
                     or set a provider's API key (such as ANTHROPIC_API_KEY) on the host.",
                )
            })
    }

    async fn request(
        &self,
        method: &str,
        params: Value,
        cx: &ConnectionTo<Client>,
    ) -> Result<Value> {
        match method {
            "initialize" => {
                let air = &params["clientCapabilities"]["_meta"]["jetbrains"]["air"];
                let tasks = air["version"].as_u64().is_some_and(|v| v >= 1)
                    && air["capabilities"]
                        .as_array()
                        .is_some_and(|caps| caps.iter().any(|c| c == "asyncTasks"));
                self.async_tasks.store(tasks, Ordering::Relaxed);
                let terminal =
                    params["clientCapabilities"]["_meta"]["terminal_output_delta"] == true;
                self.terminal.store(terminal, Ordering::Relaxed);
                let mut response = self.initialize();
                if tasks {
                    response["_meta"]["jetbrains"] =
                        json!({"air": {"version": 1, "capabilities": ["asyncTasks"]}});
                }
                Ok(response)
            }
            "_session/async_task/stop" => {
                let session = self.session(&params)?;
                let task = field(&params, "asyncTaskId")?;
                Ok(json!({"stopped": session.tasks.stop(task)}))
            }
            "session/new" => self.new_session(&params, cx).await,
            "session/load" => self.load_session(&params, cx).await,
            "session/fork" => self.fork_session(&params, cx).await,
            "session/list" => self.list_sessions(&params),
            "session/prompt" => self.prompt(&params, cx).await,
            "session/set_config_option" => self.set_config_option(&params).await,
            "session/close" => {
                let id = field(&params, "sessionId")?;
                if let Some(session) = self.sessions.lock().unwrap().remove(id) {
                    session.tasks.close();
                    if let Some(cancel) = session.cancel.lock().unwrap().take() {
                        let _ = cancel.send(());
                    }
                }
                Ok(json!({}))
            }
            _ => Err(Error::method_not_found()),
        }
    }

    fn initialize(&self) -> Value {
        json!({
                "protocolVersion": 1,
                "agentCapabilities": {
                    "loadSession": true,
                    "promptCapabilities": {"image": true, "audio": false, "embeddedContext": true},
                    "sessionCapabilities": {"list": {}, "close": {}, "fork": {}, "systemPrompt": {}},
                },
                "agentInfo": {"name": "agentworks-harness", "version": env!("CARGO_PKG_VERSION")},
                "authMethods": [],
        })
    }

    async fn open(
        &self,
        history: History,
        cwd: PathBuf,
        params: &Value,
        cx: &ConnectionTo<Client>,
    ) -> Result<Value> {
        let (mcp, mut notices) = McpServers::connect(&params["mcpServers"], &cwd).await;
        let project = Project::load(&cwd, &Homes::from_env(Some(self.settings.home.clone())));
        notices.extend(project.problems.iter().cloned());
        let commands: Vec<Value> = project
            .skills
            .iter()
            .map(|skill| json!({"name": skill.name, "description": skill.description, "input": {"hint": "what to do"}}))
            .collect();
        // Also refuses a profile this harness cannot use.
        let default = self.default_model()?;
        // The model and effort last chosen, while that model is still offered.
        let (model, effort) = match history.settings() {
            Some((model, effort)) if self.models.iter().any(|m| m.value == model) => {
                (model.to_owned(), effort.and_then(Effort::parse))
            }
            _ => (default, None),
        };
        let state = State {
            history,
            project,
            instructions: Instructions::parse(&params["systemPrompt"])?,
            model,
            effort,
            meter: Meter::new(None),
        };
        let options = config_options(&self.models, &state);
        let id = state.history.id().to_owned();
        let tasks = Tasks::new(self.sessions_dir().join(format!("{id}.tasks")));
        let mut view = TaskView {
            async_tasks: self.async_tasks.load(Ordering::Relaxed),
            terminal: self.terminal.load(Ordering::Relaxed),
            ..TaskView::default()
        };
        let gate = Arc::new(Mutex::new(CallGate::default()));
        if view.async_tasks || view.terminal {
            let (events, mut received) = mpsc::unbounded_channel();
            tasks.subscribe(events);
            let (cx, id, gate) = (cx.clone(), id.clone(), gate.clone());
            tokio::spawn(async move {
                while let Some(event) = received.recv().await {
                    let Some((call, updates)) = view.map(&event) else {
                        continue;
                    };
                    let ended = matches!(event, TaskEvent::State { .. });
                    // Sent under the gate's lock, so a call opening meanwhile
                    // cannot reorder them.
                    let mut gate = gate.lock().unwrap();
                    for update in gate.pass(&call, updates, ended) {
                        if send_update(&cx, &id, update).is_err() {
                            return;
                        }
                    }
                }
            });
        }
        let session = Arc::new(Session {
            cwd,
            mcp: Arc::new(mcp),
            notices: Mutex::new(notices),
            tasks,
            gate,
            state: AsyncMutex::new(state),
            cancel: Mutex::new(None),
        });
        self.sessions.lock().unwrap().insert(id.clone(), session);
        send_update(
            cx,
            &id,
            json!({"sessionUpdate": "available_commands_update", "availableCommands": commands}),
        )?;
        Ok(json!({"sessionId": id, "configOptions": options}))
    }

    async fn new_session(&self, params: &Value, cx: &ConnectionTo<Client>) -> Result<Value> {
        let cwd = absolute_dir(field(params, "cwd")?)?;
        // Make sure a model exists before creating a file for the session.
        self.default_model()?;
        // Reject a bad system prompt before creating a file for the session.
        Instructions::parse(&params["systemPrompt"])?;
        let history = History::create_in(&self.sessions_dir(), &cwd).map_err(failure)?;
        self.open(history, cwd, params, cx).await
    }

    fn history_path(&self, id: &str) -> Result<PathBuf> {
        let valid = !id.is_empty() && id.chars().all(|c| c.is_ascii_alphanumeric() || c == '-');
        if !valid {
            return Err(invalid("Invalid session id"));
        }
        Ok(self.sessions_dir().join(format!("{id}.jsonl")))
    }

    async fn load_session(&self, params: &Value, cx: &ConnectionTo<Client>) -> Result<Value> {
        let id = field(params, "sessionId")?;
        let cwd = absolute_dir(field(params, "cwd")?)?;
        let path = self.history_path(id)?;
        if !path.is_file() {
            return Err(Error::resource_not_found(Some(id.to_owned())));
        }
        let history = History::open(&path).map_err(failure)?;
        if history.cwd().is_some_and(|saved| saved != cwd) {
            return Err(invalid(format!(
                "Session {id} belongs to {}",
                history.cwd().unwrap().display()
            )));
        }
        for item in history.items() {
            for update in replay(item) {
                send_update(cx, id, update)?;
            }
        }
        let mut response = self.open(history, cwd, params, cx).await?;
        response.as_object_mut().unwrap().remove("sessionId");
        Ok(response)
    }

    /// A new session whose history is the parent's up to and including the
    /// reply the client names (`_meta.jetbrains.air.fork.messageId`), or all
    /// of it. The parent is only read.
    async fn fork_session(&self, params: &Value, cx: &ConnectionTo<Client>) -> Result<Value> {
        let source = field(params, "sessionId")?;
        let cwd = absolute_dir(field(params, "cwd")?)?;
        let path = self.history_path(source)?;
        if !path.is_file() {
            return Err(Error::resource_not_found(Some(source.to_owned())));
        }
        let parent = History::open(&path).map_err(failure)?;
        let message = params["_meta"]["jetbrains"]["air"]["fork"]["messageId"].as_str();
        let items = fork_items(parent.items(), message).ok_or_else(|| {
            invalid(format!(
                "Reply {} is not in session {source}",
                message.unwrap_or_default()
            ))
        })?;
        self.default_model()?;
        Instructions::parse(&params["systemPrompt"])?;
        let mut child = History::create_in(&self.sessions_dir(), &cwd).map_err(failure)?;
        for item in items {
            child.push(item.clone()).map_err(failure)?;
        }
        self.open(child, cwd, params, cx).await
    }

    fn list_sessions(&self, params: &Value) -> Result<Value> {
        let cwd = params["cwd"].as_str().map(PathBuf::from);
        let mut found = Vec::new();
        let entries = match std::fs::read_dir(self.sessions_dir()) {
            Ok(entries) => entries,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                return Ok(json!({"sessions": []}));
            }
            Err(error) => return Err(failure(error)),
        };
        for entry in entries.flatten() {
            let path = entry.path();
            if path.extension().is_none_or(|ext| ext != "jsonl") {
                continue;
            }
            // A file that does not read as a history is not listed.
            let Ok(history) = History::open(&path) else {
                continue;
            };
            let Some(session_cwd) = history.cwd() else {
                continue;
            };
            if cwd.as_deref().is_some_and(|wanted| wanted != session_cwd) {
                continue;
            }
            let modified = entry.metadata().and_then(|m| m.modified()).ok();
            let mut info = json!({"sessionId": history.id(), "cwd": session_cwd});
            if let Some(title) = history.title() {
                info["title"] = json!(title);
            }
            found.push((modified, info));
        }
        found.sort_by_key(|entry| std::cmp::Reverse(entry.0));
        Ok(json!({"sessions": found.into_iter().map(|(_, info)| info).collect::<Vec<_>>()}))
    }

    async fn set_config_option(&self, params: &Value) -> Result<Value> {
        let session = self.session(params)?;
        let mut state = session
            .state
            .try_lock()
            .map_err(|_| invalid("Wait for the running prompt to finish"))?;
        let value = field(params, "value")?;
        match field(params, "configId")? {
            "model" => {
                if !self.models.iter().any(|m| m.value == value) {
                    return Err(invalid(format!("Unknown model {value}")));
                }
                state.model = value.to_owned();
            }
            "effort" => {
                state.effort = match value {
                    "default" => None,
                    other => Some(
                        Effort::parse(other)
                            .ok_or_else(|| invalid(format!("Unknown effort {other}")))?,
                    ),
                };
            }
            other => return Err(invalid(format!("Unknown option {other}"))),
        }
        // Remembered for when the session is loaded again.
        let settings = Item::Settings {
            model: state.model.clone(),
            effort: state.effort.map(|e| e.as_str().to_owned()),
        };
        state.history.push(settings).map_err(failure)?;
        Ok(json!({"configOptions": config_options(&self.models, &state)}))
    }

    async fn connect(&self, value: &str, cx: &ConnectionTo<Client>) -> Result<RigModel> {
        let info = self
            .models
            .iter()
            .find(|m| m.value == value)
            .ok_or_else(|| invalid(format!("Unknown model {value}")))?;
        let reference = info.reference.as_str();
        if let (Some(endpoint), Some(model)) = (
            &self.settings.endpoint,
            reference.strip_prefix(provider::ENDPOINT_PREFIX),
        ) {
            return Ok(RigModel::endpoint(
                &endpoint.base_url,
                endpoint.api_key.as_deref(),
                model,
                info.context_window,
            ));
        }
        let mut connection = Connection::default();
        if self.settings.managed_chatgpt && reference.starts_with("chatgpt/") {
            let token = cx
                .send_request(message(TOKEN_METHOD, json!({})))
                .block_task()
                .await
                .map_err(|_| {
                    Error::auth_required()
                        .data("Could not obtain a ChatGPT token. Check the sign-in in Settings → Model providers.")
                })?;
            connection.api_key = token["access_token"].as_str().map(str::to_owned);
            connection.account_id = token["account_id"].as_str().map(str::to_owned);
            if connection.api_key.is_none() {
                return Err(Error::auth_required().data("Agentworks returned no ChatGPT token"));
            }
            let quota = self.quota.clone();
            connection.on_response = Some(ResponseObserver(Arc::new(move |headers| {
                quota.lock().unwrap().observe(headers);
            })));
        }
        RigModel::connect(reference, &connection).map_err(failure)
    }

    async fn prompt(&self, params: &Value, cx: &ConnectionTo<Client>) -> Result<Value> {
        let session = self.session(params)?;
        let id = field(params, "sessionId")?.to_owned();
        let (text, images) = prompt_content(&params["prompt"])?;
        let mut state = session
            .state
            .try_lock()
            .map_err(|_| invalid("A prompt is already running in this session"))?;
        let model = self.connect(&state.model, cx).await?;
        let window = provider::ModelPort::context_window(&model);
        let notices = std::mem::take(&mut *session.notices.lock().unwrap());
        for notice in notices {
            send_update(cx, &id, text_chunk("agent_thought_chunk", &notice))?;
        }
        let (updates, mut received) = mpsc::unbounded_channel();
        let terminal = self.terminal.load(Ordering::Relaxed);
        let mut tools = Tools::new(&session.cwd)
            .with_mcp(session.mcp.clone())
            .with_tasks(session.tasks.clone());
        if terminal {
            // Live output shares the turn's channel, so it arrives between its
            // call's start and its result. Held weakly: the forwarder ends
            // when the turn drops its sender.
            let updates = updates.downgrade();
            tools = tools.with_stream(Arc::new(move |id: &str, stream| {
                if let Some(updates) = updates.upgrade() {
                    let _ = updates.send(Update::Terminal {
                        id: id.to_owned(),
                        stream,
                    });
                }
            }));
        }
        let mut agent = Agent::new(Arc::new(model), tools);
        agent.effort = state.effort;
        agent.system =
            Instructions::system_prompt(state.instructions.as_ref(), &state.project, &session.cwd);
        let text = match state.project.expand(&text) {
            Ok(expanded) => expanded.unwrap_or(text),
            Err(problem) => return Err(failure(problem)),
        };
        agent.meter = std::mem::replace(&mut state.meter, Meter::new(None));
        agent.meter.window = window;

        let forward = {
            let cx = cx.clone();
            let id = id.clone();
            let quota = self.quota.clone();
            let gate = session.gate.clone();
            tokio::spawn(async move {
                let mut message = None;
                // Background calls whose result has not come back yet.
                let mut starting = HashSet::new();
                let mut terminals = Terminals {
                    enabled: terminal,
                    ..Terminals::default()
                };
                while let Some(update) = received.recv().await {
                    if let Update::MessageStart { id } = &update {
                        message = Some(id.clone());
                    }
                    // A background call's task may already have updates waiting:
                    // its `tool_call` goes first, then they do, under the lock.
                    let background = match &update {
                        Update::ToolStart {
                            id,
                            name,
                            arguments,
                        } if arguments["background"] == true
                            && (name == tools::SHELL || name == AGENT) =>
                        {
                            starting.insert(id.clone());
                            Some(id.clone())
                        }
                        // A background call that failed started no task, so
                        // nothing will close it.
                        Update::ToolEnd { id, is_error, .. }
                            if starting.remove(id) && *is_error =>
                        {
                            gate.lock().unwrap().close(id);
                            None
                        }
                        _ => None,
                    };
                    let mut gate = background.as_ref().map(|_| gate.lock().unwrap());
                    for mut update in terminals.map(&update, message.as_deref()) {
                        if update["sessionUpdate"] == "usage_update" {
                            quota.lock().unwrap().attach(&mut update);
                        }
                        if send_update(&cx, &id, update).is_err() {
                            return;
                        }
                    }
                    if let (Some(call), Some(gate)) = (&background, gate.as_mut()) {
                        for update in gate.open(call) {
                            if send_update(&cx, &id, update).is_err() {
                                return;
                            }
                        }
                    }
                }
            })
        };
        let (cancel, cancelled) = oneshot::channel();
        *session.cancel.lock().unwrap() = Some(cancel);
        let state = &mut *state;
        let result = tokio::select! {
            result = agent.turn_with(&mut state.history, text, images, updates) => Some(result),
            _ = cancelled => None,
        };
        session.cancel.lock().unwrap().take();
        state.meter = agent.meter;
        // The turn's sender is gone, so the forwarder drains and ends.
        let _ = forward.await;
        let stop = match result {
            None => "cancelled",
            Some(Ok(end)) => match end.finish {
                Finish::Length => "max_tokens",
                Finish::Stop | Finish::ToolCalls | Finish::Other(_) => "end_turn",
            },
            Some(Err(TurnError::TooManySteps(_))) => "max_turn_requests",
            Some(Err(TurnError::Unsupported(why))) => return Err(invalid(why)),
            Some(Err(error)) => return Err(failure(error)),
        };
        Ok(json!({"stopReason": stop}))
    }
}

fn absolute_dir(cwd: &str) -> Result<PathBuf> {
    let path = PathBuf::from(cwd);
    if !path.is_absolute() {
        return Err(invalid("cwd must be an absolute path"));
    }
    if !path.is_dir() {
        return Err(invalid(format!("{cwd} is not a directory")));
    }
    Ok(path)
}

fn send_update(cx: &ConnectionTo<Client>, id: &str, update: Value) -> Result<()> {
    cx.send_notification(message(
        "session/update",
        json!({"sessionId": id, "update": update}),
    ))
}

/// The most images one prompt may carry.
const MAX_IMAGES: usize = 8;
/// The longest base64 image accepted: about 20 MB of image.
const MAX_IMAGE_BASE64: usize = 27 * 1024 * 1024;

/// The items a fork copies: after the session line, through the reply
/// `message` (the last with that id), or everything when none is named.
/// `None` when the reply is not there.
fn fork_items<'a>(items: &'a [Item], message: Option<&str>) -> Option<&'a [Item]> {
    let Some(message) = message else {
        return Some(&items[1..]);
    };
    let at = items.iter().rposition(
        |item| matches!(item, Item::Assistant { id, .. } if !id.is_empty() && id == message),
    )?;
    Some(&items[1..=at])
}

/// The prompt's text and images. Embedded text resources are inlined; links
/// are passed as references for the model to open.
fn prompt_content(blocks: &Value) -> Result<(String, Vec<Item>)> {
    let blocks = blocks.as_array().ok_or_else(|| invalid("Missing prompt"))?;
    let mut parts = Vec::new();
    let mut images = Vec::new();
    let mut image = |mime: &str, data: Option<&str>| -> Result<()> {
        let data = data
            .filter(|d| !d.is_empty())
            .ok_or_else(|| invalid("Images must be sent as data, not links"))?;
        if !mime.starts_with("image/") {
            return Err(invalid(format!("{mime} is not an image type")));
        }
        if data.len() > MAX_IMAGE_BASE64 {
            return Err(invalid("An image is larger than 20 MB"));
        }
        images.push(Item::Image {
            media_type: mime.to_owned(),
            data: data.to_owned(),
        });
        Ok(())
    };
    for block in blocks {
        match block["type"].as_str() {
            Some("text") => parts.push(block["text"].as_str().unwrap_or_default().to_owned()),
            Some("image") => image(
                block["mimeType"].as_str().unwrap_or_default(),
                block["data"].as_str(),
            )?,
            Some("resource_link") => parts.push(format!(
                "[Attached: {}]",
                block["uri"].as_str().unwrap_or_default()
            )),
            Some("resource") => {
                let resource = &block["resource"];
                let uri = resource["uri"].as_str().unwrap_or_default();
                let mime = resource["mimeType"].as_str().unwrap_or_default();
                match resource["text"].as_str() {
                    Some(text) => parts.push(format!("<file uri=\"{uri}\">\n{text}\n</file>")),
                    None if mime.starts_with("image/") => image(mime, resource["blob"].as_str())?,
                    None => parts.push(format!("[Attached binary resource: {uri}]")),
                }
            }
            Some(other) => {
                return Err(invalid(format!(
                    "This harness does not accept {other} content yet"
                )));
            }
            None => return Err(invalid("A prompt block has no type")),
        }
    }
    if images.len() > MAX_IMAGES {
        return Err(invalid(format!("At most {MAX_IMAGES} images per prompt")));
    }
    let text = parts.join("\n\n");
    if text.trim().is_empty() {
        if images.is_empty() {
            return Err(invalid("The prompt is empty"));
        }
        return Ok(("See the attached image.".to_owned(), images));
    }
    Ok((text, images))
}

fn config_options(models: &[ModelInfo], state: &State) -> Value {
    let effort = state.effort.map_or("default", Effort::as_str);
    json!([
        {
            "id": "model", "name": "Model", "category": "model", "type": "select",
            "currentValue": state.model,
            "options": models.iter().map(|m| json!({"value": m.value, "name": m.name, "description": m.reference})).collect::<Vec<_>>(),
        },
        {
            "id": "effort", "name": "Reasoning effort", "category": "thought_level", "type": "select",
            "currentValue": effort,
            "options": EFFORTS.iter().map(|(value, name)| json!({"value": value, "name": name})).collect::<Vec<_>>(),
        },
    ])
}

fn text_chunk(kind: &str, text: &str) -> Value {
    json!({"sessionUpdate": kind, "content": {"type": "text", "text": text}})
}

fn tool_title(name: &str, arguments: &Value) -> String {
    let command = (name == tools::SHELL)
        .then(|| arguments["command"].as_str())
        .flatten();
    match command {
        Some(command) => {
            let line = command.lines().next().unwrap_or_default();
            match line.char_indices().nth(120) {
                Some((cut, _)) => format!("{}…", &line[..cut]),
                None if command.lines().nth(1).is_some() => format!("{line} …"),
                None => line.to_owned(),
            }
        }
        None if name.starts_with("mcp__") => {
            let rest = &name["mcp__".len()..];
            match rest.split_once("__") {
                Some((server, tool)) => format!("{server} · {tool}"),
                None => rest.to_owned(),
            }
        }
        None if name == crate::context::CONTEXT => {
            match arguments["action"].as_str().unwrap_or_default() {
                "summarize" => format!(
                    "Summarize context #{}–#{}",
                    arguments["from"], arguments["to"]
                ),
                "trim" => format!("Trim context items {}", arguments["items"]),
                _ => "List context".to_owned(),
            }
        }
        None => name.to_owned(),
    }
}

fn tool_call(id: &str, name: &str, arguments: &Value, status: &str) -> Value {
    json!({
        "sessionUpdate": "tool_call", "toolCallId": id,
        "title": tool_title(name, arguments),
        "kind": if name == tools::SHELL { "execute" } else { "other" },
        "status": status, "rawInput": arguments,
    })
}

fn tool_result(id: &str, output: &str, is_error: bool) -> Value {
    json!({
        "sessionUpdate": "tool_call_update", "toolCallId": id,
        "status": if is_error { "failed" } else { "completed" },
        "content": [{"type": "content", "content": {"type": "text", "text": output}}],
    })
}

fn terminal_delta(id: &str, data: &str) -> Value {
    json!({"sessionUpdate": "tool_call_update", "toolCallId": id,
           "_meta": {"terminal_output_delta": {"terminal_id": id, "data": data}}})
}

fn terminal_exit(id: &str, code: Option<i32>, status: Option<&str>) -> Value {
    let mut update = json!({"sessionUpdate": "tool_call_update", "toolCallId": id,
           "_meta": {"terminal_exit": {"terminal_id": id, "exit_code": code, "signal": null}}});
    if let Some(status) = status {
        update["status"] = json!(status);
    }
    update
}

fn terminal_content(id: &str) -> Value {
    json!({"type": "terminal", "terminalId": id})
}

/// A turn's updates for a client that shows live terminal output (it
/// advertises `_meta.terminal_output_delta`): a shell call becomes a terminal,
/// its output streams into it, and its result ends it instead of repeating it.
#[derive(Default)]
struct Terminals {
    enabled: bool,
    /// Foreground shell calls still running: their exit code once known, and
    /// whether any output streamed.
    open: HashMap<String, (Option<i32>, bool)>,
    /// Background shell calls; their task ends the terminal.
    background: HashSet<String>,
}

impl Terminals {
    fn map(&mut self, update: &Update, message: Option<&str>) -> Vec<Value> {
        let mut out = live(update, message);
        if !self.enabled {
            return out;
        }
        match update {
            Update::ToolStart {
                id,
                name,
                arguments,
            } if name == tools::SHELL => {
                out[0]["_meta"] = json!({"terminal_info": {"terminal_id": id}});
                out[0]["content"] = json!([terminal_content(id)]);
                if arguments["background"] == true {
                    self.background.insert(id.clone());
                } else {
                    self.open.insert(id.clone(), (None, false));
                }
            }
            Update::Terminal {
                id,
                stream: tools::Stream::Output(data),
            } => {
                if let Some(open) = self.open.get_mut(id) {
                    open.1 = true;
                }
                return vec![terminal_delta(id, data)];
            }
            Update::Terminal {
                id,
                stream: tools::Stream::Exit(code),
            } => {
                if let Some(open) = self.open.get_mut(id) {
                    open.0 = *code;
                }
            }
            Update::ToolEnd {
                id,
                output,
                is_error,
            } => {
                if let Some((code, streamed)) = self.open.remove(id) {
                    let mut updates = Vec::new();
                    // The harness's own word, such as a timeout, is not in the
                    // stream; a command that printed nothing shows its status.
                    if !streamed {
                        updates.push(terminal_delta(id, output));
                    } else if !output.starts_with("exit status:") {
                        let first = output.lines().next().unwrap_or_default();
                        updates.push(terminal_delta(id, &format!("\n[{first}]\n")));
                    }
                    let status = if *is_error { "failed" } else { "completed" };
                    updates.push(terminal_exit(id, code, Some(status)));
                    return updates;
                }
                if self.background.remove(id) {
                    // Keep the terminal beside the note that the task started.
                    let text = out[0]["content"][0].clone();
                    out[0]["content"] = json!([terminal_content(id), text]);
                }
            }
            _ => {}
        }
        out
    }
}

/// Task events as AIR `asyncTasks` updates (when the client takes them) and,
/// for background shell commands, as live terminal output (when it takes that).
#[derive(Default)]
struct TaskView {
    async_tasks: bool,
    terminal: bool,
    /// The tool call that started each running task.
    calls: HashMap<String, String>,
    /// Tool calls of background shell commands whose terminal is open.
    shells: HashSet<String>,
}

impl TaskView {
    /// The updates for `event`, with the tool call they belong to.
    fn map(&mut self, event: &TaskEvent) -> Option<(String, Vec<Value>)> {
        let call = match event {
            TaskEvent::Spawned { id, call_id, .. } => {
                self.calls.insert(id.clone(), call_id.clone());
                call_id.clone()
            }
            TaskEvent::Progress { id, .. } => self.calls.get(id)?.clone(),
            TaskEvent::Output { call_id, .. } => call_id.clone(),
            TaskEvent::State { id, call_id, .. } => {
                self.calls.remove(id);
                call_id.clone()
            }
        };
        let mut updates = if self.async_tasks {
            task_updates(event)
        } else {
            vec![]
        };
        if self.terminal {
            match event {
                TaskEvent::Spawned { kind, call_id, .. } if *kind == "shell" => {
                    self.shells.insert(call_id.clone());
                }
                TaskEvent::Output { call_id, data, .. } if self.shells.contains(call_id) => {
                    updates.push(terminal_delta(call_id, data));
                }
                TaskEvent::State { call_id, .. } if self.shells.remove(call_id) => {
                    updates.push(terminal_exit(call_id, None, None));
                }
                _ => {}
            }
        }
        (!updates.is_empty()).then_some((call, updates))
    }
}

/// Keeps a session's task updates behind the `tool_call` that started their
/// task. Turn updates and task updates go out from separate forwarders, so a
/// fast task's first output could otherwise reach the client before the call
/// it belongs to. Both send while holding the gate.
#[derive(Default)]
struct CallGate {
    /// Background calls whose `tool_call` went out and whose task goes on.
    opened: HashSet<String>,
    /// Updates for a call whose `tool_call` has not gone out yet, and whether
    /// its task already ended.
    held: HashMap<String, (Vec<Value>, bool)>,
}

impl CallGate {
    /// `call`'s `tool_call` went out: what waited for it, to send next.
    fn open(&mut self, call: &str) -> Vec<Value> {
        let (held, ended) = self.held.remove(call).unwrap_or_default();
        if !ended {
            self.opened.insert(call.to_owned());
        }
        held
    }

    /// `call` failed and started no task.
    fn close(&mut self, call: &str) {
        self.opened.remove(call);
        self.held.remove(call);
    }

    /// What of a task's `updates` can go out now; `ended` when its task did.
    fn pass(&mut self, call: &str, updates: Vec<Value>, ended: bool) -> Vec<Value> {
        if self.opened.contains(call) {
            if ended {
                self.opened.remove(call);
            }
            return updates;
        }
        let held = self.held.entry(call.to_owned()).or_default();
        held.0.extend(updates);
        held.1 |= ended;
        vec![]
    }
}

/// A task event as AIR `asyncTasks` updates.
fn task_updates(event: &TaskEvent) -> Vec<Value> {
    match event {
        TaskEvent::Output { .. } => vec![],
        TaskEvent::Spawned {
            id,
            name,
            kind,
            call_id,
            output,
        } => vec![
            json!({"sessionUpdate": "tool_call_update", "toolCallId": call_id,
                   "_meta": {"jetbrains": {"air": {"version": 1, "asyncTasks": {"backgrounded": true}}}}}),
            json!({"sessionUpdate": "async_task_spawned", "asyncTaskId": id, "name": name,
                   "taskType": kind, "description": name, "showInTranscript": false, "canStop": true,
                   "toolCallId": call_id, "outputFilePath": output}),
        ],
        TaskEvent::Progress { id, summary } => vec![
            json!({"sessionUpdate": "async_task_progress", "asyncTaskId": id, "summary": summary}),
        ],
        TaskEvent::State {
            id,
            state,
            call_id,
            summary,
        } => vec![
            json!({"sessionUpdate": "async_task_state_update", "asyncTaskId": id,
                         "state": state.word(), "toolCallId": call_id,
                         "summary": summary.chars().take(2_000).collect::<String>()}),
        ],
    }
}

/// A reply's text chunk, named by the reply's id when it has one.
fn message_chunk(kind: &str, text: &str, message: Option<&str>) -> Value {
    let mut chunk = text_chunk(kind, text);
    if let Some(id) = message.filter(|id| !id.is_empty()) {
        chunk["messageId"] = json!(id);
    }
    chunk
}

/// A live turn update as ACP session updates; `message` is the id of the
/// reply being streamed.
fn live(update: &Update, message: Option<&str>) -> Vec<Value> {
    match update {
        Update::MessageStart { .. } | Update::Terminal { .. } => vec![],
        Update::Model(Event::Text(text)) => {
            vec![message_chunk("agent_message_chunk", text, message)]
        }
        Update::Model(Event::Reasoning(text)) => {
            vec![message_chunk("agent_thought_chunk", text, message)]
        }
        Update::Model(Event::ToolCall { .. }) => vec![],
        Update::ToolStart {
            id,
            name,
            arguments,
        } => vec![tool_call(id, name, arguments, "in_progress")],
        Update::ToolEnd {
            id,
            output,
            is_error,
        } => vec![tool_result(id, output, *is_error)],
        Update::Retry {
            attempt,
            delay,
            reason,
        } => vec![text_chunk(
            "agent_thought_chunk",
            &format!(
                "The model call failed ({}); trying again in {}s (attempt {attempt} of {}).\n",
                reason.chars().take(200).collect::<String>(),
                delay.as_secs_f32().ceil(),
                crate::agent::MAX_RETRIES
            ),
        )],
        Update::Compacted { replaced } => vec![text_chunk(
            "agent_thought_chunk",
            &format!("Summarized {replaced} earlier items to stay within the context window.\n"),
        )],
        Update::Meter(meter) => {
            let mut update = json!({"sessionUpdate": "usage_update",
            "_meta": {"_agentworks/contextTools": {
                "version": 1, "calls": meter.context_calls, "list": meter.context_lists,
                "trim": meter.context_trims, "summarize": meter.context_summaries
            }}});
            if let Some(size) = meter.window {
                update["used"] = json!(meter.context);
                update["size"] = json!(size);
            }
            if meter.window.is_some() && meter.unpriced == 0 {
                update["cost"] = json!({"amount": meter.cost, "currency": "USD"});
            }
            // Measured model-call throughput, in the shape the web client's
            // usage panel reads; consumers replace a sample by its id.
            if let Some((sample, output, millis)) = meter.throughput() {
                update["_meta"]["_agentworks/throughput"] = json!({
                    "version": 1,
                    "sampleId": sample,
                    "outputTokens": output,
                    "elapsedMs": millis,
                    "timing": "api",
                });
            }
            vec![update]
        }
    }
}

/// A saved item as the session updates that show it again.
fn replay(item: &Item) -> Vec<Value> {
    match item {
        Item::User { text } => vec![text_chunk("user_message_chunk", text)],
        Item::Assistant { id, parts, .. } => parts
            .iter()
            .map(|part| match part {
                Part::Text { text } => message_chunk("agent_message_chunk", text, Some(id)),
                Part::Reasoning { text } => message_chunk("agent_thought_chunk", text, Some(id)),
                Part::ToolCall {
                    id,
                    name,
                    arguments,
                } => tool_call(id, name, arguments, "pending"),
            })
            .collect(),
        Item::ToolResult {
            call_id,
            output,
            is_error,
            ..
        } => vec![tool_result(call_id, output, *is_error)],
        Item::Summary { text, replaced } => vec![text_chunk(
            "agent_thought_chunk",
            &format!("Context summary of {replaced} earlier items:\n{text}"),
        )],
        Item::Image { media_type, data } => vec![json!({
            "sessionUpdate": "user_message_chunk",
            "content": {"type": "image", "mimeType": media_type, "data": data},
        })],
        Item::Session { .. } | Item::Note { .. } | Item::Settings { .. } => vec![],
    }
}

/// Serve ACP on stdin and stdout until the client disconnects.
pub async fn run() -> Result<()> {
    run_with(Settings::from_env()).await
}

/// The models a session can pick: the endpoint's own list (or its profile's
/// model, if the list cannot be read), else the catalog's reachable ones.
async fn models(settings: &Settings) -> Vec<ModelInfo> {
    let Some(endpoint) = &settings.endpoint else {
        return provider::available_models(settings.managed_chatgpt);
    };
    let listed = provider::endpoint_models(&endpoint.base_url, endpoint.api_key.as_deref())
        .await
        .unwrap_or_else(|error| {
            eprintln!("agentworks harness: {error}");
            Vec::new()
        });
    let listed = if listed.is_empty() {
        settings
            .default_model
            .iter()
            .map(|id| (id.clone(), None))
            .collect()
    } else {
        listed
    };
    listed
        .into_iter()
        .map(|(id, context_window)| ModelInfo {
            reference: format!("{}{id}", provider::ENDPOINT_PREFIX),
            name: id.clone(),
            value: id,
            context_window,
        })
        .collect()
}

pub async fn run_with(settings: Settings) -> Result<()> {
    let models = models(&settings).await;
    let server = Arc::new(Server {
        settings,
        async_tasks: AtomicBool::new(false),
        terminal: AtomicBool::new(false),
        quota: Arc::default(),
        models,
        sessions: Mutex::default(),
    });
    let requests = server.clone();
    let notifications = server.clone();
    AgentRole
        .builder()
        .name("agentworks-harness")
        .on_receive_request(
            async move |request: UntypedMessage, responder, cx| {
                let server = requests.clone();
                let client = cx.clone();
                cx.spawn(async move {
                    responder.respond_with_result(
                        server
                            .request(&request.method, request.params, &client)
                            .await,
                    )
                })
            },
            agent_client_protocol::on_receive_request!(),
        )
        .on_receive_notification(
            async move |notification: UntypedMessage, _cx| {
                if notification.method == "session/cancel"
                    && let Ok(session) = notifications.session(&notification.params)
                    && let Some(cancel) = session.cancel.lock().unwrap().take()
                {
                    let _ = cancel.send(());
                }
                Ok(())
            },
            agent_client_protocol::on_receive_notification!(),
        )
        .connect_with(Stdio::new(), move |cx: ConnectionTo<Client>| async move {
            cx.incoming_closed().await;
            Ok(())
        })
        .await
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn shell_calls_become_terminals_for_clients_that_show_them() {
        let mut terminals = Terminals {
            enabled: true,
            ..Terminals::default()
        };
        let start = terminals.map(
            &Update::ToolStart {
                id: "t1".into(),
                name: tools::SHELL.into(),
                arguments: json!({"command": "make"}),
            },
            None,
        );
        assert_eq!(start[0]["sessionUpdate"], "tool_call");
        assert_eq!(start[0]["_meta"]["terminal_info"]["terminal_id"], "t1");
        assert_eq!(
            start[0]["content"][0],
            json!({"type": "terminal", "terminalId": "t1"})
        );
        let output = |text: &str| Update::Terminal {
            id: "t1".into(),
            stream: tools::Stream::Output(text.into()),
        };
        let delta = terminals.map(&output("building\n"), None);
        assert_eq!(
            delta[0]["_meta"]["terminal_output_delta"],
            json!({"terminal_id": "t1", "data": "building\n"})
        );
        let exit = Update::Terminal {
            id: "t1".into(),
            stream: tools::Stream::Exit(Some(2)),
        };
        assert!(terminals.map(&exit, None).is_empty());
        let end = terminals.map(
            &Update::ToolEnd {
                id: "t1".into(),
                output: "exit status: 2\nstdout:\nbuilding\n".into(),
                is_error: true,
            },
            None,
        );
        // The output is already in the terminal; only its end follows.
        assert_eq!(end.len(), 1, "{end:?}");
        assert_eq!(end[0]["status"], "failed");
        assert!(end[0].get("content").is_none());
        assert_eq!(
            end[0]["_meta"]["terminal_exit"],
            json!({"terminal_id": "t1", "exit_code": 2, "signal": null})
        );

        // A timeout's note is not in the stream, so it is added to it.
        terminals.map(
            &Update::ToolStart {
                id: "t2".into(),
                name: tools::SHELL.into(),
                arguments: json!({"command": "sleep 9"}),
            },
            None,
        );
        terminals.map(
            &Update::Terminal {
                id: "t2".into(),
                stream: tools::Stream::Output("x".into()),
            },
            None,
        );
        let end = terminals.map(
            &Update::ToolEnd {
                id: "t2".into(),
                output: "command timed out after 1s\nstdout:\nx".into(),
                is_error: true,
            },
            None,
        );
        assert_eq!(end.len(), 2);
        assert_eq!(
            end[0]["_meta"]["terminal_output_delta"]["data"],
            "\n[command timed out after 1s]\n"
        );
        assert_eq!(end[1]["_meta"]["terminal_exit"]["exit_code"], Value::Null);

        // Other tools, and clients without terminals, are as before.
        let other = Update::ToolStart {
            id: "t3".into(),
            name: "tasks".into(),
            arguments: json!({}),
        };
        assert!(terminals.map(&other, None)[0].get("content").is_none());
        let mut plain = Terminals::default();
        let start = Update::ToolStart {
            id: "t4".into(),
            name: tools::SHELL.into(),
            arguments: json!({"command": "ls"}),
        };
        assert!(plain.map(&start, None)[0].get("content").is_none());
        assert!(plain.map(&output("x"), None).is_empty());
    }

    #[test]
    fn background_shell_output_goes_to_its_call_terminal() {
        let mut terminals = Terminals {
            enabled: true,
            ..Terminals::default()
        };
        terminals.map(
            &Update::ToolStart {
                id: "b1".into(),
                name: tools::SHELL.into(),
                arguments: json!({"command": "serve", "background": true}),
            },
            None,
        );
        let end = terminals.map(
            &Update::ToolEnd {
                id: "b1".into(),
                output: "started task t1".into(),
                is_error: false,
            },
            None,
        );
        assert_eq!(end[0]["status"], "completed");
        assert_eq!(end[0]["content"][0]["type"], "terminal");
        assert_eq!(end[0]["content"][1]["content"]["text"], "started task t1");

        let mut view = TaskView {
            terminal: true,
            ..TaskView::default()
        };
        let spawned = TaskEvent::Spawned {
            id: "t1".into(),
            name: "serve".into(),
            kind: "shell",
            call_id: "b1".into(),
            output: PathBuf::from("/x.log"),
        };
        assert!(
            view.map(&spawned).is_none(),
            "no AIR updates without asyncTasks"
        );
        let output = TaskEvent::Output {
            id: "t1".into(),
            call_id: "b1".into(),
            data: "listening\n".into(),
        };
        let (call, delta) = view.map(&output).unwrap();
        assert_eq!(call, "b1");
        assert_eq!(delta[0]["toolCallId"], "b1");
        assert_eq!(
            delta[0]["_meta"]["terminal_output_delta"]["data"],
            "listening\n"
        );
        let state = TaskEvent::State {
            id: "t1".into(),
            state: crate::tasks::State::Completed,
            call_id: "b1".into(),
            summary: "done".into(),
        };
        let (_, end) = view.map(&state).unwrap();
        assert_eq!(end.len(), 1);
        assert_eq!(end[0]["_meta"]["terminal_exit"]["terminal_id"], "b1");
        assert!(
            end[0].get("status").is_none(),
            "the call itself already completed"
        );

        let mut both = TaskView {
            async_tasks: true,
            terminal: true,
            ..TaskView::default()
        };
        let progress = TaskEvent::Progress {
            id: "t1".into(),
            summary: "half".into(),
        };
        assert_eq!(both.map(&spawned).unwrap().1.len(), 2);
        // Progress names only its task; it belongs to the task's call.
        assert_eq!(both.map(&progress).unwrap().0, "b1");
        assert_eq!(both.map(&output).unwrap().1.len(), 1);
        assert_eq!(both.map(&state).unwrap().1.len(), 2);
        assert!(both.map(&progress).is_none(), "an ended task is forgotten");
    }

    #[test]
    fn task_updates_wait_for_their_tool_call() {
        let mut gate = CallGate::default();
        let update = |n: u32| json!({"n": n});
        // Output that overtook its call's start waits, then follows it.
        assert!(gate.pass("c1", vec![update(1)], false).is_empty());
        assert!(gate.pass("c1", vec![update(2)], false).is_empty());
        assert_eq!(gate.open("c1"), vec![update(1), update(2)]);
        assert_eq!(gate.pass("c1", vec![update(3)], false), vec![update(3)]);
        assert_eq!(gate.pass("c1", vec![update(4)], true), vec![update(4)]);
        assert!(gate.opened.is_empty(), "an ended task's call is forgotten");

        // A task that ended before its call's start went out.
        assert!(gate.pass("c2", vec![update(5)], true).is_empty());
        assert_eq!(gate.open("c2"), vec![update(5)]);
        assert!(gate.opened.is_empty() && gate.held.is_empty());

        // A background call that started no task is closed by its error.
        assert!(gate.open("c3").is_empty());
        gate.close("c3");
        assert!(gate.opened.is_empty() && gate.held.is_empty());
    }

    #[test]
    fn prompts_inline_resources_and_carry_images() {
        let (text, images) = prompt_content(&json!([
            {"type": "text", "text": "Review this"},
            {"type": "resource", "resource": {"uri": "file:///a.rs", "text": "fn a() {}"}},
            {"type": "resource_link", "uri": "file:///b.rs", "name": "b.rs"},
            {"type": "image", "data": "iVBORw0KGgo=", "mimeType": "image/png"},
            {"type": "resource", "resource": {"uri": "file:///c.jpg", "mimeType": "image/jpeg", "blob": "/9j/4AAQ"}},
        ]))
        .unwrap();
        assert_eq!(
            text,
            "Review this\n\n<file uri=\"file:///a.rs\">\nfn a() {}\n</file>\n\n[Attached: file:///b.rs]"
        );
        assert_eq!(
            images,
            [
                Item::Image {
                    media_type: "image/png".into(),
                    data: "iVBORw0KGgo=".into()
                },
                Item::Image {
                    media_type: "image/jpeg".into(),
                    data: "/9j/4AAQ".into()
                },
            ]
        );
        let (alone, images) =
            prompt_content(&json!([{"type": "image", "data": "AAAA", "mimeType": "image/webp"}]))
                .unwrap();
        assert_eq!(
            (alone.as_str(), images.len()),
            ("See the attached image.", 1)
        );
        let linked = json!([{"type": "image", "uri": "https://x/y.png", "mimeType": "image/png"}]);
        assert!(prompt_content(&linked).is_err());
        let not_image = json!([{"type": "image", "data": "AAAA", "mimeType": "text/plain"}]);
        assert!(prompt_content(&not_image).is_err());
        let many: Vec<Value> = (0..=MAX_IMAGES)
            .map(|_| json!({"type": "image", "data": "AAAA", "mimeType": "image/png"}))
            .collect();
        assert!(prompt_content(&Value::Array(many)).is_err());
        assert!(prompt_content(&json!([{"type": "text", "text": "  "}])).is_err());
        assert!(prompt_content(&json!([{"type": "audio", "data": "AAAA"}])).is_err());
    }

    #[test]
    fn replays_a_saved_exchange() {
        let items = [
            Item::Session {
                id: "s".into(),
                cwd: None,
            },
            Item::User { text: "hi".into() },
            Item::Assistant {
                id: String::new(),
                parts: vec![
                    Part::Reasoning {
                        text: "think".into(),
                    },
                    Part::ToolCall {
                        id: "c1".into(),
                        name: tools::SHELL.into(),
                        arguments: json!({"command": "ls -la\necho done"}),
                    },
                ],
                native: None,
            },
            Item::ToolResult {
                call_id: "c1".into(),
                name: tools::SHELL.into(),
                output: "exit status: 1".into(),
                is_error: true,
            },
            Item::Note {
                text: "[meter]".into(),
            },
        ];
        let updates: Vec<Value> = items.iter().flat_map(replay).collect();
        let kinds: Vec<&str> = updates
            .iter()
            .map(|u| u["sessionUpdate"].as_str().unwrap())
            .collect();
        assert_eq!(
            kinds,
            [
                "user_message_chunk",
                "agent_thought_chunk",
                "tool_call",
                "tool_call_update"
            ]
        );
        assert_eq!(updates[2]["title"], "ls -la …");
        assert_eq!(updates[2]["kind"], "execute");
        assert_eq!(updates[3]["status"], "failed");
    }

    #[test]
    fn usage_update_carries_a_throughput_sample_once_calls_are_timed() {
        let mut meter = Meter::new(Some(1000));
        let plain = live(&Update::Meter(meter.clone()), None);
        assert!(plain[0]["_meta"].get("_agentworks/throughput").is_none());
        meter.record_model(20, 500);
        let update = live(&Update::Meter(meter), None);
        let meta = &update[0]["_meta"]["_agentworks/throughput"];
        assert_eq!(meta["version"], 1);
        assert_eq!(meta["outputTokens"], 500);
        assert_eq!(meta["elapsedMs"], 20);
        assert_eq!(meta["timing"], "api");
        assert!(meta["sampleId"].as_str().is_some());
    }

    #[test]
    fn usage_reports_cost_only_when_every_call_was_priced() {
        let mut meter = Meter::new(Some(1000));
        meter.record(&provider::Usage {
            input: 90,
            output: 10,
            cost: Some(0.5),
            ..Default::default()
        });
        let update = live(&Update::Meter(meter.clone()), None);
        assert_eq!(update[0]["_meta"]["_agentworks/contextTools"]["calls"], 0);
        assert_eq!(update[0]["used"], 100);
        assert_eq!(update[0]["size"], 1000);
        assert_eq!(update[0]["cost"]["amount"], 0.5);
        meter.record(&provider::Usage::default());
        let update = live(&Update::Meter(meter), None);
        assert!(update[0].get("cost").is_none());
    }

    #[test]
    fn usage_reports_context_tool_counts_even_without_a_known_window() {
        let mut meter = Meter::new(None);
        meter.context_calls = 7;
        meter.context_lists = 3;
        meter.context_trims = 1;
        meter.context_summaries = 2;
        meter.record_model(20, 500);
        let update = live(&Update::Meter(meter), None);
        assert!(update[0].get("used").is_none());
        assert!(update[0].get("size").is_none());
        assert!(update[0].get("cost").is_none());
        assert_eq!(
            update[0]["_meta"]["_agentworks/throughput"]["outputTokens"],
            500
        );
        assert_eq!(
            update[0]["_meta"]["_agentworks/contextTools"],
            json!({
                "version": 1, "calls": 7, "list": 3, "trim": 1, "summarize": 2
            })
        );
    }

    #[test]
    fn config_options_name_the_current_choices() {
        let models = vec![ModelInfo {
            value: "gpt-5.6-sol".into(),
            reference: "chatgpt/gpt-5.6-sol".into(),
            name: "GPT-5.6 Sol".into(),
            context_window: None,
        }];
        let state = State {
            history: History::in_memory(),
            instructions: None,
            project: Project::default(),
            model: "gpt-5.6-sol".into(),
            effort: Some(Effort::High),
            meter: Meter::new(None),
        };
        let options = config_options(&models, &state);
        assert_eq!(options[0]["category"], "model");
        assert_eq!(options[0]["currentValue"], "gpt-5.6-sol");
        assert_eq!(
            options[0]["options"][0]["description"],
            "chatgpt/gpt-5.6-sol"
        );
        assert_eq!(options[1]["category"], "thought_level");
        assert_eq!(options[1]["currentValue"], "high");
    }

    #[test]
    fn instructions_append_to_or_replace_the_harness_prompt() {
        let cwd = Path::new("/work/repo");
        let role = json!({"mode": "append", "content": [
            {"type": "text", "text": "Agentworks session s1."},
            {"type": "text", "text": "You review code."},
        ]});
        let append = Instructions::parse(&role).unwrap();
        let prompt = Instructions::system_prompt(append.as_ref(), &Project::default(), cwd);
        assert!(prompt.starts_with(SYSTEM_PROMPT));
        assert!(prompt.contains("\n\nWorking directory: /work/repo"));
        assert!(prompt.ends_with("\n\nAgentworks session s1.\n\nYou review code."));
        let replace = Instructions::parse(
            &json!({"mode": "override", "content": [{"type": "text", "text": "Only this."}]}),
        )
        .unwrap();
        assert_eq!(
            Instructions::system_prompt(replace.as_ref(), &Project::default(), cwd),
            "Only this."
        );
        assert_eq!(Instructions::parse(&Value::Null).unwrap(), None);
        assert_eq!(
            Instructions::system_prompt(None, &Project::default(), cwd),
            format!("{SYSTEM_PROMPT}\n\nWorking directory: /work/repo")
        );
        assert!(Instructions::parse(&json!({"mode": "merge", "content": []})).is_err());
        assert!(Instructions::parse(&json!({"content": [{"type": "image", "data": ""}]})).is_err());
    }

    #[test]
    fn forks_copy_through_the_named_reply() {
        let reply = |id: &str, text: &str| Item::Assistant {
            id: id.into(),
            parts: vec![Part::Text { text: text.into() }],
            native: None,
        };
        let items = [
            Item::Session {
                id: "parent".into(),
                cwd: None,
            },
            Item::User { text: "one".into() },
            reply("m1", "first"),
            Item::Note {
                text: "[meter]".into(),
            },
            Item::User { text: "two".into() },
            reply("m2", "second"),
        ];
        let first = fork_items(&items, Some("m1")).unwrap();
        assert_eq!(first, &items[1..3]);
        assert_eq!(fork_items(&items, Some("m2")).unwrap(), &items[1..]);
        assert_eq!(fork_items(&items, None).unwrap(), &items[1..]);
        assert_eq!(fork_items(&items, Some("missing")), None);
        // Replies from before ids existed cannot be named.
        assert_eq!(fork_items(&items, Some("")), None);
    }

    #[test]
    fn replies_name_their_chunks() {
        let item = Item::Assistant {
            id: "m1".into(),
            parts: vec![
                Part::Reasoning { text: "hm".into() },
                Part::Text { text: "hi".into() },
            ],
            native: None,
        };
        let updates = replay(&item);
        assert!(updates.iter().all(|u| u["messageId"] == "m1"));
        let live_chunk = live(&Update::Model(Event::Text("hi".into())), Some("m2"));
        assert_eq!(live_chunk[0]["messageId"], "m2");
        let unnamed = live(&Update::Model(Event::Text("hi".into())), None);
        assert!(unnamed[0].get("messageId").is_none());
    }

    #[test]
    fn session_ids_cannot_leave_the_sessions_directory() {
        let server = Server {
            async_tasks: AtomicBool::new(false),
            terminal: AtomicBool::new(false),
            quota: Arc::default(),
            settings: Settings {
                home: PathBuf::from("/h"),
                managed_chatgpt: false,
                default_model: None,
                unsupported_profile: None,
                endpoint: None,
            },
            models: vec![],
            sessions: Mutex::default(),
        };
        assert!(server.history_path("../etc/passwd").is_err());
        assert!(server.history_path("a/b").is_err());
        assert_eq!(
            server.history_path("44b50f91-6b32").unwrap(),
            Path::new("/h/sessions/44b50f91-6b32.jsonl")
        );
    }
}
