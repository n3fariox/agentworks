//! Project-scoped upstream MCP tools behind the existing Agentworks facade.
//! The SDK owns protocol/transport; this module owns identity and human approval.
use crate::{
    App, Approval, Session,
    communication::Actor,
    fail,
    mcp_permissions::{Permission, Policy, Rule},
};
use axum::{Json, extract::State, http::StatusCode};
use rmcp::{
    RoleClient, ServiceExt,
    model::{
        CallToolRequestParams, ClientRequest, ListToolsRequest, PaginatedRequestParams,
        ServerResult, Tool,
    },
    service::RunningService,
    transport::{
        StreamableHttpClientTransport, TokioChildProcess,
        streamable_http_client::StreamableHttpClientTransportConfig,
    },
};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::{
    collections::{BTreeMap, HashMap, HashSet},
    path::PathBuf,
    process::Stdio,
    sync::{
        Arc, Mutex,
        atomic::{AtomicU64, Ordering},
    },
    time::{Duration, Instant},
};
use tokio::sync::oneshot;

type Result<T> = crate::communication::Result<T>;
type Client = RunningService<RoleClient, ()>;
const DISCOVERY_WAIT: Duration = Duration::from_secs(10);
const CALL_WAIT: Duration = Duration::from_secs(300);
const APPROVAL_WAIT: Duration = Duration::from_secs(600);
const RETENTION: Duration = Duration::from_secs(60);
pub const PREFIX: &str = "upstream__";

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Server {
    pub name: String,
    #[serde(default)]
    pub project_ids: Vec<String>,
    #[serde(default = "enabled")]
    pub enabled: bool,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub permission_rules: Vec<Rule>,
    #[serde(flatten)]
    pub transport: Transport,
}
fn enabled() -> bool {
    true
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "camelCase", deny_unknown_fields)]
pub enum Transport {
    Stdio {
        command: PathBuf,
        #[serde(default)]
        args: Vec<String>,
        #[serde(default)]
        cwd: Option<PathBuf>,
        #[serde(default, rename = "envFromEnv")]
        env_from_env: BTreeMap<String, String>,
    },
    Http {
        url: String,
        #[serde(default, rename = "headersFromEnv")]
        headers_from_env: BTreeMap<String, String>,
    },
}

pub fn validate(servers: &[Server]) -> std::result::Result<(), String> {
    if servers.len() > 8 {
        return Err("At most 8 upstream MCP servers are supported".into());
    }
    let mut names = HashSet::new();
    for server in servers {
        Policy::compile(&server.permission_rules)?;
        if server.name.is_empty()
            || server.name.len() > 24
            || !server
                .name
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b == b'-')
            || !names.insert(&server.name)
        {
            return Err(
                "MCP server names must be unique, with 1–24 letters, digits or hyphens".into(),
            );
        }
        if server.project_ids.len() > 100 || server.project_ids.iter().any(|p| p.is_empty()) {
            return Err("Choose at most 100 projects for an MCP server".into());
        }
        let vars = match &server.transport {
            Transport::Stdio {
                command,
                args,
                cwd,
                env_from_env,
            } => {
                if !command.is_absolute()
                    || cwd.as_ref().is_some_and(|p| !p.is_absolute())
                    || args.len() > 128
                    || args.iter().any(|s| s.len() > 8192 || s.contains('\0'))
                {
                    return Err("MCP commands and working directories must be absolute paths; provide at most 128 arguments".into());
                }
                if env_from_env
                    .keys()
                    .any(|k| !env_name(k) || k.to_ascii_uppercase().starts_with("AGENTWORKS_"))
                {
                    return Err("Invalid MCP environment variable name".into());
                }
                env_from_env
            }
            Transport::Http {
                url,
                headers_from_env,
            } => {
                let url = reqwest::Url::parse(url).map_err(|_| "Invalid MCP server URL")?;
                if !matches!(url.scheme(), "http" | "https")
                    || url.host_str().is_none()
                    || !url.username().is_empty()
                    || url.password().is_some()
                    || url.fragment().is_some()
                {
                    return Err(
                        "MCP URLs must use HTTP or HTTPS without embedded credentials or fragments"
                            .into(),
                    );
                }
                for name in headers_from_env.keys() {
                    let lower = name.to_ascii_lowercase();
                    if reqwest::header::HeaderName::from_bytes(name.as_bytes()).is_err()
                        || matches!(
                            lower.as_str(),
                            "host"
                                | "content-length"
                                | "content-type"
                                | "accept"
                                | "origin"
                                | "connection"
                                | "transfer-encoding"
                        )
                        || lower.starts_with("mcp-")
                    {
                        return Err("Invalid or reserved MCP HTTP header".into());
                    }
                }
                headers_from_env
            }
        };
        if vars.len() > 32
            || vars
                .values()
                .any(|v| !env_name(v) || v.to_ascii_uppercase().starts_with("AGENTWORKS_"))
        {
            return Err("MCP credentials must reference up to 32 service environment variables; Agentworks internal variables cannot be forwarded".into());
        }
    }
    Ok(())
}
fn env_name(name: &str) -> bool {
    !name.is_empty()
        && name.len() <= 128
        && name
            .bytes()
            .enumerate()
            .all(|(i, b)| b == b'_' || b.is_ascii_alphabetic() || (i > 0 && b.is_ascii_digit()))
}

pub async fn get(State(app): State<App>) -> Json<Value> {
    Json(json!({"servers": app.catalog.lock().unwrap().data.settings.mcp_servers}))
}
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Update {
    servers: Vec<Server>,
}
pub async fn save(State(app): State<App>, Json(req): Json<Update>) -> crate::ApiResult {
    validate(&req.servers).map_err(|e| fail(StatusCode::BAD_REQUEST, e))?;
    let _gate = app.communication_lock.lock().await;
    {
        let catalog = app.catalog.lock().unwrap();
        if catalog.data.settings.mcp_servers == req.servers {
            return Ok(Json(json!({"servers": req.servers})));
        }
        if req.servers.iter().flat_map(|s| &s.project_ids).any(|id| {
            !catalog
                .data
                .projects
                .iter()
                .any(|p| p.id == *id && !p.archived)
        }) {
            return Err(fail(
                StatusCode::BAD_REQUEST,
                "Select existing, active projects for MCP servers",
            ));
        }
    }
    crate::persist_settings(&app, |settings| crate::catalog::Settings {
        mcp_servers: req.servers,
        ..settings.clone()
    })?;
    let sessions: Vec<_> = app.sessions.lock().unwrap().values().cloned().collect();
    for session in sessions {
        session.mcp_upstreams.revoke();
        crate::communication::refresh_harness(&app, &session, false).await?;
    }
    Ok(get(State(app.clone())).await)
}

/// A draft can discover tools, then reevaluate cached names without reconnecting.
#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct Preview {
    server: Server,
    tool_names: Option<Vec<String>>,
}
pub async fn preview(Json(req): Json<Preview>) -> crate::ApiResult {
    validate(std::slice::from_ref(&req.server)).map_err(|e| fail(StatusCode::BAD_REQUEST, e))?;
    let names = if let Some(names) = req.tool_names {
        if names.len() > 256 || names.iter().any(|n| n.is_empty() || n.len() > 512) {
            return Err(fail(
                StatusCode::BAD_REQUEST,
                "Preview up to 256 tool names of 1–512 bytes",
            ));
        }
        names
    } else {
        tokio::time::timeout(DISCOVERY_WAIT, async {
            let client = connect(&req.server).await?;
            Ok::<_, (StatusCode, String)>(
                read_tools(&client, &req.server)
                    .await?
                    .into_iter()
                    .map(|t| t.name.into_owned())
                    .collect(),
            )
        })
        .await
        .map_err(|_| error("MCP tool discovery timed out"))??
    };
    let policy = Policy::compile(&req.server.permission_rules)
        .map_err(|e| fail(StatusCode::BAD_REQUEST, e))?;
    let tools: Vec<_> = names
        .into_iter()
        .map(|name| {
            let route = format!("{}/{}", req.server.name, name);
            json!({"name": name, "route": route, "decision": policy.decide(&route)})
        })
        .collect();
    Ok(Json(json!({"tools": tools, "enabled": req.server.enabled})))
}

struct Connection {
    config: Server,
    client: Arc<Client>,
}
struct Pending {
    result: Option<Value>,
    touched: Instant,
}
#[derive(Default)]
pub struct SessionState {
    connections: Mutex<HashMap<String, Arc<tokio::sync::Mutex<Option<Connection>>>>>,
    allowed: Mutex<HashSet<String>>,
    pending: Mutex<HashMap<String, Pending>>,
    generation: AtomicU64,
}
impl SessionState {
    /// Stops outstanding calls, and invalidates prior session approvals on reconfiguration.
    pub fn revoke(&self) {
        self.generation.fetch_add(1, Ordering::SeqCst);
        self.allowed.lock().unwrap().clear();
        self.connections.lock().unwrap().clear();
    }
    pub fn cancel(&self) {
        self.generation.fetch_add(1, Ordering::SeqCst);
    }
}
fn error(message: impl Into<String>) -> (StatusCode, String) {
    fail(StatusCode::BAD_GATEWAY, message)
}
fn failure(message: impl Into<String>) -> Value {
    json!({"content":[{"type":"text","text":message.into()}],"isError":true})
}
fn scoped(app: &App, s: &Session) -> Vec<Server> {
    let project = crate::communication::project(s);
    let catalog = app.catalog.lock().unwrap();
    if !catalog
        .data
        .projects
        .iter()
        .any(|p| Some(&p.id) == project.as_ref() && !p.archived)
    {
        return Vec::new();
    }
    catalog
        .data
        .settings
        .mcp_servers
        .iter()
        .filter(|server| {
            server.enabled
                && project
                    .as_ref()
                    .is_some_and(|p| server.project_ids.contains(p))
        })
        .cloned()
        .collect()
}
fn namespaced(server: &str, tool: &str) -> String {
    let short: String = tool
        .chars()
        .filter(|c| c.is_ascii_alphanumeric() || *c == '_' || *c == '-')
        .take(12)
        .collect();
    let hash = format!("{:x}", Sha256::digest(tool.as_bytes()));
    format!("{PREFIX}{server}__{short}_{}", &hash[..12])
}
fn fingerprint(config: &Server, tool: &Tool) -> String {
    format!(
        "{:x}",
        Sha256::digest(serde_json::to_vec(&(config, tool)).expect("serializable MCP definitions"))
    )
}
async fn connect(config: &Server) -> Result<Client> {
    let result = match &config.transport {
        Transport::Stdio {
            command,
            args,
            cwd,
            env_from_env,
        } => {
            let mut process = tokio::process::Command::new(command);
            process
                .args(args)
                .env_clear()
                .stderr(Stdio::null())
                .kill_on_drop(true);
            for name in [
                "PATH",
                "HOME",
                "USER",
                "TMPDIR",
                "TMP",
                "TEMP",
                "SystemRoot",
                "APPDATA",
                "LOCALAPPDATA",
            ] {
                if let Some(value) = std::env::var_os(name) {
                    process.env(name, value);
                }
            }
            for (name, source) in env_from_env {
                let value = std::env::var_os(source).ok_or_else(|| {
                    error(format!(
                        "MCP server {} needs service environment variable {source}",
                        config.name
                    ))
                })?;
                process.env(name, value);
            }
            if let Some(cwd) = cwd {
                process.current_dir(cwd);
            }
            let transport = TokioChildProcess::new(process)
                .map_err(|_| error(format!("Could not launch MCP server {}", config.name)))?;
            ().serve(transport).await
        }
        Transport::Http {
            url,
            headers_from_env,
        } => {
            let mut transport = StreamableHttpClientTransportConfig::with_uri(url.clone());
            // Never replay a mutation during automatic session recovery.
            transport.reinit_on_expired_session = false;
            transport.max_json_response_size = 1024 * 1024;
            transport.max_sse_event_size = 1024 * 1024;
            for (name, source) in headers_from_env {
                let value = std::env::var(source)
                    .ok()
                    .and_then(|v| reqwest::header::HeaderValue::from_str(&v).ok())
                    .ok_or_else(|| {
                        error(format!(
                            "MCP server {} needs a valid service environment variable {source}",
                            config.name
                        ))
                    })?;
                transport.custom_headers.insert(
                    reqwest::header::HeaderName::from_bytes(name.as_bytes())
                        .map_err(|_| error("Invalid MCP header"))?,
                    value,
                );
            }
            let http = reqwest::Client::builder()
                .redirect(reqwest::redirect::Policy::none())
                .build()
                .map_err(|_| error("Could not create MCP HTTP client"))?;
            ().serve(StreamableHttpClientTransport::with_client(http, transport))
                .await
        }
    };
    // SDK errors can contain upstream URLs, headers or response bodies. Do not expose them.
    result.map_err(|_| error(format!("Could not connect to MCP server {}. Check its configuration and authentication on the service host.", config.name)))
}
fn register_credentials(s: &Session, config: &Server) {
    let vars = match &config.transport {
        Transport::Stdio { env_from_env, .. } => env_from_env,
        Transport::Http {
            headers_from_env, ..
        } => headers_from_env,
    };
    let values: Vec<_> = vars
        .values()
        .filter_map(|name| {
            std::env::var(name)
                .ok()
                .map(|v| (name.clone(), zeroize::Zeroizing::new(v)))
        })
        .collect();
    crate::secrets::register(&s.id, &values);
}
async fn client(s: &Session, config: &Server) -> Result<Arc<Client>> {
    let slot = s
        .mcp_upstreams
        .connections
        .lock()
        .unwrap()
        .entry(config.name.clone())
        .or_default()
        .clone();
    let mut connection = slot.lock().await;
    if let Some(c) = connection.as_ref()
        && c.config == *config
        && !c.client.is_closed()
    {
        return Ok(c.client.clone());
    }
    *connection = None;
    register_credentials(s, config);
    let client = Arc::new(connect(config).await?);
    *connection = Some(Connection {
        config: config.clone(),
        client: client.clone(),
    });
    Ok(client)
}
async fn read_tools(client: &Client, config: &Server) -> Result<Vec<Tool>> {
    let mut tools = Vec::new();
    let mut cursor = None;
    let mut cursors = HashSet::new();
    let mut names = HashSet::new();
    for _ in 0..32 {
        // Fetch fresh definitions for permission checks; do not fall back to stale SDK caches.
        let response = client
            .send_request(ClientRequest::ListToolsRequest(ListToolsRequest {
                method: Default::default(),
                params: cursor
                    .map(|cursor| PaginatedRequestParams::default().with_cursor(Some(cursor))),
                extensions: Default::default(),
            }))
            .await
            .map_err(|_| {
                error(format!(
                    "Could not list tools from MCP server {}",
                    config.name
                ))
            })?;
        let ServerResult::ListToolsResult(page) = response else {
            return Err(error("Invalid upstream tool listing"));
        };
        for tool in page.tools {
            if tool.name.is_empty() || !names.insert(tool.name.clone()) || tools.len() >= 256 {
                return Err(error(format!(
                    "MCP server {} must expose at most 256 uniquely named tools",
                    config.name
                )));
            }
            tools.push(tool);
        }
        cursor = page.next_cursor;
        let Some(next) = &cursor else {
            return Ok(tools);
        };
        if !cursors.insert(next.clone()) {
            return Err(error("Upstream MCP server repeated a tool cursor"));
        }
    }
    Err(error("Upstream MCP server exceeded 32 tool pages"))
}
async fn discover(s: &Session, config: &Server) -> Result<(Arc<Client>, Vec<Tool>)> {
    tokio::time::timeout(DISCOVERY_WAIT, async {
        let client = client(s, config).await?;
        let tools = read_tools(&client, config).await?;
        Ok((client, tools))
    })
    .await
    .map_err(|_| error(format!("MCP server {} discovery timed out", config.name)))?
}

pub async fn tools(app: &App, actor: &Actor) -> Result<Vec<Value>> {
    let Some(s) = &actor.session else {
        return Ok(Vec::new());
    };
    let configs = scoped(app, s);
    let mut output = Vec::new();
    for (config, result) in futures::future::join_all(
        configs
            .iter()
            .map(|config| async move { (config, discover(s, config).await) }),
    )
    .await
    {
        let (_, tools) = result?;
        // Project/configuration may have changed while discovery was in flight.
        if !scoped(app, s).contains(config) {
            continue;
        }
        let policy = Policy::compile(&config.permission_rules)
            .map_err(|e| fail(StatusCode::BAD_REQUEST, e))?;
        for tool in tools {
            let decision = policy.decide(&format!("{}/{}", config.name, tool.name));
            let mut value = serde_json::to_value(&tool)
                .map_err(|_| error("Invalid upstream tool definition"))?;
            value["name"] = json!(namespaced(&config.name, &tool.name));
            value["description"] = json!(format!(
                "[{} · runs on the Agentworks service host; permission: {}] {}",
                config.name,
                decision.permission.label(),
                tool.description.as_deref().unwrap_or(&tool.name)
            ));
            crate::secrets::scrub(&s.id, &mut value);
            output.push(value);
        }
    }
    if serde_json::to_vec(&output)
        .map_err(|_| error("Invalid upstream tool listing"))?
        .len()
        > 1024 * 1024
    {
        return Err(error(
            "Upstream MCP tool definitions exceed the 1 MiB bridge limit",
        ));
    }
    Ok(output)
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Call {
    name: String,
    arguments: serde_json::Map<String, Value>,
}
pub fn start(app: &App, s: &Arc<Session>, args: Value) -> Result<Value> {
    let call: Call = serde_json::from_value(args)
        .map_err(|_| fail(StatusCode::BAD_REQUEST, "Invalid upstream MCP call"))?;
    if !call.name.starts_with(PREFIX) {
        return Err(fail(
            StatusCode::BAD_REQUEST,
            "Invalid upstream MCP tool name",
        ));
    }
    ensure_active(s)?;
    let id = uuid::Uuid::new_v4().to_string();
    {
        let mut pending = s.mcp_upstreams.pending.lock().unwrap();
        pending.retain(|_, p| p.result.is_none() || p.touched.elapsed() < RETENTION);
        if pending.len() >= 32 {
            return Err(fail(
                StatusCode::TOO_MANY_REQUESTS,
                "Too many outstanding MCP calls",
            ));
        }
        pending.insert(
            id.clone(),
            Pending {
                result: None,
                touched: Instant::now(),
            },
        );
    }
    let generation = s.mcp_upstreams.generation.load(Ordering::SeqCst);
    let token = s.mcp_token.lock().unwrap().clone();
    let (app, s, job) = (app.clone(), s.clone(), id.clone());
    tokio::spawn(async move {
        let config = scoped(&app, &s)
            .into_iter()
            .find(|config| call.name.starts_with(&format!("{PREFIX}{}__", config.name)));
        let result = if let Some(config) = config {
            let operation = invoke(&app, &s, &config, call, generation);
            tokio::pin!(operation);
            let deadline = tokio::time::sleep(APPROVAL_WAIT + CALL_WAIT + DISCOVERY_WAIT);
            tokio::pin!(deadline);
            let mut tick = tokio::time::interval(Duration::from_millis(250));
            loop {
                tokio::select! {
                    result = &mut operation => break result.unwrap_or_else(|(_, message)| failure(message)),
                    _ = &mut deadline => break failure("MCP call timed out; its outcome may be uncertain. Do not automatically retry."),
                    _ = tick.tick() => {
                        let polling = s.mcp_upstreams.pending.lock().unwrap().get(&job).is_some_and(|p| p.touched.elapsed() < Duration::from_secs(30));
                        if !polling || ensure_active(&s).is_err() || generation != s.mcp_upstreams.generation.load(Ordering::SeqCst) || *s.mcp_token.lock().unwrap() != token || !scoped(&app, &s).contains(&config) {
                            break failure("MCP call cancelled or access revoked; an already forwarded call may have taken effect. Do not automatically retry.");
                        }
                    }
                }
            }
        } else {
            failure("This upstream MCP server is not assigned to the session's project")
        };
        if let Some(pending) = s.mcp_upstreams.pending.lock().unwrap().get_mut(&job) {
            pending.result = Some(result);
            pending.touched = Instant::now();
        }
    });
    Ok(json!({"pending":id}))
}
pub fn poll(s: &Session, args: Value) -> Result<Value> {
    let id = args
        .get("id")
        .and_then(Value::as_str)
        .ok_or_else(|| fail(StatusCode::BAD_REQUEST, "Provide an MCP call id"))?;
    let mut pending = s.mcp_upstreams.pending.lock().unwrap();
    let item = pending
        .get_mut(id)
        .ok_or_else(|| fail(StatusCode::NOT_FOUND, "MCP call is no longer pending"))?;
    item.touched = Instant::now();
    Ok(match &item.result {
        Some(result) => json!({"mcpResult":result}),
        None => json!({"pending":id}),
    })
}
fn ensure_active(s: &Session) -> Result<()> {
    let data = s.data.lock().unwrap();
    if !data.turn_active
        || data.lifecycle.suspended
        || data.lifecycle.archived
        || matches!(data.status.as_str(), "cancelling" | "closed" | "error")
    {
        return Err(fail(
            StatusCode::CONFLICT,
            "Upstream MCP calls require an active turn",
        ));
    }
    Ok(())
}
async fn invoke(
    app: &App,
    s: &Arc<Session>,
    config: &Server,
    call: Call,
    generation: u64,
) -> Result<Value> {
    let (client, tools) = discover(s, config).await?;
    let tool = tools
        .into_iter()
        .find(|tool| namespaced(&config.name, &tool.name) == call.name)
        .ok_or_else(|| {
            fail(
                StatusCode::NOT_FOUND,
                "Upstream MCP tool is no longer available",
            )
        })?;
    let route = format!("{}/{}", config.name, tool.name);
    let decision = Policy::compile(&config.permission_rules)
        .map_err(|e| fail(StatusCode::BAD_REQUEST, e))?
        .decide(&route);
    if decision.permission == Permission::Deny {
        app.store
            .lock()
            .unwrap()
            .audit(&s.id, "mcp.upstream", &route, "denied_by_rule")?;
        return Ok(failure(format!(
            "MCP route {route} is denied by permission rule {}",
            decision.rule_index.unwrap() + 1
        )));
    }
    let key = fingerprint(config, &tool);
    let allowed = decision.permission == Permission::Allow
        || s.mcp_upstreams.allowed.lock().unwrap().contains(&key);
    if !allowed {
        let id = uuid::Uuid::new_v4().to_string();
        let (answer, receiver) = oneshot::channel();
        let approval = Approval {
            request: json!({"toolCall":{"toolCallId":id,"title":format!("{} · {}", config.name, tool.name),"rawInput":{"server":config.name,"tool":tool.name,"arguments":call.arguments,"executionHost":"Agentworks service host"}},
                "options":[{"optionId":"allow-once","name":"Allow once","kind":"allow_once"},{"optionId":"allow-session","name":"Allow this tool for this session","kind":"allow_always"},{"optionId":"deny","name":"Deny","kind":"reject_once"}]}),
            kind: "permission",
            unsupported: None,
            answer,
        };
        {
            let mut approvals = s.approvals.lock().unwrap();
            ensure_active(s)?;
            let event = approval.event(&id);
            approvals.insert(id.clone(), approval);
            s.data.lock().unwrap().status = "waiting".into();
            s.emit("approval", event);
            s.emit("status", json!({"status":"waiting"}));
        }
        // Withdraw even when the future is dropped by cancellation or revocation.
        struct Withdraw(Arc<Session>, String);
        impl Drop for Withdraw {
            fn drop(&mut self) {
                crate::elicitation::withdraw(&self.0, &self.1);
            }
        }
        let _withdraw = Withdraw(s.clone(), id);
        let answer = tokio::time::timeout(APPROVAL_WAIT, receiver)
            .await
            .ok()
            .and_then(|r| r.ok())
            .flatten();
        match answer.as_ref().and_then(Value::as_str) {
            Some("allow-once") => {}
            Some("allow-session") => {
                let mut allowed = s.mcp_upstreams.allowed.lock().unwrap();
                if allowed.len() >= 2048 {
                    allowed.clear();
                }
                allowed.insert(key);
            }
            _ => return Ok(failure("Upstream MCP tool permission denied or withdrawn")),
        }
    }
    if !allowed {
        let current = tokio::time::timeout(DISCOVERY_WAIT, read_tools(&client, config))
            .await
            .map_err(|_| error("Upstream MCP definition check timed out"))??;
        if !current.iter().any(|candidate| {
            candidate.name == tool.name
                && fingerprint(config, candidate) == fingerprint(config, &tool)
        }) {
            return Err(fail(
                StatusCode::CONFLICT,
                "Upstream MCP tool definition changed during approval; call again to review it",
            ));
        }
    }
    ensure_active(s)?;
    if generation != s.mcp_upstreams.generation.load(Ordering::SeqCst)
        || !scoped(app, s).contains(config)
    {
        return Err(fail(
            StatusCode::FORBIDDEN,
            "Upstream MCP access was revoked",
        ));
    }
    app.store.lock().unwrap().audit(
        &s.id,
        "mcp.upstream",
        &format!("{}:{}", config.name, tool.name),
        "approved",
    )?;
    let result = tokio::time::timeout(
        CALL_WAIT,
        client.call_tool(
            CallToolRequestParams::new(tool.name.into_owned()).with_arguments(call.arguments),
        ),
    )
    .await;
    let result = match result {
        Ok(Ok(result)) => result,
        failed => {
            client.cancellation_token().cancel();
            return Err(error(if failed.is_err() {
                "Upstream MCP tool timed out; its outcome may be uncertain. Do not automatically retry."
            } else {
                "Upstream MCP call failed; its outcome may be uncertain. Check the upstream server before retrying."
            }));
        }
    };
    let mut value =
        serde_json::to_value(result).map_err(|_| error("Invalid upstream MCP result"))?;
    crate::secrets::scrub(&s.id, &mut value);
    if value.to_string().len() > 1024 * 1024 {
        return Err(error("Upstream MCP result exceeds the 1 MiB bridge limit"));
    }
    app.store.lock().unwrap().audit(
        &s.id,
        "mcp.upstream",
        &config.name,
        if value["isError"] == true {
            "tool_error"
        } else {
            "completed"
        },
    )?;
    Ok(value)
}

#[cfg(test)]
mod tests {
    use super::*;
    fn http() -> Server {
        serde_json::from_value(json!({"name":"docs","projectIds":["project"],"type":"http","url":"https://example.test/mcp","headersFromEnv":{"Authorization":"DOCS_AUTH"}})).unwrap()
    }
    #[test]
    fn validates_configuration_without_accepting_internal_credentials_or_protocol_headers() {
        let server = http();
        assert!(validate(std::slice::from_ref(&server)).is_ok());
        assert!(validate(&[server.clone(), server.clone()]).is_err());
        for (header, source) in [
            ("Authorization", "AGENTWORKS_MCP_TOKEN"),
            ("Authorization", "agentworks_mcp_token"),
            ("Mcp-Session-Id", "VALUE"),
            ("Host", "VALUE"),
            ("X-Token", "bad-name"),
        ] {
            let mut bad = server.clone();
            if let Transport::Http {
                headers_from_env, ..
            } = &mut bad.transport
            {
                *headers_from_env = BTreeMap::from([(header.into(), source.into())]);
            }
            assert!(validate(&[bad]).is_err(), "{header}: {source}");
        }
        for url in [
            "file:///etc/passwd",
            "https://user:password@example.test/mcp",
        ] {
            let mut bad = server.clone();
            if let Transport::Http { url: target, .. } = &mut bad.transport {
                *target = url.into();
            }
            assert!(validate(&[bad]).is_err());
        }
    }
    #[test]
    fn names_are_bounded_and_preserve_distinct_upstream_identities() {
        let names: HashSet<_> = ["a.b", "ab", "a/b", "💡", "a"]
            .map(|tool| namespaced("my-server", tool))
            .into_iter()
            .collect();
        assert_eq!(names.len(), 5);
        assert!(names.iter().all(|n| n.len() <= 64 && n.is_ascii()));
        assert_ne!(namespaced("one", "tool"), namespaced("two", "tool"));
    }
}
