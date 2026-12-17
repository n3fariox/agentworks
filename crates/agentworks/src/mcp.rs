//! Agentworks MCP bridge: authorization and durable state behind the stdio relay in
//! `agentworks_worker::mcp_proxy`.
use crate::{App, Session, communication as mail, communication::Actor};
use agent_client_protocol::schema::v1::{EnvVariable, McpServer, McpServerStdio};
use axum::{
    Json,
    extract::{Path, State},
    http::StatusCode,
};
use serde_json::{Value, json};
use std::{net::SocketAddr, sync::Arc, time::Duration};
use tokio::{
    io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader},
    net::TcpListener,
};

/// A stdio MCP server that every local session's harness launches itself, one
/// process per session, in the session's working directory and environment.
/// Unlike the gateway's upstream servers, calls are not proxied or approved by
/// Agentworks, and sessions on remote hosts do not get it.
#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct SessionServer {
    pub name: String,
    pub command: std::path::PathBuf,
    #[serde(default)]
    pub args: Vec<String>,
}

static SESSION_SERVERS: std::sync::RwLock<Vec<SessionServer>> = std::sync::RwLock::new(Vec::new());

/// Publishes the saved list; harnesses pick it up when they next start.
pub fn set_session_servers(servers: Vec<SessionServer>) {
    *SESSION_SERVERS.write().unwrap() = servers;
}

pub fn validate_session_servers(servers: &[SessionServer]) -> Result<(), String> {
    if servers.len() > 16 {
        return Err("Configure at most 16 session MCP servers".into());
    }
    let mut names = std::collections::HashSet::new();
    for server in servers {
        let name = &server.name;
        if name.is_empty()
            || name.len() > 64
            || !name
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_')
        {
            return Err(format!(
                "Invalid session MCP server name {name:?}: use 1-64 letters, digits, '-' or '_'"
            ));
        }
        if name == "agentworks" || !names.insert(name.as_str()) {
            return Err(format!(
                "Session MCP server name {name:?} is reserved or repeated"
            ));
        }
        if !server.command.is_absolute() {
            return Err(format!(
                "Session MCP server {name:?} needs an absolute command path"
            ));
        }
        if server.args.len() > 64 || server.args.iter().any(|a| a.len() > 4096) {
            return Err(format!(
                "Session MCP server {name:?} has too many or too long arguments"
            ));
        }
    }
    Ok(())
}

/// Harnesses do not agree on where they start stdio servers (Antigravity uses its
/// own working directory), so each one starts through `agentworks mcp-launch`,
/// which enters the session directory and then replaces itself with the server.
fn session_servers(
    host_id: &str,
    cwd: &std::path::Path,
    launcher: &std::path::Path,
) -> Vec<McpServer> {
    if host_id != "local" {
        return Vec::new();
    }
    let cwd = cwd.to_string_lossy().into_owned();
    SESSION_SERVERS
        .read()
        .unwrap()
        .iter()
        .map(|server| {
            let args = ["mcp-launch".to_owned(), cwd.clone()]
                .into_iter()
                .chain([server.command.to_string_lossy().into_owned()])
                .chain(server.args.iter().cloned())
                .collect();
            McpServer::Stdio(McpServerStdio::new(server.name.clone(), launcher).args(args))
        })
        .collect()
}

pub fn configuration(s: &Session) -> Vec<McpServer> {
    let mut servers = bridge(s);
    servers.extend(session_servers(
        &s.host_id,
        &s.cwd(),
        &std::env::current_exe().expect("executable path"),
    ));
    servers
}

fn is_windows_absolute(path: &str) -> bool {
    let bytes = path.as_bytes();
    if bytes.len() >= 3
        && bytes[0].is_ascii_alphabetic()
        && bytes[1] == b':'
        && matches!(bytes[2], b'\\' | b'/')
    {
        return true;
    }
    if let Some(rest) = path
        .strip_prefix(r"\\?\")
        .or_else(|| path.strip_prefix(r"\\.\"))
    {
        return !rest.is_empty();
    }
    if let Some(rest) = path.strip_prefix(r"\\").or_else(|| path.strip_prefix("//")) {
        let sep = |c| c == '\\' || c == '/';
        if let Some((server, share)) = rest.split_once(sep) {
            return !server.is_empty() && !share.is_empty() && !share.starts_with(sep);
        }
    }
    false
}

/// Checks command absoluteness against the remote worker's OS rather than the server's.
fn is_remote_absolute(platform: Option<&str>, path: &str) -> bool {
    if path.is_empty() || path.contains('\0') {
        return false;
    }
    if platform.is_some_and(|p| p == "windows" || p.starts_with("windows-")) {
        is_windows_absolute(path)
    } else {
        path.starts_with('/')
    }
}

fn remote_relay(worker: &Value) -> Option<(std::path::PathBuf, String)> {
    let relay = &worker["mcpRelay"];
    let (command, endpoint) = (relay["command"].as_str()?, relay["endpoint"].as_str()?);
    let address = endpoint.parse::<SocketAddr>().ok()?;
    if !address.ip().is_loopback() || !is_remote_absolute(worker["platform"].as_str(), command) {
        return None;
    }
    Some((command.into(), endpoint.to_owned()))
}

fn bridge(s: &Session) -> Vec<McpServer> {
    let (command, endpoint) = if s.host_id == "local" {
        (
            std::env::current_exe().expect("executable path"),
            s.mcp_endpoint.to_string(),
        )
    } else {
        let Some(live) = crate::hosts::registry().and_then(|hosts| hosts.live(&s.host_id)) else {
            return Vec::new();
        };
        let Some(relay) = remote_relay(live.worker()) else {
            return Vec::new();
        };
        relay
    };
    let server = McpServerStdio::new("agentworks", command)
        .args(vec!["mcp".into()])
        .env(vec![
            EnvVariable::new("AGENTWORKS_MCP_ENDPOINT", endpoint),
            EnvVariable::new("AGENTWORKS_MCP_TOKEN", s.mcp_token.lock().unwrap().clone()),
        ]);
    vec![McpServer::Stdio(server)]
}
fn invalid_message_id() -> (StatusCode, String) {
    crate::fail(
        StatusCode::BAD_REQUEST,
        "Invalid messageId: pass a message number or agentworks://messages/<n> URI",
    )
}
fn tool(name: &str, description: &str, properties: Value, required: &[&str]) -> Value {
    json!({"name":name,"description":description,"inputSchema":{"type":"object","properties":properties,"required":required,"additionalProperties":false}})
}
/// Session-only tools (self-authored completion reports, service restart) are never listed
/// for external controllers, regardless of stored grants.
fn tools(a: &mail::Access, session: bool, tasks_enabled: bool, orchestrates: bool) -> Value {
    tools_for(a, session, tasks_enabled, orchestrates, false)
}
fn tools_for(
    a: &mail::Access,
    session: bool,
    tasks_enabled: bool,
    orchestrates: bool,
    paired: bool,
) -> Value {
    let mut tools = Vec::new();
    let can_communicate = a.communicate || paired;
    if orchestrates {
        tools.push(tool("list_projects","List every project you orchestrate: id, slug, name, default directories per host (with host name and status), and session counts. Pass a slug or id as project, and a host as hostId, to start_session.",json!({}),&[]));
    }
    if session {
        tools.push(tool("list_session_secrets","List the credentials assigned to this session, what each is for and how to use it. Never returns values.",json!({}),&[]));
        tools.push(tool("run_with_secrets","Run a command with assigned secrets. Write {{secret:NAME}} in argv, env values, stdin or files, and {{file:KEY}} in argv or env for the path of a private temporary file from files. Runs without a shell, on the session's host, inside the session directory and outside the harness sandbox. Secret values are redacted from the output. Some secrets ask the user first.",json!({"argv":{"type":"array","items":{"type":"string"},"minItems":1},"env":{"type":"object","additionalProperties":{"type":"string"}},"files":{"type":"object","additionalProperties":{"type":"string"}},"stdin":{"type":"string"},"cwd":{"type":"string"},"timeoutSeconds":{"type":"integer","minimum":1,"maximum":3600}}),&["argv"]));
    }
    if session && a.share_secrets {
        tools.push(tool("share_secrets","Set which of your passable secrets another session in your scope has from you, by name. Replaces what you shared with it before; an empty list withdraws everything you shared. Copies are never looser than yours, never replace the user's assignments, and go when you lose yours.",json!({"sessionId":{"type":"string"},"secrets":{"type":"array","maxItems":16,"items":{"type":"object","properties":{"name":{"type":"string"},"delivery":{"type":"string","enum":["tool","environment"],"description":"Default tool. environment only if you have it as an environment variable."},"delegation":{"type":"string","enum":["restricted","passable"],"description":"Whether it may pass it on in turn. Default restricted."},"approval":{"type":"string","enum":["none","eachUse"],"description":"Default: yours. eachUse cannot be turned off."}},"required":["name"],"additionalProperties":false}}}),&["sessionId","secrets"]));
    }
    if a.enabled() || paired {
        tools.push(tool("list_sessions",if orchestrates {"List participating sessions in every project, each with projectId and projectSlug. Each has an id and an agentworks://sessions/<id> uri; tools accept either."} else {"List participating peers and their status in this project. Each has an id and an agentworks://sessions/<id> uri; tools accept either. Coordinators and archive controllers also see project sessions without messaging access. orchestrator, when present, is the cross-project orchestrator session you may also message."},json!({}),&[]));
    }
    if can_communicate {
        tools.push(tool("read_inbox","Read received and sent messages after a cursor. Messages and sessions carry agentworks:// uris that tools accept verbatim. Listing does not acknowledge or run a turn; use read_message to read one in full.",json!({"after":{"type":"integer","minimum":0}}),&[]));
        tools.push(tool("read_message","Read one message in full by number or agentworks://messages/<n> URI. Reading a message you received acknowledges it.",json!({"messageId":{"type":"string","description":"Message number or agentworks://messages/<n> URI, passed exactly as given in read_inbox or a prompt."}}),&["messageId"]));
        tools.push(tool("send_message","Persist a message to a participating project peer. Wakes it once idle unless its human disabled inbox turns; never interrupts a running turn. Set expectReply to be woken by its reply even if yours are disabled. Reuse requestId only for the same message.",json!({"recipient":{"type":"string","description":"Session ID or agentworks://sessions/<id> URI, passed exactly as given in list_sessions or a prompt."},"text":{"type":"string","maxLength":16384},"requestId":{"type":"string","maxLength":100},"replyTo":{"type":"string","description":"Message number or agentworks://messages/<n> URI, passed exactly as given in read_inbox or a prompt."},"expectReply":{"type":"boolean","description":"Wake you with the recipient's first reply (a message with replyTo set to this one), even if you are idle. Use for requests you are waiting on, such as reviews."}}),&["recipient","text","requestId"]));
        tools.push(tool("acknowledge_message","Acknowledge receipt of a message in your own inbox; does not indicate task completion.",json!({"messageId":{"type":"string","description":"Message number or agentworks://messages/<n> URI, passed exactly as given in read_inbox or a prompt."}}),&["messageId"]));
    }
    if can_communicate && session {
        tools.push(tool("report_completion", "Persist your own completion claim. Does not review, merge, test, or change turn status. Reuse requestId only for identical payloads.", json!({"status":{"type":"string","enum":["completed","blocked"]},"summary":{"type":"string","maxLength":4096},"branch":{"type":"string","maxLength":256},"commit":{"type":"string","pattern":"^([0-9a-fA-F]{40}|[0-9a-fA-F]{64})$"},"checks":{"type":"array","maxItems":32,"items":{"type":"object","properties":{"name":{"type":"string","maxLength":256},"result":{"type":"string","maxLength":2048}},"required":["name","result"],"additionalProperties":false}},"requestId":{"type":"string","maxLength":100}}), &["status","summary","requestId"]));
    }
    if can_communicate || mail::coordinator(a) {
        tools.push(tool("get_completion", "Read the latest agent claim for yourself or a permitted same-project session. Claims are not proof of review or success.", json!({"sessionId":{"type":"string","description":"Session ID or agentworks://sessions/<id> URI, passed exactly as given in list_sessions or a prompt."}}), &[]));
    }
    let task_id = json!({"oneOf":[{"type":"integer","minimum":1},{"type":"string","pattern":"^agentworks://projects/[^/]+/tasks/[1-9][0-9]*$"}]});
    if tasks_enabled && (a.communicate || mail::coordinator(a)) {
        tools.push(tool(
            "list_tasks",
            "List open tickets in your current project, with display keys and stable URIs. Set includeDone to also read completed tickets.",
            json!({"includeDone":{"type":"boolean","default":false}}),
            &[],
        ));
        tools.push(tool(
            "get_task",
            "Read a project ticket. Copy its numeric id or canonical URI, not its display key.",
            json!({"taskId":task_id}),
            &["taskId"],
        ));
    }
    if tasks_enabled && session && mail::coordinator(a) {
        tools.push(tool("create_task", "Create a project ticket with a Markdown body. Coordinator communication access required. Reuse requestId only for identical input.", json!({"title":{"type":"string","maxLength":160},"body":{"type":"string","maxLength":16384},"status":{"type":"string","enum":["open","done"]},"requestId":{"type":"string","maxLength":100}}), &["title","requestId"]));
        tools.push(tool("update_task", "Edit a ticket using its current revision. Markdown body. Refresh after a revision conflict; reuse requestId only for identical input.", json!({"taskId":task_id,"revision":{"type":"integer","minimum":1},"title":{"type":"string","maxLength":160},"body":{"type":"string","maxLength":16384},"status":{"type":"string","enum":["open","done"]},"requestId":{"type":"string","maxLength":100}}), &["taskId","revision","requestId"]));
        tools.push(tool("delete_task", "Permanently delete a project ticket using its current revision. Reuse requestId only for identical input.", json!({"taskId":task_id,"revision":{"type":"integer","minimum":1},"requestId":{"type":"string","maxLength":100}}), &["taskId","revision","requestId"]));
    }
    if a.restart_service && session {
        tools.push(tool("get_service_status", "Read global service activity and durable restart/handoff outcomes. Requires live restartService grant.",json!({}), &[]));
        tools.push(tool(
            "cancel_service_restart",
            "Cancel your own pending global restart or native handoff.",
            json!({"requestId":{"type":"string"}}),
            &["requestId"],
        ));
        tools.push(tool("restart_service", "GLOBAL service restart. Explicit human restartService grant required. Returns durable identity immediately. wait drains all sessions; interrupt stops all harnesses. Optional handoff resumes only your saved native context once, after finishing this turn.", json!({"requestId":{"type":"string"},"mode":{"type":"string","enum":["wait","interrupt"]},"expiresInSeconds":{"type":"integer","minimum":5,"maximum":900},"release":{"type":"string"},"handoff":{"type":"boolean"},"handoffDeadline":{"type":"integer"}}), &["requestId","mode","expiresInSeconds"]));
    }
    if a.start_sessions {
        let mut provider_choices: Vec<&str> = agentworks_runtime::remote::PROVIDERS.to_vec();
        provider_choices.push("auto");
        tools.push(tool("start_session","Start a session using the project's configured communication role; no grants are copied from the caller. Does not submit a prompt unless prompt is provided. Omit provider (or pass 'auto') to use the session router when configured; if routing is set to always, explicit provider and model choices are overridden. Reuse requestId on retry.",json!({"provider":{"type":"string","enum":provider_choices,"description":"Agent harness ID or 'auto'. May be omitted when session routing is enabled; ignored when routing is set to always."},"cwd":{"type":"string"},"inheritResumePolicy":{"type":"boolean","default":false},"title":{"type":"string"},"description":{"type":"string","maxLength":8192,"description":"Optional task description scored by the session router without submitting a turn."},"prompt":{"type":"string","maxLength":100000,"description":"Optional initial prompt queued when the session starts and scored by the session router."},"model":{"type":"string"},"modelProvider":{"type":"string"},"requestId":{"type":"string","maxLength":50},"project":{"type":"string","description":"Project ID or slug from list_projects. Required for the orchestrator; otherwise only your own project."},"hostId":{"type":"string","description":"Host ID or name from list_hosts. Defaults to your own host. cwd must be inside that host's roots, and the harness must be installed there."},"workspace":{"type":"object","properties":{"mode":{"type":"string","enum":["directory","newWorktree","existingWorktree"]},"branch":{"type":"string"},"baseRef":{"type":"string"},"path":{"type":"string"}},"required":["mode"],"additionalProperties":false},"secrets":{"type":"array","maxItems":16,"description":"Your passable secrets (see list_session_secrets) for the new session, by name. Its copies are never looser than yours and go when you lose yours.","items":{"type":"object","properties":{"name":{"type":"string"},"delivery":{"type":"string","enum":["tool","environment"],"description":"Default tool. environment only if you have it as an environment variable."},"delegation":{"type":"string","enum":["restricted","passable"],"description":"Whether it may pass it on in turn. Default restricted."},"approval":{"type":"string","enum":["none","eachUse"],"description":"Default: yours. eachUse cannot be turned off."}},"required":["name"],"additionalProperties":false}}}),&["cwd","requestId"]));
    }
    if a.start_sessions {
        tools.push(tool("list_hosts","List the hosts you can start sessions on: local and enrolled remote hosts, with connection status, allowed roots and installed harnesses.",json!({}),&[]));
    }
    if a.prompt_sessions {
        tools.push(tool("prompt_session","Submit a new turn to an idle session in this project; starts model work. A sleeping session is woken and asks you to retry shortly. Reuse requestId on retry.",json!({"sessionId":{"type":"string","description":"Session ID or agentworks://sessions/<id> URI, passed exactly as given in list_sessions or a prompt."},"text":{"type":"string"},"requestId":{"type":"string","maxLength":50}}),&["sessionId","text","requestId"]));
    }
    if (session && mail::coordinator(a)) || (!session && a.archive_sessions) {
        tools.push(tool("archive_session", "Archive a session in this controller’s project. Stops its terminal. Default worktree cleanup removes only safe, clean owned worktrees and retains dirty, busy or unsafe worktrees. Does not merge or delete branches. No unarchive or cleanup override is available.", json!({"sessionId":{"type":"string","minLength":1,"description":"Session ID or agentworks://sessions/<id> URI."}}), &["sessionId"]));
    }
    if a.cancel_sessions {
        tools.push(tool(
            "cancel_session",
            "Request cancellation of a running turn in this project.",
            json!({"sessionId":{"type":"string","description":"Session ID or agentworks://sessions/<id> URI, passed exactly as given in list_sessions or a prompt."}}),
            &["sessionId"],
        ));
    }
    if a.run_automations || a.manage_automations {
        tools.push(tool(
            "list_automations",
            "List existing automation names and IDs in this project. With manageAutomations, also triggers, next runs, revisions and agent authors.",
            json!({}),
            &[],
        ));
        let target = json!({"automationId":{"type":"string"}});
        tools.push(tool(
            "get_automation",
            "Read one project automation's full definition, revision and next run.",
            target.clone(),
            &["automationId"],
        ));
        tools.push(tool("list_automation_runs", "Read up to 100 recent runs and scheduled occurrences (started, missed or skipped, with reasons) of a project automation.", target, &["automationId"]));
    }
    if a.run_automations {
        tools.push(tool("run_automation","Run an existing automation in this project. Reuse requestId on retry. No grant is inherited by the run.",json!({"automationId":{"type":"string"},"requestId":{"type":"string","maxLength":50}}),&["automationId","requestId"]));
    }
    if a.manage_automations {
        let workflow = json!({"type":"object","description":"Recipe: {version:1, trigger:{kind:'manual'} or {kind:'schedule',timeZone:'Europe/Berlin',at:'09:30',days:[1..7 ISO weekdays],missed:'skip'|'runOnce'} or {kind:'once',timeZone,at:'YYYY-MM-DDTHH:MM' local, 1 minute to 1 year ahead,missed,afterRun:'complete' (pause, keep) |'delete'} or {kind:'script',script:'github_review.star',handler:'default',parameters:{host:'github.com',repo:'owner/repo',account:'login'}} (requires an enabled main-host account; unattended dispatch also requires promptSessions; ambiguous session matches are skipped), steps:[{kind:'agent',text}] or one {kind:'message',recipient:'orchestrator' or session ID/URI,text} to queue input on an existing session (1-20, run in order in one turn)}. See docs/SCHEDULED-AUTOMATIONS.md."});
        let fields = |update: bool| {
            let mut provider_choices: Vec<&str> = agentworks_runtime::remote::PROVIDERS.to_vec();
            provider_choices.push("auto");
            let mut p = json!({"requestId":{"type":"string","maxLength":100},"name":{"type":"string","maxLength":80},"provider":{"type":"string","enum":provider_choices},"model":{"type":"string"},"modelProvider":{"type":"string"},"cwd":{"type":"string","description":"Run directory on your host; must be inside its allowed roots."},"enabled":{"type":"boolean","default":true},"source":{"type":"string","description":"Self-contained Starlark automation source. Use agent.register_schedule for time-based handlers; configuration comes from registered settings."},"scriptName":{"type":"string"},"prompt":{"type":"string","description":"Single instruction; use workflow for steps or a schedule."},"workflow":workflow.clone()});
            if update {
                p["automationId"] = json!({"type":"string"});
                p["revision"] = json!({"type":"integer","description":"Revision from get_automation; a stale revision is rejected."});
            }
            p
        };
        tools.push(tool("create_automation", "Create an automation in this project on your host. Supply source (self-contained Starlark), or name/provider/cwd with prompt or workflow. Requires manageAutomations and startSessions. Scheduled runs act on your current authority. Orchestrator management access follows the live slot; its execution grants are still required. Other authors must keep their grants and project membership. Runs use the project/global default communication role rather than inheriting author grants. Reuse requestId only for an identical retry.", fields(false), &["requestId"]));
        tools.push(tool("update_automation", "Replace an agent-created automation's definition. Pass the current revision. Reuse requestId only for an identical retry.", fields(true), &["requestId","automationId","revision"]));
        tools.push(tool("set_automation_enabled", "Pause (enabled=false) any project automation, or resume an agent-created one. Resuming never runs occurrences missed while paused.", json!({"requestId":{"type":"string","maxLength":100},"automationId":{"type":"string"},"enabled":{"type":"boolean"}}), &["requestId","automationId","enabled"]));
        tools.push(tool(
            "delete_automation",
            "Delete an agent-created automation. Run history is kept.",
            json!({"requestId":{"type":"string","maxLength":100},"automationId":{"type":"string"}}),
            &["requestId", "automationId"],
        ));
    }
    if orchestrates {
        scope_everywhere(&mut tools);
    }
    json!({"tools":tools})
}
/// The orchestrator's tools act on every project: say so, and let project-scoped ones
/// name the project.
fn scope_everywhere(tools: &mut [Value]) {
    const NAMED: &[&str] = &[
        "list_tasks",
        "get_task",
        "create_task",
        "update_task",
        "delete_task",
        "list_automations",
        "create_automation",
        "update_automation",
        "set_automation_enabled",
        "delete_automation",
    ];
    for t in tools.iter_mut() {
        let name = t["name"].as_str().unwrap_or_default().to_owned();
        if let Some(d) = t["description"].as_str() {
            let d = d
                .replace("in this controller’s project", "in any project")
                .replace("in your current project", "in the given project")
                .replace("in this project", "in any project")
                .replace("a permitted same-project session", "any session");
            t["description"] = json!(d);
        }
        if NAMED.contains(&name.as_str()) {
            let required = matches!(
                name.as_str(),
                "list_tasks" | "create_task" | "create_automation"
            );
            t["inputSchema"]["properties"]["project"] = json!({"type":"string","description":if required {"Project slug or ID from list_projects."} else {"Project slug or ID; optional for updates/deletion when the target identifies its project."}});
            if required
                && name != "list_automations"
                && let Some(r) = t["inputSchema"]["required"].as_array_mut()
            {
                r.push(json!("project"));
            }
        }
    }
}
fn field(v: &Value, name: &str) -> mail::Result<String> {
    v[name]
        .as_str()
        .filter(|v| !v.is_empty())
        .map(str::to_owned)
        .ok_or_else(|| crate::fail(StatusCode::BAD_REQUEST, format!("Missing {name}")))
}
fn request_id(v: &Value) -> mail::Result<String> {
    let id = field(v, "requestId")?;
    if id.len() > 50 {
        return Err(crate::fail(
            StatusCode::BAD_REQUEST,
            "requestId must be at most 50 bytes",
        ));
    }
    Ok(id)
}
fn session_only(a: &Actor) -> mail::Result<&std::sync::Arc<Session>> {
    a.session.as_ref().ok_or_else(|| {
        crate::fail(
            StatusCode::FORBIDDEN,
            "Only Agentworks sessions can use this operation; controllers are not sessions",
        )
    })
}
#[derive(serde::Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct ArchiveSession {
    session_id: String,
}

async fn dispatch(app: &App, a: &Actor, operation: &str, args: Value) -> mail::Result<Value> {
    let grants = mail::actor_access(app, a)?;
    match operation {
        "tools/list" => {
            let orchestrates = mail::actor_orchestrates(app, a);
            let tasks_enabled =
                app.catalog.lock().unwrap().data.projects.iter().any(|p| {
                    p.tasks_enabled && (orchestrates || a.project.as_deref() == Some(&p.id))
                });
            let mut listed = tools_for(
                &grants,
                a.session.is_some(),
                tasks_enabled,
                orchestrates,
                mail::is_paired(a),
            );
            listed["tools"]
                .as_array_mut()
                .unwrap()
                .extend(crate::mcp_upstreams::tools(app, a).await?);
            Ok(listed)
        }
        "upstream_call" => crate::mcp_upstreams::start(app, session_only(a)?, args),
        "upstream_poll" => crate::mcp_upstreams::poll(session_only(a)?, args),
        "list_tasks" | "get_task" | "create_task" | "update_task" | "delete_task" => {
            crate::tasks::agent(app, a, args, operation)
        }
        "get_service_status" => {
            mail::require(app, session_only(a)?, "restart_service")?;
            crate::service_restart::status(State(app.clone()))
                .await
                .map(|j| j.0)
        }
        "cancel_service_restart" => {
            let s = session_only(a)?;
            mail::require(app, s, "restart_service")?;
            crate::service_restart::cancel_own(app, &s.id, &field(&args, "requestId")?).await
        }
        "restart_service" => {
            let s = session_only(a)?;
            mail::require(app, s, "restart_service")?;
            let req = serde_json::from_value(args)
                .map_err(|_| crate::fail(StatusCode::BAD_REQUEST, "Invalid restart request"))?;
            crate::service_restart::request(app, &s.id, req).await
        }
        "list_sessions" => mail::peers_as(app, a),
        "list_projects" => mail::projects(app, a),
        "list_hosts" => {
            mail::require_actor(app, a, "start_sessions")?;
            Ok(crate::hosts::agent_list(app))
        }
        "list_session_secrets" => crate::secrets::agent_list(app, &session_only(a)?.id),
        "share_secrets" => {
            mail::require_actor(app, a, "share_secrets")?;
            let giver = session_only(a)?;
            let target = mail::peer_for(app, a, &field(&args, "sessionId")?)?;
            let requests = crate::secrets::delegates(args.get("secrets"))?;
            crate::secrets::share(app, giver, &target, &requests).await
        }
        "resolve_secrets" => crate::secrets::resolve_use(app, session_only(a)?, args),
        "read_inbox" => {
            if !mail::is_paired(a) {
                mail::require_actor(app, a, "communicate")?;
            }
            let after = args
                .get("after")
                .map(|v| {
                    v.as_i64()
                        .ok_or_else(|| crate::fail(StatusCode::BAD_REQUEST, "Invalid cursor"))
                })
                .transpose()?
                .unwrap_or(0);
            app.store.lock().unwrap().mailbox(&a.id, after)
        }
        "report_completion" => {
            let req = serde_json::from_value(args).map_err(|_| {
                crate::fail(StatusCode::BAD_REQUEST, "Invalid completion report fields")
            })?;
            crate::completion::report(app, session_only(a)?, req)
        }
        "get_completion" => {
            let req = serde_json::from_value(args).map_err(|_| {
                crate::fail(StatusCode::BAD_REQUEST, "Invalid completion query fields")
            })?;
            crate::completion::get(app, a, req)
        }
        "send_message" => {
            let req = serde_json::from_value(args)
                .map_err(|_| crate::fail(StatusCode::BAD_REQUEST, "Invalid message fields"))?;
            mail::send_as(app, a, req)
        }
        "acknowledge_message" => {
            if !mail::is_paired(a) {
                mail::require_actor(app, a, "communicate")?;
            }
            let id = mail::message_ref(&args["messageId"]).ok_or_else(invalid_message_id)?;
            let result = mail::acknowledge(app, &a.id, id)?;
            if let Some(s) = &a.session {
                mail::mailbox_updated(app, s, id);
            }
            Ok(result)
        }
        "read_message" => {
            if !mail::is_paired(a) {
                mail::require_actor(app, a, "communicate")?;
            }
            let id = mail::message_ref(&args["messageId"]).ok_or_else(invalid_message_id)?;
            let message = app.store.lock().unwrap().read_message(&a.id, id)?;
            if let Some(s) = &a.session {
                mail::mailbox_updated(app, s, id);
            }
            Ok(message)
        }
        "start_session" => {
            mail::require_actor(app, a, "start_sessions")?;
            let requested_secrets = crate::secrets::delegates(args.get("secrets"))?;
            let secrets = if requested_secrets.is_empty() {
                Vec::new()
            } else {
                crate::secrets::delegation(app, &session_only(a)?.id, &requested_secrets)?
            };
            let scope = match args.get("project").and_then(Value::as_str) {
                Some(r) if mail::actor_orchestrates(app, a) => mail::project_ref(app, r)?,
                Some(r) if a.project.is_some() && a.project == mail::project_ref(app, r).ok() => {
                    a.project.clone().unwrap()
                }
                Some(_) => {
                    return Err(crate::fail(
                        StatusCode::FORBIDDEN,
                        "Only the orchestrator can start sessions in another project",
                    ));
                }
                None => a.project.clone().ok_or_else(|| {
                    crate::fail(
                        StatusCode::FORBIDDEN,
                        if mail::actor_orchestrates(app, a) {
                            "Pass project (an ID or slug from list_projects)"
                        } else {
                            "Assign a project before starting agents"
                        },
                    )
                })?,
            };
            let request = request_id(&args)?;
            let previous = app.store.lock().unwrap().control_start(&a.id, &request)?;
            if let Some(id) = previous {
                if id.is_empty() {
                    return Err(crate::fail(
                        StatusCode::GONE,
                        "Previously started session was deleted",
                    ));
                }
                let prior = mail::peer_for(app, a, &id)?;
                if prior
                    .data
                    .lock()
                    .unwrap()
                    .control_origin
                    .as_ref()
                    .is_some_and(|o| !o.payload.is_null() && o.payload != args)
                {
                    return Err(crate::fail(
                        StatusCode::CONFLICT,
                        "Request ID already used for a different session",
                    ));
                }
                return Ok(prior.meta());
            }
            if args
                .get("inheritResumePolicy")
                .is_some_and(|v| !v.is_boolean())
            {
                return Err(crate::fail(
                    StatusCode::BAD_REQUEST,
                    "inheritResumePolicy must be a boolean",
                ));
            }
            if args["inheritResumePolicy"].as_bool() == Some(true)
                && mail::actor_orchestrates(app, a)
            {
                // Limit resume follows lineage within one project; the orchestrator has none.
                return Err(crate::fail(
                    StatusCode::BAD_REQUEST,
                    "inheritResumePolicy is not available to the orchestrator",
                ));
            }
            let inherited_resume = if args["inheritResumePolicy"].as_bool().unwrap_or(false) {
                Some(crate::limit_resume::inherit(session_only(a)?)?)
            } else {
                None
            };
            let req = crate::Create {
                resume_policy: None,
                inherited_resume,
                workspace: args
                    .get("workspace")
                    .map(|v| serde_json::from_value(v.clone()))
                    .transpose()
                    .map_err(|_| crate::fail(StatusCode::BAD_REQUEST, "Invalid workspace"))?,
                request_id: None,
                agent_access: None,
                role: None,
                inherited_role: None,
                provider: args["provider"]
                    .as_str()
                    .map(str::trim)
                    .unwrap_or("")
                    .to_owned(),
                cwd: field(&args, "cwd")?,
                title: args["title"].as_str().map(str::to_owned),
                description: args["description"].as_str().map(str::to_owned),
                prompt: args["prompt"].as_str().map(str::to_owned),
                model: args["model"].as_str().map(str::to_owned),
                model_provider: args["modelProvider"].as_str().map(str::to_owned),
                project_id: Some(scope),
                // Defaults to the caller's host; any enrolled host may be named, so a
                // coordinator can, say, start a build on another platform.
                host_id: Some(match args.get("hostId").and_then(Value::as_str) {
                    Some(r) => crate::hosts::agent_ref(app, r)?,
                    None => a
                        .session
                        .as_ref()
                        .map_or_else(|| "local".into(), |s| s.host_id.clone()),
                }),
                external_id: None,
                external_host: false,
                automation: None,
                queued_prompt: None,
                control_origin: Some(mail::ControlOrigin {
                    actor: a.id.clone(),
                    request,
                    payload: args.clone(),
                    actor_title: a.session.is_none().then(|| a.title.clone()),
                }),
                fork: None,
                secrets,
                ..Default::default()
            };
            crate::create_session(State(app.clone()), Json(req))
                .await
                .map(|j| j.0)
        }
        "prompt_session" => {
            mail::require_actor(app, a, "prompt_sessions")?;
            let target = mail::peer_for(app, a, &field(&args, "sessionId")?)?;
            if target.id == a.id {
                return Err(crate::fail(
                    StatusCode::BAD_REQUEST,
                    "Cannot prompt your own active session",
                ));
            }
            // The bridge holds communication_lock, which a waking harness needs for
            // its own MCP connection, so start the wake here and let the caller retry.
            if let Ok(s) = crate::session(app, &target.id)
                && crate::idle_sleep::asleep(&s)
            {
                crate::idle_sleep::start_waking(app, &s).await?;
                return Err(crate::fail(
                    StatusCode::CONFLICT,
                    "That session was asleep and is waking up; call prompt_session again in a few seconds",
                ));
            }
            let request = request_id(&args)?;
            crate::prompt(
                State(app.clone()),
                Path(target.id.clone()),
                Json(crate::Prompt {
                    initiated_by: Some(a.id.clone()),
                    initiator_title: a.session.is_none().then(|| a.title.clone()),
                    text: field(&args, "text")?,
                    request_id: format!("mcp:{}:{}", a.id, request),
                    attachments: Vec::new(),
                }),
            )
            .await
            .map(|j| j.0)
        }
        "archive_session" => {
            mail::require_actor(app, a, "archive_sessions")?;
            let req: ArchiveSession = serde_json::from_value(args).map_err(|_| {
                crate::fail(StatusCode::BAD_REQUEST, "Invalid archive request fields")
            })?;
            if req.session_id.is_empty() {
                return Err(crate::fail(StatusCode::BAD_REQUEST, "Missing sessionId"));
            }
            // The bridge holds communication_lock through this call, serializing
            // project reassignment/deletion and controller revocation.
            let target = mail::peer_for(app, a, &req.session_id)?;
            crate::lifecycle::update(
                State(app.clone()),
                Path(target.id.clone()),
                Json(crate::lifecycle::Update::archive()),
            )
            .await
            .map(|j| j.0)
        }
        "cancel_session" => {
            mail::require_actor(app, a, "cancel_sessions")?;
            let target = mail::peer_for(app, a, &field(&args, "sessionId")?)?;
            if target.id == a.id {
                return Err(crate::fail(
                    StatusCode::BAD_REQUEST,
                    "Use your harness cancellation instead",
                ));
            }
            crate::cancel(
                State(app.clone()),
                Path(target.id.clone()),
                axum::extract::Query(crate::CancelTarget::default()),
            )
            .await
            .map(|j| j.0)
        }
        "list_automations"
        | "get_automation"
        | "list_automation_runs"
        | "create_automation"
        | "update_automation"
        | "set_automation_enabled"
        | "delete_automation" => crate::automations::agent(app, a, operation, args).await,
        "run_automation" => {
            mail::require_actor(app, a, "run_automations")?;
            let everywhere = mail::actor_orchestrates(app, a);
            let scope = a.project.clone();
            if scope.is_none() && !everywhere {
                return Err(crate::fail(StatusCode::FORBIDDEN, "Assign a project first"));
            }
            let defs = app
                .store
                .lock()
                .unwrap()
                .usable_automations()
                .map_err(|_| {
                    crate::fail(StatusCode::INTERNAL_SERVER_ERROR, "Cannot read automations")
                })?;
            let id = field(&args, "automationId")?;
            if !defs.iter().any(|d| {
                d.id == id && d.project_id.is_some() && (everywhere || d.project_id == scope)
            }) {
                return Err(crate::fail(
                    StatusCode::FORBIDDEN,
                    "Automation is outside this project",
                ));
            }
            let request = request_id(&args)?;
            crate::automations::run(
                State(app.clone()),
                Path(id),
                Json(crate::automations::Run {
                    initiated_by: Some(a.id.clone()),
                    request_id: format!("mcp:{}:{}", a.id, request),
                }),
            )
            .await
            .map(|j| j.0)
        }
        _ => Err(crate::fail(
            StatusCode::FORBIDDEN,
            "Agentworks operation is not exposed to agents",
        )),
    }
}
pub async fn serve_bridge(app: App, listener: TcpListener) {
    let slots = Arc::new(tokio::sync::Semaphore::new(16));
    loop {
        let Ok((socket, _)) = listener.accept().await else {
            break;
        };
        let Ok(slot) = slots.clone().try_acquire_owned() else {
            drop(socket);
            continue;
        };
        let app = app.clone();
        tokio::spawn(async move {
            let _slot = slot;
            let _=tokio::time::timeout(Duration::from_secs(15),async {
                let (read,mut write)=socket.into_split();let mut bytes=Vec::new();
                BufReader::new(read).take(65537).read_until(b'\n',&mut bytes).await?;
                if bytes.len()>65536 || bytes.last()!=Some(&b'\n'){return Ok::<_,std::io::Error>(());}
                let Ok(v)=serde_json::from_slice::<Value>(&bytes) else {return Ok(())};
                let token=v["token"].as_str().unwrap_or("");
                // Upstream discovery performs network I/O; never hold the communication gate while it waits.
                let operation=v["operation"].as_str().unwrap_or("");
                let _gate=if operation == "tools/list" {None} else {Some(app.communication_lock.lock().await)};
                // Controller tokens resolve only to live controllers, never to a session identity.
                let controller=crate::controllers::is_token(token);
                let actor=if controller {
                    app.store.lock().unwrap().controller_by_token(token).ok().flatten().map(|c|Actor::controller(&c))
                } else {
                    app.sessions.lock().unwrap().values().find(|s|s.mcp_token.lock().unwrap().as_str()==token).map(Actor::of)
                };
                let response=if let Some(s)=actor {
                    let operation=v["operation"].as_str().unwrap_or("");
                    let mutation=!matches!(operation,"tools/list"|"read_inbox"|"list_sessions"|"list_automations"|"get_automation"|"list_automation_runs"|"get_completion"|"list_projects"|"list_hosts"|"get_service_status"|"list_tasks"|"get_task"|"list_session_secrets"|"resolve_secrets"|"upstream_poll");
                    let action=operation.chars().take(80).collect::<String>();
                    let argument_target=v["arguments"]["sessionId"].as_str().or(v["arguments"]["recipient"].as_str()).or(v["arguments"]["automationId"].as_str()).unwrap_or("").chars().take(128).collect::<String>();
                    let request=v["arguments"]["requestId"].as_str().unwrap_or("").chars().take(100).collect::<String>();
                    if mutation {app.store.lock().unwrap().audit(&s.id,&action,&argument_target,&format!("requested:{request}")).map_err(|_|std::io::Error::other("Audit persistence failed"))?;}
                    let result=dispatch(&app,&s,operation,v["arguments"].clone()).await;
                    if mutation || result.is_err() {
                        let target=if operation=="start_session" {result.as_ref().ok().and_then(|v|v["id"].as_str()).unwrap_or(&argument_target)}else{&argument_target};
                        let outcome=if result.is_ok(){"accepted"}else{"rejected"};
                        app.store.lock().unwrap().audit(&s.id,&action,target,outcome).map_err(|_|std::io::Error::other("Audit persistence failed"))?;
                    }
                    match result {Ok(v)=>v,Err((code,message))=>json!({"error":{"status":code.as_u16(),"message":message}})}
                } else if controller {json!({"error":{"status":401,"message":"Agentworks controller credential is invalid or revoked"}})
                } else {json!({"error":{"status":401,"message":"Agentworks session credential expired"}})};
                let mut output=serde_json::to_vec(&response)?;output.push(b'\n');write.write_all(&output).await?;Ok(())
            }).await;
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn remote_relay_validates_command_path_for_worker_platform() {
        for (platform, command) in [
            ("windows-x86_64", r"c:\Users\alice\agentworks-worker.exe"),
            (
                "windows-aarch64",
                r"C:\Users\alice\AppData\Local\agentworks\agentworks-worker.exe",
            ),
            ("windows-x86_64", "C:/agentworks/agentworks-worker.exe"),
            ("windows-x86_64", r"\\?\C:\agentworks-worker.exe"),
            ("windows-x86_64", r"\\server\share\agentworks-worker.exe"),
            ("linux-x86_64", "/usr/local/bin/agentworks"),
            ("macos-aarch64", "/opt/agentworks/agentworks"),
        ] {
            let worker = json!({
                "platform": platform,
                "mcpRelay": {
                    "command": command,
                    "endpoint": "127.0.0.1:45123",
                },
            });
            assert_eq!(
                remote_relay(&worker),
                Some((
                    std::path::PathBuf::from(command),
                    "127.0.0.1:45123".to_owned()
                )),
                "{platform} {command}"
            );
        }

        for (platform, command, endpoint) in [
            ("windows-x86_64", "agentworks-worker.exe", "127.0.0.1:45123"),
            (
                "windows-x86_64",
                r"C:agentworks-worker.exe",
                "127.0.0.1:45123",
            ),
            (
                "windows-x86_64",
                r"\agentworks-worker.exe",
                "127.0.0.1:45123",
            ),
            (
                "windows-x86_64",
                "/usr/local/bin/agentworks",
                "127.0.0.1:45123",
            ),
            ("windows-x86_64", r"\\server\", "127.0.0.1:45123"),
            ("windows-x86_64", r"\\?\", "127.0.0.1:45123"),
            (
                "linux-x86_64",
                r"C:\agentworks-worker.exe",
                "127.0.0.1:45123",
            ),
            ("linux-x86_64", "agentworks", "127.0.0.1:45123"),
            (
                "windows-x86_64",
                "C:\\agentworks-worker.exe\0",
                "127.0.0.1:45123",
            ),
            (
                "windows-x86_64",
                r"C:\agentworks-worker.exe",
                "10.0.0.2:45123",
            ),
        ] {
            let worker = json!({
                "platform": platform,
                "mcpRelay": {
                    "command": command,
                    "endpoint": endpoint,
                },
            });
            assert_eq!(
                remote_relay(&worker),
                None,
                "{platform} {command} {endpoint}"
            );
        }

        let (command, endpoint) = remote_relay(&json!({
            "platform": "windows-x86_64",
            "mcpRelay": {
                "command": r"c:\Users\alice\agentworks-worker.exe",
                "endpoint": "127.0.0.1:45123",
            },
        }))
        .unwrap();
        assert_eq!(endpoint, "127.0.0.1:45123");
        let server = McpServer::Stdio(
            McpServerStdio::new("agentworks", command)
                .args(vec!["mcp".into()])
                .env(vec![EnvVariable::new("AGENTWORKS_MCP_ENDPOINT", endpoint)]),
        );
        assert_eq!(
            serde_json::to_value(server).unwrap(),
            json!({
                "name": "agentworks",
                "command": r"c:\Users\alice\agentworks-worker.exe",
                "args": ["mcp"],
                "env": [{"name": "AGENTWORKS_MCP_ENDPOINT", "value": "127.0.0.1:45123"}],
            })
        );
    }

    #[test]
    fn session_servers_launch_in_the_session_directory_on_the_local_host_only() {
        let server = |name: &str, command: &str| SessionServer {
            name: name.into(),
            command: command.into(),
            args: vec!["--flag".into()],
        };
        assert!(validate_session_servers(&[server("bazel", "/bin/bazel-mcp")]).is_ok());
        for invalid in [
            vec![server("agentworks", "/bin/x")],
            vec![server("bazel", "bazel-mcp")],
            vec![server("has space", "/bin/x")],
            vec![server("bazel", "/bin/a"), server("bazel", "/bin/b")],
        ] {
            assert!(validate_session_servers(&invalid).is_err());
        }
        // The only test that sets the list; the others leave it empty.
        set_session_servers(vec![server("bazel", "/bin/bazel-mcp")]);
        let launcher = std::path::Path::new("/opt/agentworks");
        let cwd = std::path::Path::new("/work/tree");
        assert!(session_servers("rock", cwd, launcher).is_empty());
        let local = serde_json::to_value(session_servers("local", cwd, launcher)).unwrap();
        set_session_servers(Vec::new());
        assert_eq!(
            local,
            json!([{"name":"bazel","command":"/opt/agentworks","args":["mcp-launch","/work/tree","/bin/bazel-mcp","--flag"],"env":[]}])
        );
    }

    #[test]
    fn ticket_tools_require_project_opt_in_and_keep_existing_grants() {
        let tickets = [
            "list_tasks",
            "get_task",
            "create_task",
            "update_task",
            "delete_task",
        ];
        for role in [
            mail::Role::Off,
            mail::Role::Participant,
            mail::Role::Coordinator,
        ] {
            for session in [true, false] {
                let access = role.access();
                let enabled = tools(&access, session, true, false);
                let disabled = tools(&access, session, false, false);
                let expected: Vec<_> = enabled["tools"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .filter(|t| !tickets.contains(&t["name"].as_str().unwrap()))
                    .cloned()
                    .collect();
                assert_eq!(disabled["tools"], json!(expected));
                let listed = |name| {
                    enabled["tools"]
                        .as_array()
                        .unwrap()
                        .iter()
                        .any(|t| t["name"] == name)
                };
                assert_eq!(
                    listed("list_tasks"),
                    access.communicate || mail::coordinator(&access)
                );
                assert_eq!(listed("create_task"), session && mail::coordinator(&access));
            }
        }
    }
    #[test]
    fn coordinators_and_explicit_controllers_can_archive_sessions() {
        for role in [mail::Role::Off, mail::Role::Participant] {
            let access = role.access();
            assert!(!access.archive_sessions);
            for session in [true, false] {
                assert!(
                    !tools(&access, session, true, false)["tools"]
                        .as_array()
                        .unwrap()
                        .iter()
                        .any(|t| t["name"] == "archive_session")
                );
            }
        }
        let coordinator = mail::Role::Coordinator.access();
        assert!(coordinator.archive_sessions);
        for session in [true, false] {
            assert!(
                tools(&coordinator, session, true, false)["tools"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .any(|t| t["name"] == "archive_session")
            );
        }
        let old: mail::Access = serde_json::from_value(json!({"communicate":true})).unwrap();
        assert!(!old.archive_sessions);
        let access = mail::Access {
            archive_sessions: true,
            ..Default::default()
        };
        assert!(access.enabled());
        assert!(!mail::coordinator(&access)); // No completion/review authority implied.
        let names = |session| {
            tools(&access, session, true, false)["tools"]
                .as_array()
                .unwrap()
                .iter()
                .map(|t| t["name"].as_str().unwrap().to_owned())
                .collect::<Vec<_>>()
        };
        assert_eq!(names(false), vec!["list_sessions", "archive_session"]);
        assert_eq!(
            names(true),
            vec!["list_session_secrets", "run_with_secrets", "list_sessions"]
        );
    }
    #[test]
    fn automation_management_is_an_explicit_grant() {
        for role in [
            mail::Role::Off,
            mail::Role::Participant,
            mail::Role::Coordinator,
        ] {
            assert!(!role.access().manage_automations);
        }
        let old: mail::Access = serde_json::from_value(json!({"runAutomations":true})).unwrap();
        assert!(!old.manage_automations);
        let access = mail::Access {
            manage_automations: true,
            ..Default::default()
        };
        assert!(access.enabled());
        assert!(!mail::coordinator(&access)); // No session-management authority implied.
        let names = tools(&access, true, true, false)["tools"]
            .as_array()
            .unwrap()
            .iter()
            .map(|t| t["name"].as_str().unwrap().to_owned())
            .collect::<Vec<_>>();
        assert_eq!(
            names,
            [
                "list_session_secrets",
                "run_with_secrets",
                "list_sessions",
                "list_automations",
                "get_automation",
                "list_automation_runs",
                "create_automation",
                "update_automation",
                "set_automation_enabled",
                "delete_automation"
            ]
        );
    }
}
