//! HTTP and session coordination for remote execution hosts.
use crate::{ApiResult, App, catalog::Host, fail};
pub use agentworks_runtime::remote::{Hosts, Live, known_hosts_option, managed_ssh_args, registry};
use axum::{
    Json,
    extract::{Path, State},
    http::StatusCode,
};
use serde::Deserialize;
use serde_json::{Value, json};
use std::time::Duration;
pub fn view(hosts: &Hosts, host: &Host) -> Value {
    let link = hosts.link(&host.id);
    json!({
        "id": host.id,
        "name": host.name,
        "kind": "remote",
        "destination": host.destination,
        "command": host.command,
        "roots": host.roots,
        "tools": host.tools,
        "environment": host.environment,
        "managed": host.identity_file.is_some(),
        "status": link.status,
        "detail": link.detail,
        "since": link.since,
        "outdated": link.worker.as_ref().and_then(|w| {
            agentworks_runtime::remote::outdated(w["build"].as_str())
        }),
        "worker": link.worker,
    })
}

#[derive(Deserialize)]
pub struct NewHost {
    name: String,
    destination: String,
    #[serde(default)]
    command: String,
}
pub async fn add(State(app): State<App>, Json(req): Json<NewHost>) -> ApiResult {
    let host = app
        .catalog
        .lock()
        .unwrap()
        .add_host(&req.name, &req.destination, &req.command)
        .map_err(|e| fail(StatusCode::BAD_REQUEST, e))?;
    app.hosts.start(host.clone());
    Ok(Json(view(&app.hosts, &host)))
}
pub async fn remove(State(app): State<App>, Path(id): Path<String>) -> ApiResult {
    let _run = app.run_lock.lock().await;
    let _workspace = app.workspace_lock.lock().await;
    if app
        .sessions
        .lock()
        .unwrap()
        .values()
        .any(|s| s.host_id == id)
    {
        return Err(fail(
            StatusCode::CONFLICT,
            "Delete this host's sessions before removing it",
        ));
    }
    let (host, credentials_dir) = {
        let mut catalog = app.catalog.lock().unwrap();
        let host = catalog.data.hosts.iter().find(|h| h.id == id).cloned();
        catalog
            .remove_host(&id)
            .map_err(|e| fail(StatusCode::BAD_REQUEST, e))?;
        (host, catalog.credentials_dir())
    };
    crate::terminal::remove_host(&id).await;
    app.hosts.stop(&id);
    if let Some(key) = host.and_then(|h| h.identity_file) {
        // Only erase a generated key directory owned by this catalog.
        if let (Some(dir), Ok(base)) =
            (key.parent(), tokio::fs::canonicalize(credentials_dir).await)
            && dir.parent() == Some(base.as_path())
            && key.file_name().is_some_and(|name| name == "id_ed25519")
            && dir
                .file_name()
                .is_some_and(|name| uuid::Uuid::parse_str(&name.to_string_lossy()).is_ok())
            && tokio::fs::remove_dir_all(dir).await.is_err()
        {
            tracing::warn!("Could not remove a deleted host's managed SSH key directory");
        }
    }
    Ok(Json(json!({ "ok": true })))
}
/// Validates a new remote session's directory: the host is connected and has
/// the provider, and the directory exists there inside one of the host's
/// working directories. Returns the host's canonical path.
pub(crate) async fn session_directory(
    app: &App,
    host_id: &str,
    req: &crate::Create,
) -> Result<std::path::PathBuf, (StatusCode, String)> {
    host_roots(app, host_id)?;
    let live = connected(app, host_id)?;
    if !live.has_provider(&req.provider) {
        return Err(fail(
            StatusCode::CONFLICT,
            format!("{} is not available on that host.", req.provider),
        ));
    }
    remote_directory(app, host_id, &req.cwd).await
}
fn connected(app: &App, host_id: &str) -> Result<std::sync::Arc<Live>, (StatusCode, String)> {
    app.hosts.live(host_id).ok_or_else(|| {
        fail(
            StatusCode::CONFLICT,
            "That host is not connected. Reconnect it from the Hosts list.",
        )
    })
}
/// Resolves an existing directory on a connected host inside one of the
/// host's working directories, returning the host's canonical path.
pub(crate) async fn remote_directory(
    app: &App,
    host_id: &str,
    path: &str,
) -> Result<std::path::PathBuf, (StatusCode, String)> {
    let roots = host_roots(app, host_id)?;
    let live = connected(app, host_id)?;
    if roots.is_empty() {
        return Err(fail(
            StatusCode::CONFLICT,
            "Add working directories for this host before starting sessions there.",
        ));
    }
    let cwd = live
        .check_dir(path)
        .await
        .map_err(|e| fail(StatusCode::BAD_REQUEST, e))?;
    let cwd = std::path::PathBuf::from(cwd);
    for root in &roots {
        if let Ok(root) = live.check_dir(root).await
            && cwd.starts_with(&root)
        {
            return Ok(cwd);
        }
    }
    Err(fail(
        StatusCode::FORBIDDEN,
        "That directory is outside this host's working directories.",
    ))
}
/// Browse or create directories on a host; the worker enforces the host's roots,
/// or `roots` when given (the home directory, for choosing roots).
pub(crate) async fn directories(
    app: &App,
    host_id: &str,
    mut request: Value,
    roots: Option<Vec<String>>,
) -> Result<Value, (StatusCode, String)> {
    let roots = match roots {
        Some(roots) => roots,
        None => host_roots(app, host_id)?,
    };
    let live = connected(app, host_id)?;
    if live.worker()["directories"] != true {
        return Err(fail(
            StatusCode::CONFLICT,
            "Update the worker on this host to browse and create folders there.",
        ));
    }
    request["roots"] = json!(roots);
    live.workspace(request)
        .await
        .map_err(|e| fail(StatusCode::BAD_REQUEST, e))
}

/// Lists one directory inside `cwd` on a remote host.
pub(crate) async fn list_files(
    app: &App,
    host_id: &str,
    cwd: &str,
    path: &str,
    hidden: bool,
) -> ApiResult {
    let roots = host_roots(app, host_id)?;
    if roots.is_empty() {
        return Err(fail(
            StatusCode::CONFLICT,
            "Add working directories for this host first.",
        ));
    }
    let live = connected(app, host_id)?;
    live.files(json!({
        "operation": "list",
        "cwd": cwd,
        "roots": roots,
        "path": path,
        "hidden": hidden,
    }))
    .await
    .map(Json)
}

/// Reads a bounded file on a remote host for preview (or download fallback on older workers).
pub(crate) async fn read_file(
    app: &App,
    host_id: &str,
    cwd: &str,
    path: &str,
    session_scope: bool,
) -> Result<(&'static str, Vec<u8>), (StatusCode, String)> {
    let roots = host_roots(app, host_id)?;
    if roots.is_empty() {
        return Err(fail(
            StatusCode::CONFLICT,
            "Add working directories for this host first.",
        ));
    }
    let live = connected(app, host_id)?;
    let scope = if session_scope { "session" } else { "location" };
    let result = live
        .files(json!({
            "operation": "read",
            "scope": scope,
            "cwd": cwd,
            "roots": roots,
            "path": path,
        }))
        .await?;
    let mime = agentworks_workspace::files::safe_mime(result["mime"].as_str().unwrap_or(""));
    let encoded = result["bytes"]
        .as_str()
        .ok_or_else(|| fail(StatusCode::BAD_GATEWAY, "Invalid remote file data"))?;
    use base64::Engine as _;
    let bytes = base64::engine::general_purpose::STANDARD
        .decode(encoded)
        .map_err(|_| fail(StatusCode::BAD_GATEWAY, "Invalid remote file encoding"))?;
    if bytes.len() as u64 > agentworks_workspace::files::MAX_FILE_BYTES {
        return Err(fail(
            StatusCode::BAD_REQUEST,
            "Preview limit: 10 MB. Use Download for larger files.",
        ));
    }
    Ok((mime, bytes))
}

/// Streams a file download from a remote host in bounded chunks, falling back to
/// `read_file` when connected to an older worker without `fileStream`.
pub(crate) async fn download_file(
    app: &App,
    host_id: &str,
    cwd: &str,
    path: &str,
    session_scope: bool,
) -> Result<axum::response::Response, (StatusCode, String)> {
    let roots = host_roots(app, host_id)?;
    if roots.is_empty() {
        return Err(fail(
            StatusCode::CONFLICT,
            "Add working directories for this host first.",
        ));
    }
    let live = connected(app, host_id)?;
    if !live.supports_file_stream() {
        let (mime, bytes) = read_file(app, host_id, cwd, path, session_scope).await?;
        return Ok(crate::workspace::file_response(mime, bytes, Some(true)));
    }
    let scope = if session_scope { "session" } else { "location" };
    let chunk_size = agentworks_workspace::files::DOWNLOAD_CHUNK_BYTES;
    let first = live
        .file_chunk(json!({
            "scope": scope,
            "cwd": cwd,
            "roots": roots,
            "path": path,
            "offset": 0u64,
            "length": chunk_size,
        }))
        .await?;
    let total_size = first.total_size;
    let mime = first.mime;
    if total_size == 0 {
        return Ok(crate::workspace::file_response(
            mime,
            Vec::new(),
            Some(true),
        ));
    }
    if first.bytes.is_empty() {
        return Err(fail(
            StatusCode::BAD_GATEWAY,
            "Remote file shrunk during download",
        ));
    }
    let first_len = first.bytes.len() as u64;
    if first_len >= total_size {
        let mut bytes = first.bytes;
        bytes.truncate(total_size as usize);
        return Ok(crate::workspace::file_response(mime, bytes, Some(true)));
    }
    struct RemoteStream {
        app: App,
        host_id: String,
        live: std::sync::Arc<agentworks_runtime::remote::Live>,
        scope: &'static str,
        cwd: String,
        path: String,
        total_size: u64,
        offset: u64,
        pending: Option<Vec<u8>>,
    }
    let state = RemoteStream {
        app: app.clone(),
        host_id: host_id.to_owned(),
        live,
        scope,
        cwd: cwd.to_owned(),
        path: path.to_owned(),
        total_size,
        offset: first_len,
        pending: Some(first.bytes),
    };
    let stream = futures::stream::try_unfold(state, |mut state| async move {
        if let Some(bytes) = state.pending.take() {
            return Ok::<_, std::io::Error>(Some((axum::body::Bytes::from(bytes), state)));
        }
        if state.offset >= state.total_size {
            return Ok(None);
        }
        let roots = host_roots(&state.app, &state.host_id)
            .map_err(|(code, msg)| std::io::Error::other(format!("{code}: {msg}")))?;
        let len = (state.total_size - state.offset)
            .min(agentworks_workspace::files::DOWNLOAD_CHUNK_BYTES as u64)
            as usize;
        let chunk = state
            .live
            .file_chunk(json!({
                "scope": state.scope,
                "cwd": state.cwd,
                "roots": roots,
                "path": state.path,
                "offset": state.offset,
                "length": len,
            }))
            .await
            .map_err(|(code, msg)| std::io::Error::other(format!("{code}: {msg}")))?;
        if chunk.bytes.is_empty() {
            return Err(std::io::Error::new(
                std::io::ErrorKind::UnexpectedEof,
                "Remote file shrunk during download",
            ));
        }
        let take = chunk
            .bytes
            .len()
            .min((state.total_size - state.offset) as usize);
        let mut bytes = chunk.bytes;
        bytes.truncate(take);
        state.offset += bytes.len() as u64;
        Ok(Some((axum::body::Bytes::from(bytes), state)))
    });
    Ok(crate::workspace::file_stream_response(
        mime,
        total_size,
        Some(true),
        stream,
    ))
}

/// Validate files and provider availability on the machine owning the path.
pub(crate) async fn directory_on(
    app: &App,
    host: &str,
    provider: &str,
    cwd: &str,
) -> Result<std::path::PathBuf, (StatusCode, String)> {
    if host == "local" {
        return crate::checked_cwd(app, cwd);
    }
    let req = crate::Create {
        provider: provider.into(),
        cwd: cwd.into(),
        ..Default::default()
    };
    tokio::time::timeout(Duration::from_secs(12), session_directory(app, host, &req))
        .await
        .map_err(|_| {
            fail(
                StatusCode::REQUEST_TIMEOUT,
                "Remote directory validation timed out",
            )
        })?
}
pub(crate) async fn validate_session(
    app: &App,
    s: &crate::Session,
) -> Result<(), (StatusCode, String)> {
    if let Some(profile) = s.data.lock().unwrap().model_provider.as_deref() {
        agentworks_runtime::model_providers::authorize(profile, &s.host_id)
            .map_err(|e| fail(StatusCode::FORBIDDEN, e))?;
    }
    if s.host_id == "local" && !crate::installed(&s.provider) {
        return Err(fail(StatusCode::CONFLICT, "Harness is unavailable"));
    }
    let cwd = directory_on(app, &s.host_id, &s.provider, &s.cwd().to_string_lossy()).await?;
    if cwd != s.cwd() {
        return Err(fail(
            StatusCode::CONFLICT,
            "Session directory no longer resolves to its saved location",
        ));
    }
    Ok(())
}
pub(crate) async fn list_sessions(
    app: &App,
    host: &str,
    provider: &str,
    cwd: Option<std::path::PathBuf>,
    cursor: Option<String>,
    profile: bool,
) -> Result<Value, (StatusCode, String)> {
    let remote = if host == "local" {
        None
    } else {
        let path = match cwd.as_ref() {
            Some(path) => path.to_string_lossy().into_owned(),
            None => host_roots(app, host)?.first().cloned().ok_or_else(|| {
                fail(
                    StatusCode::CONFLICT,
                    "Add working directories to this host first",
                )
            })?,
        };
        let spawn_cwd = directory_on(app, host, provider, &path).await?;
        let live = app.hosts.live(host).ok_or_else(|| {
            fail(
                StatusCode::CONFLICT,
                "Host disconnected during session discovery",
            )
        })?;
        Some((live, spawn_cwd))
    };
    crate::session_runtime::list_sessions_on(provider, cwd, cursor, profile, remote)
        .await
        .map_err(|e| {
            fail(
                StatusCode::BAD_GATEWAY,
                diagnostic(app, host, provider, &e.to_string()),
            )
        })
}

/// Authentication lives with the SSH user, never on the server machine.
pub(crate) fn diagnostic(app: &App, host: &str, provider: &str, message: &str) -> String {
    let safe = agentworks_runtime::provider::safe_error(message);
    if host == "local" || !safe.to_lowercase().contains("auth") {
        return safe;
    }
    let destination = app
        .catalog
        .lock()
        .unwrap()
        .data
        .hosts
        .iter()
        .find(|h| h.id == host)
        .map(|h| h.destination.clone())
        .unwrap_or_else(|| host.into());
    let command = match provider {
        "claude" | "claude-rust" => "claude auth login",
        "codex" | "codex-rust" => "codex login",
        "opencode" => "opencode auth login",
        _ => return safe,
    };
    format!(
        "{safe} Sign in on {destination} as the SSH user ({command}), then retry. Host settings show the discovered CLI paths."
    )
}

/// A host's display name for logs; `local` and unknown hosts keep their ID.
pub(crate) fn name(app: &App, host_id: &str) -> String {
    app.catalog
        .lock()
        .unwrap()
        .data
        .hosts
        .iter()
        .find(|h| h.id == host_id)
        .map_or_else(|| host_id.to_owned(), |h| h.name.clone())
}
fn host_roots(app: &App, host_id: &str) -> Result<Vec<String>, (StatusCode, String)> {
    app.catalog
        .lock()
        .unwrap()
        .data
        .hosts
        .iter()
        .find(|h| h.id == host_id)
        .map(|h| h.roots.clone())
        .ok_or_else(|| fail(StatusCode::BAD_REQUEST, "Host not found"))
}
pub(crate) async fn workspace_list(app: &App, host: &str, cwd: &str) -> ApiResult {
    let roots = host_roots(app, host)?;
    let live = app
        .hosts
        .live(host)
        .ok_or_else(|| fail(StatusCode::CONFLICT, "Host is not connected"))?;
    let result = live
        .workspace(json!({"operation":"list","cwd":cwd,"roots":roots}))
        .await
        .map_err(|e| fail(StatusCode::BAD_REQUEST, e))?;
    Ok(Json(result))
}
pub(crate) async fn worktree_operation(
    app: &App,
    host: &str,
    operation: &str,
    mut request: Value,
) -> Result<Value, (StatusCode, String)> {
    let roots = host_roots(app, host)?;
    let live = app.hosts.live(host).ok_or_else(|| {
        fail(
            StatusCode::CONFLICT,
            "Host is not connected; reconnect before managing its worktree",
        )
    })?;
    if live.worker()["worktreeCleanup"] != true {
        return Err(fail(
            StatusCode::CONFLICT,
            "Update the worker on this host to enable worktree cleanup and restore",
        ));
    }
    if matches!(operation, "gitConfig" | "runWorktreeHooks") && live.worker()["gitSettings"] != true
    {
        return Err(fail(
            StatusCode::CONFLICT,
            "Update this host's worker to enable Git settings and worktree hooks",
        ));
    }
    worker_git_settings(live.worker(), &mut request["gitSettings"]);
    request["operation"] = json!(operation);
    request["roots"] = json!(roots);
    live.workspace(request)
        .await
        .map_err(|e| fail(StatusCode::CONFLICT, e))
}

/// Fills a worktree that `prepare_workspace` reserved on the host.
pub(crate) async fn populate_worktree(
    app: &App,
    host: &str,
    owned: &crate::worktree_cleanup::Owned,
) -> Result<crate::worktree_cleanup::Owned, (StatusCode, String)> {
    let roots = host_roots(app, host)?;
    let live = connected(app, host)?;
    let result = live
        .workspace(json!({"operation":"populateWorktree","owned":owned,"roots":roots}))
        .await
        .map_err(|e| fail(StatusCode::CONFLICT, e))?;
    serde_json::from_value(result["owned"].clone()).map_err(|_| {
        fail(
            StatusCode::BAD_GATEWAY,
            "Invalid remote workspace ownership",
        )
    })
}

pub(crate) async fn prepare_workspace(
    app: &App,
    host: &str,
    req: &crate::Create,
    source: std::path::PathBuf,
    key: Option<&str>,
) -> Result<(std::path::PathBuf, Option<crate::worktree_cleanup::Owned>), (StatusCode, String)> {
    let roots = host_roots(app, host)?;
    let policy = {
        let catalog = app.catalog.lock().unwrap();
        match req.project_id.as_deref() {
            Some(id) => catalog
                .data
                .projects
                .iter()
                .find(|p| p.id == id)
                .ok_or_else(|| fail(StatusCode::BAD_REQUEST, "Project not found"))?
                .workspace_policy
                .clone(),
            None => crate::worktrees::Policy::default(),
        }
    };
    let live = app
        .hosts
        .live(host)
        .ok_or_else(|| fail(StatusCode::CONFLICT, "Host is not connected"))?;
    let mode = if req.external_id.is_some() {
        crate::worktrees::Mode::Directory
    } else {
        req.workspace
            .as_ref()
            .map(|w| w.mode)
            .unwrap_or(policy.default_mode)
    };
    if mode == crate::worktrees::Mode::Directory && !policy.require_worktree {
        if req
            .workspace
            .as_ref()
            .is_some_and(|w| w.path.is_some() || w.branch.is_some() || w.base_ref.is_some())
        {
            return Err(fail(
                StatusCode::BAD_REQUEST,
                "Worktree options only apply to worktree modes",
            ));
        }
        return Ok((source, None));
    }
    if live.worker()["workspace"] != true {
        return Err(fail(
            StatusCode::CONFLICT,
            "Update the worker on this host to enable remote worktrees.",
        ));
    }
    if mode == crate::worktrees::Mode::NewWorktree && live.worker()["gitSettings"] != true {
        return Err(fail(
            StatusCode::CONFLICT,
            "Update this host's worker to create worktrees with Git settings",
        ));
    }
    let git_settings = app
        .catalog
        .lock()
        .unwrap()
        .data
        .settings
        .git
        .clone()
        .unwrap_or_default();
    let mut git_settings = json!(git_settings);
    worker_git_settings(live.worker(), &mut git_settings);
    // Reserve durably before the worker can mutate Git. Never replay a lost mutation.
    if mode == crate::worktrees::Mode::NewWorktree {
        crate::worktrees::arm_creation(app, key)?;
    }
    // Workers that can reserve a worktree let the session fill it while it starts.
    let defer = live.worker()["deferredWorktree"] == true;
    let result = live.workspace(json!({"gitSettings":git_settings,"operation":"prepare","defer":defer,"cwd":source,"roots":roots,"policy":policy,"workspace":if req.external_id.is_some() { json!({"mode":"directory"}) } else { json!(req.workspace) }})).await
        .map_err(|e| fail(StatusCode::CONFLICT, format!("{e} Inspect retained remote branches/files before retrying.")))?;
    let path = result["cwd"]
        .as_str()
        .ok_or_else(|| fail(StatusCode::BAD_GATEWAY, "Missing remote workspace path"))?;
    let owned = serde_json::from_value(result["owned"].clone()).map_err(|_| {
        fail(
            StatusCode::BAD_GATEWAY,
            "Invalid remote workspace ownership",
        )
    })?;
    Ok((path.into(), owned))
}

#[derive(Deserialize)]
pub struct Roots {
    roots: Vec<String>,
}
pub async fn set_roots(
    State(app): State<App>,
    Path(id): Path<String>,
    Json(req): Json<Roots>,
) -> ApiResult {
    // Serialize policy changes with session creation and scheduler admission.
    let _workspace = app.workspace_lock.lock().await;
    let host = app
        .catalog
        .lock()
        .unwrap()
        .set_host_roots(&id, req.roots)
        .map_err(|e| fail(StatusCode::BAD_REQUEST, e))?;
    Ok(Json(view(&app.hosts, &host)))
}
#[derive(Deserialize)]
pub struct HostEnvironment {
    #[serde(default)]
    tools: std::collections::BTreeMap<String, String>,
    #[serde(default)]
    environment: std::collections::BTreeMap<String, String>,
}
/// Sets the host's harness paths and environment. The worker reads them when
/// it connects, so a change reconnects, which interrupts running turns.
pub async fn set_environment(
    State(app): State<App>,
    Path(id): Path<String>,
    Json(req): Json<HostEnvironment>,
) -> ApiResult {
    let (before, host) = {
        let mut catalog = app.catalog.lock().unwrap();
        let before = catalog
            .data
            .hosts
            .iter()
            .find(|h| h.id == id)
            .map(|h| h.worker_environment())
            .ok_or_else(|| fail(StatusCode::NOT_FOUND, "Host not found"))?;
        let host = catalog
            .set_host_environment(&id, req.tools, req.environment)
            .map_err(|e| fail(StatusCode::BAD_REQUEST, e))?;
        (before, host)
    };
    if before != host.worker_environment() {
        app.hosts.start(host.clone());
    }
    Ok(Json(view(&app.hosts, &host)))
}
#[derive(Deserialize)]
pub struct HostEdit {
    name: String,
    destination: String,
    command: Option<String>,
}
/// Renames a host or changes how it is reached; sessions keep their host. A
/// changed destination or command reconnects, which interrupts running turns.
pub async fn update(
    State(app): State<App>,
    Path(id): Path<String>,
    Json(req): Json<HostEdit>,
) -> ApiResult {
    let (before, host) = {
        let mut catalog = app.catalog.lock().unwrap();
        let before = catalog
            .data
            .hosts
            .iter()
            .find(|h| h.id == id)
            .cloned()
            .ok_or_else(|| fail(StatusCode::NOT_FOUND, "Host not found"))?;
        let host = catalog
            .update_host(&id, &req.name, &req.destination, req.command.as_deref())
            .map_err(|e| fail(StatusCode::BAD_REQUEST, e))?;
        (before, host)
    };
    if before.destination != host.destination || before.command != host.command {
        app.hosts.start(host.clone());
    }
    Ok(Json(view(&app.hosts, &host)))
}
/// Drops the current link, if any, and connects again immediately.
pub async fn reconnect(State(app): State<App>, Path(id): Path<String>) -> ApiResult {
    let host = app
        .catalog
        .lock()
        .unwrap()
        .data
        .hosts
        .iter()
        .find(|h| h.id == id)
        .cloned()
        .ok_or_else(|| fail(StatusCode::NOT_FOUND, "Host not found"))?;
    app.hosts.start(host.clone());
    Ok(Json(view(&app.hosts, &host)))
}

/// Read Git metadata remotely; GitHub authentication always stays on the server.
pub(crate) async fn git_context(
    app: &App,
    host: &str,
    cwd: &str,
) -> Result<Value, (StatusCode, String)> {
    let roots = host_roots(app, host)?;
    let live = app
        .hosts
        .live(host)
        .ok_or_else(|| fail(StatusCode::CONFLICT, "Host is not connected"))?;
    if live.worker()["gitContext"] != true {
        return Err(fail(
            StatusCode::CONFLICT,
            "Update this host's worker to enable Git context",
        ));
    }
    live.workspace(json!({"operation":"gitContext","cwd":cwd,"roots":roots}))
        .await
        .map_err(|_| fail(StatusCode::CONFLICT, "Remote Git context is unavailable"))
}

/// Inspects a session's Git diff on the connected remote host owning its workspace.
pub(crate) async fn diff(
    app: &App,
    host_id: &str,
    cwd: &str,
    req: &agentworks_workspace::diff::Request,
) -> ApiResult {
    let roots = host_roots(app, host_id)?;
    if roots.is_empty() {
        return Err(fail(
            StatusCode::CONFLICT,
            "Add working directories for this host first.",
        ));
    }
    let live = connected(app, host_id)?;
    live.git_diff(json!({
        "cwd": cwd,
        "roots": roots,
        "mode": req.mode,
        "base": req.base,
        "commit": req.commit,
        "file": req.file,
    }))
    .await
    .map(Json)
}

/// An older worker fails to parse `localSubmodules` and silently falls back to
/// default copy and hook settings; leave it out so those still apply there.
fn worker_git_settings(worker: &serde_json::Value, settings: &mut serde_json::Value) {
    if worker["localSubmodules"] != true
        && let Some(settings) = settings.as_object_mut()
    {
        settings.remove("localSubmodules");
    }
}

/// Hosts an agent may start sessions on: the local host and every enrolled remote host,
/// with live status, roots and installed harnesses, so it can pick where work runs.
pub fn agent_list(app: &App) -> Value {
    let local_roots: Vec<_> = crate::effective_roots(app)
        .into_iter()
        .map(|r| r.to_string_lossy().into_owned())
        .collect();
    let mut rows =
        vec![json!({"id":"local","name":"Local","status":"connected","roots":local_roots})];
    let remotes = app.catalog.lock().unwrap().data.hosts.clone();
    for h in remotes {
        let link = app.hosts.link(&h.id);
        rows.push(json!({"id":h.id,"name":h.name,"status":link.status,"roots":h.roots,"providers":link.worker.as_ref().map(|w| w["providers"].clone())}));
    }
    json!({ "hosts": rows })
}
/// Resolves a host by ID or name (case-insensitive) for agent tools.
pub fn agent_ref(app: &App, r: &str) -> Result<String, (StatusCode, String)> {
    let r = r.trim();
    if r.is_empty() || r.eq_ignore_ascii_case("local") {
        return Ok("local".into());
    }
    app.catalog
        .lock()
        .unwrap()
        .data
        .hosts
        .iter()
        .find(|h| h.id == r || h.name.eq_ignore_ascii_case(r))
        .map(|h| h.id.clone())
        .ok_or_else(|| {
            fail(
                StatusCode::NOT_FOUND,
                "Host not found; list_hosts names the hosts you can use",
            )
        })
}
