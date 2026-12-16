//! Worker mode: `agentworks agent --stdio`. The Agentworks server starts this
//! over SSH and speaks WebSocket with it over ssh's stdin and stdout, so stdout
//! carries only the protocol and all diagnostics go to stderr. The worker keeps
//! no state of its own: when the link drops it stops every process it started
//! and exits, and the server starts a fresh worker when it reconnects.
//!
//! The worker starts agent adapters on request and relays their ACP lines.
//! Tools come from mise: a non-interactive ssh command does not activate it, so
//! each process gets `mise env` for its working directory.
use crate::remote::{PROTOCOL, PROVIDERS, READY, ws_config};
use futures::{SinkExt, StreamExt};
use serde_json::{Value, json};
use std::{
    collections::{HashMap, VecDeque},
    path::{Path, PathBuf},
    process::Stdio,
    sync::{Arc, Mutex},
    time::{Duration, Instant},
};
use tokio::{
    io::{AsyncBufReadExt, AsyncWriteExt, BufReader},
    process::Command,
    sync::{mpsc, oneshot},
};
use tokio_tungstenite::tungstenite::Message;
use tracing::Instrument;

const USAGE: &str = "Usage: agentworks agent --stdio (started by the Agentworks server over SSH)";
const STDERR_LINES: usize = 8;

pub async fn run(args: &[String]) -> Result<(), String> {
    if args != ["--stdio"] {
        return Err(USAGE.into());
    }
    let mut stdout = tokio::io::stdout();
    stdout
        .write_all(format!("{READY}\n").as_bytes())
        .await
        .and(stdout.flush().await)
        .map_err(|e| format!("Could not write to stdout: {e}"))?;
    let stream = tokio::io::join(tokio::io::stdin(), stdout);
    let (mut ws, _) = tokio_tungstenite::client_async_with_config(
        "ws://agentworks/worker",
        stream,
        Some(ws_config()),
    )
    .await
    .map_err(|e| format!("WebSocket handshake with the server failed: {e}"))?;
    let (out, mut outgoing) = mpsc::channel::<Message>(256);
    let mcp = crate::mcp_relay::WorkerBridge::start(out.clone())
        .await
        .map_err(|e| e.to_string())?;
    let started = Instant::now();
    let base = mise_env(&home()).await;
    tracing::info!(
        elapsed_ms = crate::log::ms(started),
        "Read the home directory's mise environment"
    );
    let providers = available_providers(&base);
    let hello = json!({
        "type": "hello",
        "protocol": PROTOCOL,
        "version": crate::remote::BUILD,
        "build": crate::remote::BUILD,
        "platform": format!("{}-{}", std::env::consts::OS, std::env::consts::ARCH),
        "hostname": hostname().unwrap_or_default(),
        "providers": providers,
        "tools": discovered_tools(&base),
        "mcpRelay": {"endpoint":mcp.address,"command":std::env::current_exe().map_err(|e| e.to_string())?},
        "workspace": true,
        "gitSettings": true,
        // Accepts `gitSettings.localSubmodules`; older workers reject unknown fields.
        "localSubmodules": true,
        "gitContext": true,
        "gitDiff": true,
        // `prepare` can reserve a new worktree for `populateWorktree` to fill later.
        "deferredWorktree": true,
        // Model-provider profiles only run on the embedded Goose harness.
        "modelProviders": cfg!(feature = "goose"),
        "antigravityQuota": true,
        "sharedModelProviders": cfg!(feature = "goose"),
        "gooseSessionBinding": cfg!(feature = "goose"),
        // OpenCode is an external program, so its profiles do not need the Goose build.
        "opencodeModelProviders": true,
        "worktreeCleanup": true,
        "directories": true,
        "files": true,
        "fileStream": true,
        "terminal": true,
        "hostMetrics": if crate::metrics::supported() { 1 } else { 0 },
        "providerAuthTerminal": true,
        "managedCodexAuth": true,
        "secretEnvironment": true,
        "home": agentworks_workspace::paths::display(&home()),
    });
    ws.send(Message::text(hello.to_string()))
        .await
        .map_err(|e| format!("Could not reach the server: {e}"))?;
    let reply = match tokio::time::timeout(Duration::from_secs(10), ws.next()).await {
        Ok(Some(Ok(Message::Text(text)))) => {
            serde_json::from_str::<Value>(&text).unwrap_or(Value::Null)
        }
        _ => return Err("The server did not answer the hello".into()),
    };
    match reply.get("type").and_then(Value::as_str) {
        Some("welcome") if reply["protocol"].as_u64() == Some(PROTOCOL) => {}
        Some("error") => {
            return Err(reply["message"]
                .as_str()
                .unwrap_or("Rejected by the server")
                .into());
        }
        _ => return Err("The server sent an unexpected reply".into()),
    }
    if let Some(filter) = reply["log"].as_str() {
        crate::log::adopt(filter);
    }
    let configured: HashMap<String, String> = reply["environment"]
        .as_object()
        .into_iter()
        .flatten()
        .filter_map(|(name, value)| Some((name.clone(), value.as_str()?.to_owned())))
        .collect();
    let _ = HOST_ENVIRONMENT.set(configured);
    let base = with_host_environment(base);
    let providers = available_providers(&base);
    let _ownership = ownership_at(
        &home().join(".cache/agentworks/workers"),
        reply["hostId"].as_str().unwrap_or(""),
    )
    .await?;
    ws.send(Message::text(
        json!({"type":"ready","protocol":PROTOCOL,"providers":providers,"tools":discovered_tools(&base)}).to_string(),
    ))
    .await
    .map_err(|e| format!("Could not confirm host ownership: {e}"))?;
    tracing::info!("Connected ({})", providers.join(", "));

    let (mut sink, mut frames) = ws.split();
    let writer = tokio::spawn(async move {
        while let Some(message) = outgoing.recv().await {
            if sink.send(message).await.is_err() {
                break;
            }
        }
    });
    let mut metrics = crate::metrics::WorkerMetrics::default();
    let mut workspace_tasks = tokio::task::JoinSet::new();
    let workspace_lock = Arc::new(tokio::sync::Mutex::new(()));
    let mut retiring_terminals = Vec::<crate::terminal::Handle>::new();
    let mut terminals: HashMap<u32, crate::terminal::Handle> = HashMap::new();
    let mut processes: HashMap<u32, Process> = HashMap::new();
    let mut retiring: Vec<Process> = Vec::new();
    let mut reap = tokio::time::interval(Duration::from_secs(1));
    let mut last_heard = Instant::now();
    let ended = loop {
        let frame = tokio::select! {
            frame = frames.next() => frame,
            _ = reap.tick() => {
                if last_heard.elapsed() > Duration::from_secs(45) {
                    break Err("The server stopped responding; stopping this host's processes".into());
                }
                while workspace_tasks.try_join_next().is_some() {}
                processes.retain(|_, process| !process.task.is_finished());
                retiring.retain(|process| !process.task.is_finished());
                retiring_terminals.retain(|handle| handle.frames.has_changed().is_ok());
                continue;
            }
        };
        if frame.is_some() {
            last_heard = Instant::now();
        }
        match frame {
            // The server closed the link, or ssh went away and stdin hit EOF.
            None | Some(Ok(Message::Close(_))) => break Ok(()),
            Some(Err(e)) => break Err(format!("The link failed: {e}")),
            Some(Ok(Message::Binary(data))) if data.len() >= 4 => {
                let channel = u32::from_be_bytes([data[0], data[1], data[2], data[3]]);
                if let Some(process) = processes.get(&channel) {
                    let _ = process.input.send(data[4..].to_vec());
                }
            }
            Some(Ok(Message::Text(text))) => {
                let Ok(request) = serde_json::from_str::<Value>(&text) else {
                    continue;
                };
                let channel = request["channel"].as_u64().unwrap_or(0) as u32;
                match request["type"].as_str() {
                    Some("mcpReply") => mcp.reply(&request),

                    Some("metricsStart") if crate::metrics::supported() => {
                        if let Some(id) = request["subscription"].as_u64() {
                            metrics.start(id, out.clone());
                        }
                    }
                    Some("metricsStop") => {
                        if let Some(id) = request["subscription"].as_u64() {
                            metrics.stop(id);
                        }
                    }
                    Some("terminalOpen") => {
                        let cwd = PathBuf::from(request["cwd"].as_str().unwrap_or(""));
                        if terminals.contains_key(&channel) {
                            continue;
                        }
                        let opened = if let Some(auth) =
                            request.get("providerAuth").filter(|a| a.is_object())
                        {
                            crate::model_providers::login_terminal(
                                auth["kind"].as_str().unwrap_or(""),
                                auth["id"].as_str().unwrap_or(""),
                            )
                        } else {
                            crate::terminal::spawn(cwd)
                        };
                        match opened {
                            Ok(handle) => {
                                let mut frames = handle.frames.clone();
                                let out = out.clone();
                                tokio::spawn(async move {
                                    let mut history_cursor = None;
                                    loop {
                                        let mut frame = frames.borrow_and_update().clone();
                                        frame.history = frame.history.since(&mut history_cursor);
                                        let exited = frame.exited;
                                        if out.send(Message::text(json!({"type":"terminalFrame","channel":channel,"frame":frame}).to_string())).await.is_err() || exited {break;}
                                        if frames.changed().await.is_err() {
                                            break;
                                        }
                                    }
                                });
                                terminals.insert(channel, handle);
                            }
                            Err(error) => {
                                let frame = crate::terminal::Frame {
                                    exited: true,
                                    error: Some(error),
                                    ..Default::default()
                                };
                                let _ = out.try_send(Message::text(
                                    json!({"type":"terminalFrame","channel":channel,"frame":frame})
                                        .to_string(),
                                ));
                            }
                        }
                    }
                    Some("terminalInput") => {
                        if let Some(handle) = terminals.get(&channel)
                            && let Ok(input) = serde_json::from_value(request["input"].clone())
                            && handle.input.try_send(input).is_err()
                        {
                            handle
                                .stopped
                                .store(true, std::sync::atomic::Ordering::Release);
                        }
                    }
                    Some("terminalClose") => {
                        if let Some(handle) = terminals.remove(&channel) {
                            handle
                                .stopped
                                .store(true, std::sync::atomic::Ordering::Release);
                            retiring_terminals.push(handle);
                        }
                    }
                    Some("spawn") => {
                        if let Some(mut previous) =
                            processes.insert(channel, start(request, channel, out.clone()))
                        {
                            previous.stop();
                            retiring.push(previous);
                        }
                    }
                    Some("kill") => {
                        if let Some(mut process) = processes.remove(&channel) {
                            process.stop();
                            retiring.push(process);
                        }
                    }
                    Some("workspace") => {
                        let out = out.clone();
                        let lock = workspace_lock.clone();
                        let removing = request["operation"] == "removeWorktree"
                            || request["operation"] == "runWorktreeHooks";
                        let path = request["owned"]["path"].as_str().map(PathBuf::from);
                        let affected = |process: &&Process| {
                            path.as_ref().is_some_and(|p| process.cwd.starts_with(p))
                        };
                        let active = removing
                            && processes
                                .values()
                                .filter(affected)
                                .any(|p| !p.task.is_finished());
                        let retiring: Vec<_> = if removing {
                            retiring
                                .iter()
                                .filter(affected)
                                .map(|p| p.finished.clone())
                                .collect()
                        } else {
                            Vec::new()
                        };
                        workspace_tasks.spawn(async move {
                            let queued = Instant::now();
                            let _guard = lock.lock().await;
                            let started = Instant::now();
                            let result = async {
                                if active { return Err("An agent is still running in this worktree; stop it and retry".into()); }
                                // A kill request only initiates process-group shutdown. Wait for
                                // that shutdown before inspecting or removing its directory.
                                for mut finished in retiring {
                                    finished.wait_for(|done| *done).await.map_err(|_| "Could not confirm agent shutdown")?;
                                }
                                workspace_request(&request).await
                            }.await;
                            tracing::debug!(
                                operation = request["operation"].as_str().unwrap_or(""),
                                wait_ms = started.duration_since(queued).as_millis() as u64,
                                elapsed_ms = crate::log::ms(started),
                                ok = result.is_ok(),
                                "Workspace request finished"
                            );
                            let mut reply = json!({"type":"reply","request":request["request"]});
                            match result {
                                Ok(value) => reply["result"] = value,
                                Err(error) => reply["error"] = json!(error),
                            }
                            let _ = out.send(Message::text(reply.to_string())).await;
                        });
                    }
                    Some("antigravityQuota") => {
                        let out = out.clone();
                        workspace_tasks.spawn(async move {
                            let env = harness_env(&home()).await.into_iter().collect();
                            let result = crate::antigravity::quota(env).await;
                            let mut reply = json!({"type":"reply","request":request["request"]});
                            match result {
                                Ok(value) => reply["result"] = value,
                                Err(error) => reply["error"] = json!(error),
                            }
                            let _ = out.send(Message::text(reply.to_string())).await;
                        });
                    }
                    Some("modelProviders") => {
                        let out = out.clone();
                        workspace_tasks.spawn(async move {
                            let result = crate::model_providers::execute(&request).await;
                            let mut reply = json!({"type":"reply","request":request["request"]});
                            match result {
                                Ok(value) => reply["result"] = value,
                                Err(error) => reply["error"] = json!(error),
                            }
                            let _ = out.send(Message::text(reply.to_string())).await;
                        });
                    }
                    Some("checkDir") => {
                        let out = out.clone();
                        tokio::spawn(async move {
                            let mut reply = json!({"type":"reply","request":request["request"]});
                            match check_dir(request["path"].as_str().unwrap_or("")) {
                                Ok(path) => reply["path"] = json!(path),
                                Err(error) => reply["error"] = json!(error),
                            }
                            let _ = out.send(Message::text(reply.to_string())).await;
                        });
                    }
                    Some("files") => {
                        let out = out.clone();
                        tokio::spawn(async move {
                            let id = request["request"].clone();
                            if request["operation"].as_str() == Some("readChunk") {
                                match files_chunk_request(&request).await {
                                    Ok(chunk) => {
                                        let Some(req_id) = id.as_u64() else {
                                            return;
                                        };
                                        let mime = chunk.mime.as_bytes();
                                        let mime_len = u16::try_from(mime.len()).unwrap_or(0);
                                        let mut frame = Vec::with_capacity(
                                            22 + (mime_len as usize) + chunk.bytes.len(),
                                        );
                                        frame.extend_from_slice(&0u32.to_be_bytes());
                                        frame.extend_from_slice(&req_id.to_be_bytes());
                                        frame.extend_from_slice(&chunk.total_size.to_be_bytes());
                                        frame.extend_from_slice(&mime_len.to_be_bytes());
                                        frame.extend_from_slice(&mime[..mime_len as usize]);
                                        frame.extend_from_slice(&chunk.bytes);
                                        let _ = out.send(Message::binary(frame)).await;
                                    }
                                    Err(err) => send_status_reply(out, id, Err(err)).await,
                                }
                                return;
                            }
                            send_status_reply(out, id, files_request(&request).await).await;
                        });
                    }
                    Some("gitDiff") => {
                        let out = out.clone();
                        tokio::spawn(async move {
                            send_status_reply(
                                out,
                                request["request"].clone(),
                                diff_request(&request).await,
                            )
                            .await;
                        });
                    }
                    _ => {}
                }
            }
            // Pings are answered by the WebSocket library while reading.
            Some(Ok(_)) => {}
        }
    };
    // Stop the socket writer first: exit reports must not block teardown on
    // a full outgoing queue after the peer has gone away.
    drop(metrics);
    writer.abort();
    for handle in terminals.values().chain(retiring_terminals.iter()) {
        handle
            .stopped
            .store(true, std::sync::atomic::Ordering::Release);
    }
    for mut handle in terminals.into_values().chain(retiring_terminals) {
        while handle.frames.changed().await.is_ok() {}
    }
    // Signal every adapter before waiting, so teardown is bounded per link.
    // Killed/replaced channels still own cleanup tasks until their grace period
    // finishes. Keep the host lock through those tasks as well as active ones.
    for process in processes.values_mut().chain(retiring.iter_mut()) {
        process.stop();
    }
    for mut process in processes.into_values().chain(retiring) {
        let _ = (&mut process.task).await;
    }
    // Keep exclusive host ownership until any Git mutation finishes. A lost reply
    // retains its checkout; a replacement must not race the old worker.
    while workspace_tasks.join_next().await.is_some() {}
    tracing::info!("The link closed");
    ended
}

/// Kernel ownership survives a half-open SSH connection and fences replacements.
/// Keep the file in place after unlocking: unlinking would allow two lock inodes.
/// No session state is stored here; the lock is held only by this worker's FD.
async fn ownership_at(dir: &Path, host_id: &str) -> Result<std::fs::File, String> {
    let id = uuid::Uuid::parse_str(host_id).map_err(|_| "Invalid host identity")?;
    std::fs::create_dir_all(dir)
        .map_err(|e| format!("Could not create worker lock directory: {e}"))?;
    let mut options = std::fs::OpenOptions::new();
    options.read(true).write(true).create(true).truncate(false);
    // Windows: the file inherits the private ACL of the user's profile directory.
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    let file = options
        .open(dir.join(format!("{id}.lock")))
        .map_err(|e| format!("Could not open worker ownership lock: {e}"))?;
    let started = Instant::now();
    loop {
        match file.try_lock() {
            Ok(()) => return Ok(file),
            Err(std::fs::TryLockError::WouldBlock)
                if started.elapsed() < Duration::from_secs(50) =>
            {
                tokio::time::sleep(Duration::from_millis(100)).await;
            }
            Err(error) => {
                return Err(format!(
                    "Could not acquire exclusive host ownership: {error}"
                ));
            }
        }
    }
}

/// The supervisor owns the child and its process group until it has stopped.
/// Dropping a channel asks that supervisor to stop; no stale PID is retained
/// in this map after the child exits.
struct Process {
    cwd: PathBuf,
    finished: tokio::sync::watch::Receiver<bool>,
    input: mpsc::UnboundedSender<Vec<u8>>,
    stop: Option<oneshot::Sender<()>>,
    task: tokio::task::JoinHandle<()>,
}
impl Process {
    fn stop(&mut self) {
        if let Some(stop) = self.stop.take() {
            let _ = stop.send(());
        }
    }
}
impl Drop for Process {
    fn drop(&mut self) {
        self.stop();
    }
}

fn start(request: Value, channel: u32, out: mpsc::Sender<Message>) -> Process {
    let cwd = PathBuf::from(request["cwd"].as_str().unwrap_or(""));
    let (completed, finished) = tokio::sync::watch::channel(false);
    let (input, lines) = mpsc::unbounded_channel();
    let (stop, stopped) = oneshot::channel();
    let span = tracing::info_span!(
        "agent",
        session = %request["session"].as_str().unwrap_or("-"),
        provider = %request["provider"].as_str().unwrap_or(""),
        channel,
    );
    let task = tokio::spawn(
        async move {
            if let Err(message) = run_process(request, channel, out.clone(), lines, stopped).await {
                tracing::warn!("Could not run the agent: {message}");
                let exit = json!({"type":"exit","channel":channel,"message":message});
                let _ = out.send(Message::text(exit.to_string())).await;
            }
            let _ = completed.send(true);
        }
        .instrument(span),
    );
    Process {
        cwd,
        finished,
        input,
        stop: Some(stop),
        task,
    }
}

async fn run_process(
    request: Value,
    channel: u32,
    out: mpsc::Sender<Message>,
    mut lines: mpsc::UnboundedReceiver<Vec<u8>>,
    mut stopped: oneshot::Receiver<()>,
) -> Result<(), String> {
    let provider = request["provider"].as_str().unwrap_or("");
    if !PROVIDERS.contains(&provider) {
        return Err("Unknown provider".into());
    }
    if crate::provider::local_only(provider) {
        return Err(format!("{provider} runs only on the Agentworks host"));
    }
    let cwd = PathBuf::from(request["cwd"].as_str().unwrap_or(""));
    if !cwd.is_dir() {
        return Err(format!(
            "{} is not a directory on this host.",
            cwd.display()
        ));
    }
    let started = Instant::now();
    crate::provider::prepare(provider).map_err(|e| format!("Could not prepare {provider}: {e}"))?;
    tracing::info!(
        elapsed_ms = crate::log::ms(started),
        "Prepared the provider"
    );
    // Environment discovery must not block link pings, other channels or kill.
    let step = Instant::now();
    let env = tokio::select! {
        env = harness_env(&cwd) => env,
        _ = &mut stopped => return Ok(()),
    };
    tracing::info!(
        elapsed_ms = crate::log::ms(step),
        "Read the mise environment"
    );
    // Remote sessions always use the host's own sign-ins.
    let config = crate::provider::agent_config(
        provider,
        false,
        request["hostProfile"].as_bool().unwrap_or(false),
    );
    let config = if request["modelConnection"].is_object() {
        let connection = serde_json::from_value(request["modelConnection"].clone())
            .map_err(|_| "Invalid model provider connection")?;
        match provider {
            // The Agentworks harness reads a ChatGPT profile from Goose's settings.
            "goose" | "harness" => {
                crate::model_providers::configure_connection(config, connection)?
            }
            "opencode" => crate::model_providers::configure_opencode(config, connection)?,
            _ => {
                return Err(
                    "Model profiles require the Goose, OpenCode or Agentworks harness".into(),
                );
            }
        }
    } else if request["modelProvider"].is_string() {
        return Err("Update the server to use shared model providers".into());
    } else {
        config
    };
    let mut env = env;
    let wanted = harness_program(provider, &config, &env);
    let program = resolve(&wanted, &env).ok_or_else(|| {
        format!(
            "{} was not found on this host's PATH (including mise).",
            wanted.display()
        )
    })?;
    // The Claude and Codex bridges start the CLI themselves; hand them the file
    // found here, since a plain spawn on Windows finds only `.exe`, not `.cmd`.
    if let Some((variable, name)) = cli_variable(provider) {
        let executable = configured_cli(variable, name, &env);
        if let Some(found) = resolve(Path::new(&executable), &env) {
            env.insert(variable.into(), found.to_string_lossy().into_owned());
        }
    }
    let mut command = Command::new(program);
    for name in config.removed_environment() {
        command.env_remove(name);
    }
    if let Some(id) = request["session"].as_str() {
        command.envs(crate::provider::session_environment(id));
    }
    // Windows has no process groups; a Job Object below owns the adapter's descendants.
    #[cfg(unix)]
    command.process_group(0);
    let mut child = command
        .args(config.arguments())
        .current_dir(&cwd)
        .envs(&env)
        .envs(secret_environment(&request))
        .envs(config.environment())
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true)
        .spawn()
        .map_err(|e| format!("Could not start {provider}: {e}"))?;
    tracing::info!(
        pid = child.id(),
        total_ms = crate::log::ms(started),
        "Started the agent"
    );
    let spawned = Instant::now();
    #[cfg(unix)]
    let group = child.id().ok_or("The process exited immediately")? as i32;
    // A descendant started before assignment escapes the job. ACP adapters wait
    // for `initialize`, and nothing is written to stdin until input_task runs.
    #[cfg(windows)]
    let job = {
        let job = agentworks_terminal::pty::windows::Job::new()
            .map_err(|e| format!("Could not start {provider}: {e}"))?;
        job.assign(child.raw_handle().ok_or("The process exited immediately")?)
            .map_err(|e| format!("Could not start {provider}: {e}"))?;
        job
    };
    let (Some(mut stdin), Some(stdout), Some(stderr)) =
        (child.stdin.take(), child.stdout.take(), child.stderr.take())
    else {
        return Err("Could not attach to the process".into());
    };

    let input_task = tokio::spawn(async move {
        while let Some(mut line) = lines.recv().await {
            line.push(b'\n');
            if stdin.write_all(&line).await.is_err() || stdin.flush().await.is_err() {
                break;
            }
        }
    });
    let errors: Arc<Mutex<VecDeque<String>>> = Default::default();
    let collected = errors.clone();
    let stderr_task = tokio::spawn(
        async move {
            let mut lines = BufReader::new(stderr).lines();
            while let Ok(Some(line)) = lines.next_line().await {
                let line: String = line.trim().chars().take(300).collect();
                if line.is_empty() {
                    continue;
                }
                tracing::debug!("agent stderr: {line}");
                let mut tail = collected.lock().unwrap();
                if tail.len() == STDERR_LINES {
                    tail.pop_front();
                }
                tail.push_back(line);
            }
        }
        .in_current_span(),
    );
    let stdout_out = out.clone();
    let mut stdout_task = tokio::spawn(
        async move {
            let out = stdout_out;
            let mut reader = BufReader::new(stdout);
            let mut line = Vec::new();
            let mut first = true;
            loop {
                line.clear();
                match reader.read_until(b'\n', &mut line).await {
                    Ok(0) | Err(_) => break,
                    Ok(_) => {
                        while line.last().is_some_and(|b| *b == b'\n' || *b == b'\r') {
                            line.pop();
                        }
                        if std::mem::take(&mut first) {
                            tracing::debug!(
                                elapsed_ms = crate::log::ms(spawned),
                                "First output from the agent"
                            );
                        }
                        let mut frame = Vec::with_capacity(line.len() + 4);
                        frame.extend_from_slice(&channel.to_be_bytes());
                        frame.extend_from_slice(&line);
                        if out.send(Message::binary(frame)).await.is_err() {
                            return;
                        }
                    }
                }
            }
        }
        .in_current_span(),
    );
    let status = tokio::select! {
        status = child.wait() => status,
        _ = stopped => {
            // Do not reap the group leader before escalation: its PID must
            // remain reserved until we have sent the final group signal.
            #[cfg(unix)]
            {
                unsafe { libc::killpg(group, libc::SIGTERM); }
                tokio::time::sleep(Duration::from_secs(2)).await;
                unsafe { libc::killpg(group, libc::SIGKILL); }
            }
            // Without SIGTERM, closing stdin is the polite request to exit; the job
            // keeps descendants addressable after the adapter itself has gone.
            #[cfg(windows)]
            {
                input_task.abort();
                let _ = tokio::time::timeout(Duration::from_secs(2), child.wait()).await;
                job.terminate();
            }
            child.wait().await
        }
    };
    input_task.abort();
    // Drain final ACP output before the exit frame, but never let an
    // inherited stdout descriptor keep this supervisor alive indefinitely.
    let _ = tokio::time::timeout(Duration::from_secs(1), &mut stdout_task).await;
    stdout_task.abort();
    stderr_task.abort();
    let tail: Vec<String> = errors.lock().unwrap().iter().cloned().collect();
    let mut message = match status {
        Ok(status) => format!("The agent exited ({status})."),
        Err(e) => format!("The agent failed: {e}."),
    };
    if !tail.is_empty() {
        message.push_str(&format!(" Last output: {}", tail.join(" / ")));
    }
    tracing::info!("{message}");
    let exit = json!({"type":"exit","channel":channel,"message":message});
    let _ = out.send(Message::text(exit.to_string())).await;
    Ok(())
}

fn discovered_tools(env: &HashMap<String, String>) -> Value {
    let mut tools = serde_json::Map::new();
    for (provider, override_var) in [
        ("codex", "CODEX_PATH"),
        ("claude", "CLAUDE_CODE_EXECUTABLE"),
        ("opencode", "AGENTWORKS_OPENCODE_PATH"),
        ("antigravity", "AGENTWORKS_ANTIGRAVITY_PATH"),
    ] {
        let configured = env
            .get(override_var)
            .cloned()
            .or_else(|| std::env::var(override_var).ok());
        let path = resolve(
            Path::new(
                configured
                    .as_deref()
                    .unwrap_or(if provider == "antigravity" {
                        "agy"
                    } else {
                        provider
                    }),
            ),
            env,
        );
        tools.insert(provider.into(), json!(path));
    }
    Value::Object(tools)
}

struct WorkspaceContext {
    roots: Vec<PathBuf>,
    git: agentworks_workspace::config::Settings,
}
impl crate::worktrees::Context for WorkspaceContext {
    fn git_settings(&self) -> agentworks_workspace::config::Settings {
        self.git.clone()
    }
    fn cow_disabled(&self) -> bool {
        HOST_ENVIRONMENT
            .get()
            .and_then(|env| env.get(agentworks_workspace::config::DISABLE_COW_ENV))
            .is_some_and(|v| agentworks_workspace::config::cow_disabled_value(Some(v)))
    }
    fn safe_error(&self, message: &str) -> String {
        crate::provider::safe_error(message)
    }
    fn roots(&self) -> Vec<PathBuf> {
        self.roots.clone()
    }
    fn checked(&self, path: &str) -> Result<PathBuf, (http::StatusCode, String)> {
        let path = check_dir(path)
            .map(PathBuf::from)
            .map_err(|e| (http::StatusCode::BAD_REQUEST, e))?;
        crate::worktrees::allowed(self, &path)?;
        Ok(path)
    }
    fn arm(&self, _key: Option<&str>) -> Result<(), (http::StatusCode, String)> {
        Ok(())
    }
}
async fn workspace_request(request: &Value) -> Result<Value, String> {
    use crate::worktrees::Context;
    let roots = request["roots"]
        .as_array()
        .ok_or("Missing host roots")?
        .iter()
        .filter_map(Value::as_str)
        .filter_map(|r| check_dir(r).ok())
        .map(PathBuf::from)
        .collect();
    let context = WorkspaceContext {
        roots,
        git: serde_json::from_value(request["gitSettings"].clone()).unwrap_or_default(),
    };
    match request["operation"].as_str() {
        Some("gitContext") => {
            let cwd = context
                .checked(request["cwd"].as_str().unwrap_or_default())
                .map_err(|e| e.1)?;
            let root = crate::worktrees::allowed(&context, &cwd).map_err(|e| e.1)?;
            Ok(agentworks_workspace::git::inspect(&cwd, &root).await)
        }
        Some("gitConfig") => {
            let cwd = context
                .checked(request["cwd"].as_str().unwrap_or_default())
                .map_err(|e| e.1)?;
            crate::worktrees::configuration_in(
                &context,
                &cwd,
                request["text"].as_str(),
                request["fingerprint"].as_str(),
            )
            .await
            .map_err(|e| e.1)
        }
        Some("runWorktreeHooks") => {
            let owned = serde_json::from_value(request["owned"].clone())
                .map_err(|_| "Invalid worktree ownership")?;
            Ok(
                match agentworks_workspace::hooks::run(
                    &context,
                    &owned,
                    request["event"].as_str().unwrap_or_default(),
                    request["reason"].as_str().unwrap_or_default(),
                )
                .await
                {
                    Ok(message) => json!({"ok":true,"message":message}),
                    Err((_, message)) => json!({"ok":false,"message":message}),
                },
            )
        }
        Some("inspectWorktree" | "removeWorktree" | "restoreWorktree") => {
            let owned: crate::worktree_cleanup::Owned =
                serde_json::from_value(request["owned"].clone())
                    .map_err(|_| "Invalid worktree ownership")?;
            match request["operation"].as_str() {
                Some("inspectWorktree") => serde_json::to_value(
                    crate::worktree_cleanup::inspect_in(&context, Some(owned)).await,
                )
                .map_err(|_| "Invalid inspection".into()),
                Some("removeWorktree") => crate::worktree_cleanup::remove_in(
                    &context,
                    &owned,
                    request["fingerprint"].as_str(),
                    request["force"].as_bool().unwrap_or(false),
                )
                .await
                .map_err(|e| e.1),
                _ => crate::worktree_cleanup::restore_in(&context, &owned)
                    .await
                    .map(|result| json!(result))
                    .map_err(|e| e.1),
            }
        }
        Some("list") => {
            let cwd = context
                .checked(request["cwd"].as_str().unwrap_or(""))
                .map_err(|e| e.1)?;
            crate::worktrees::list_in(&context, &cwd)
                .await
                .map_err(|e| e.1)
        }
        Some("prepare") => {
            let cwd = context
                .checked(request["cwd"].as_str().unwrap_or(""))
                .map_err(|e| e.1)?;
            let workspace: Option<crate::worktrees::Workspace> =
                serde_json::from_value(request["workspace"].clone())
                    .map_err(|_| "Invalid workspace")?;
            let policy = serde_json::from_value(request["policy"].clone())
                .map_err(|_| "Invalid workspace policy")?;
            let (cwd, owned) = if request["defer"] == true {
                crate::worktrees::reserve_in(&context, workspace.as_ref(), policy, false, cwd, None)
                    .await
            } else {
                crate::worktrees::prepare_in(&context, workspace.as_ref(), policy, false, cwd, None)
                    .await
            }
            .map_err(|e| e.1)?;
            Ok(json!({"cwd":cwd,"owned":owned}))
        }
        Some("populateWorktree") => {
            let mut owned: crate::worktree_cleanup::Owned =
                serde_json::from_value(request["owned"].clone())
                    .map_err(|_| "Invalid worktree ownership")?;
            crate::worktrees::populate_owned(&context, &mut owned)
                .await
                .map_err(|e| e.1)?;
            Ok(json!({"owned":owned}))
        }
        Some("browseDirectories" | "createDirectory") => {
            // `~` is the worker's home; any other path is resolved and contained by
            // the shared directory policy, which does not reveal why a path failed.
            let path = |key: &str| {
                request[key]
                    .as_str()
                    .filter(|p| !p.is_empty())
                    .map(|p| check_dir(p).unwrap_or_else(|_| p.into()))
            };
            let (parent, name) = (path("path"), request["name"].as_str().map(String::from));
            let hidden = request["hidden"].as_bool().unwrap_or(false);
            let create = request["operation"] == "createDirectory";
            tokio::task::spawn_blocking(move || {
                if create {
                    crate::directories::create(
                        &context.roots,
                        parent.as_deref().unwrap_or(""),
                        name.as_deref().unwrap_or(""),
                    )
                    .map(|path| json!({"path":agentworks_workspace::paths::display(&path)}))
                } else {
                    crate::directories::browse(&context.roots, parent.as_deref(), hidden)
                }
            })
            .await
            .map_err(|_| "Directory operation failed".to_string())?
            .map_err(|e| e.1)
        }
        _ => Err("Unsupported workspace operation".into()),
    }
}

async fn send_status_reply(
    out: mpsc::Sender<Message>,
    request_id: Value,
    result: Result<Value, (http::StatusCode, String)>,
) {
    let mut reply = json!({"type": "reply", "request": request_id});
    reply["result"] = match result {
        Ok(value) => value,
        Err((status, error)) => json!({"error": error, "status": status.as_u16()}),
    };
    let _ = out.send(Message::text(reply.to_string())).await;
}

fn parse_roots(request: &Value) -> Result<Vec<PathBuf>, (http::StatusCode, String)> {
    Ok(request["roots"]
        .as_array()
        .ok_or_else(|| (http::StatusCode::BAD_REQUEST, "Missing host roots".into()))?
        .iter()
        .filter_map(Value::as_str)
        .filter_map(|r| check_dir(r).ok())
        .map(PathBuf::from)
        .collect())
}

fn parse_file_args(
    request: &Value,
) -> Result<(Vec<PathBuf>, String, String, String), (http::StatusCode, String)> {
    let roots = parse_roots(request)?;
    let cwd = check_dir(request["cwd"].as_str().unwrap_or(""))
        .map_err(|e| (http::StatusCode::BAD_REQUEST, e))?;
    let path = request["path"].as_str().unwrap_or("").to_owned();
    let scope = request["scope"].as_str().unwrap_or("location").to_owned();
    Ok((roots, cwd, path, scope))
}

async fn files_request(request: &Value) -> Result<Value, (http::StatusCode, String)> {
    let (roots, cwd, path, scope) = parse_file_args(request)?;
    let operation = request["operation"].as_str().unwrap_or("").to_owned();
    let hidden = request["hidden"].as_bool().unwrap_or(false);
    tokio::task::spawn_blocking(move || match operation.as_str() {
        "list" => agentworks_workspace::files::list(&roots, &cwd, &path, hidden),
        "read" => {
            use base64::Engine as _;
            let data = if scope == "session" {
                agentworks_workspace::files::read_in_session(&roots, &cwd, &path)?
            } else {
                agentworks_workspace::files::read_in_location(&roots, &cwd, &path)?
            };
            Ok(json!({
                "mime": data.mime,
                "bytes": base64::engine::general_purpose::STANDARD.encode(&data.bytes),
            }))
        }
        _ => Err((
            http::StatusCode::BAD_REQUEST,
            "Unsupported file operation".into(),
        )),
    })
    .await
    .map_err(|_| {
        (
            http::StatusCode::INTERNAL_SERVER_ERROR,
            "File operation failed".into(),
        )
    })?
}

async fn files_chunk_request(
    request: &Value,
) -> Result<agentworks_workspace::files::FileChunk, (http::StatusCode, String)> {
    let (roots, cwd, path, scope) = parse_file_args(request)?;
    let offset = request["offset"].as_u64().unwrap_or(0);
    let length = request["length"]
        .as_u64()
        .and_then(|n| usize::try_from(n).ok())
        .unwrap_or(agentworks_workspace::files::DOWNLOAD_CHUNK_BYTES);
    let session_scope = scope == "session";
    tokio::task::spawn_blocking(move || {
        agentworks_workspace::files::read_chunk(&roots, &cwd, &path, session_scope, offset, length)
    })
    .await
    .map_err(|_| {
        (
            http::StatusCode::INTERNAL_SERVER_ERROR,
            "File operation failed".into(),
        )
    })?
}

async fn diff_request(request: &Value) -> Result<Value, (http::StatusCode, String)> {
    let roots = parse_roots(request)?;
    let cwd = expand_home(request["cwd"].as_str().unwrap_or_default());
    let req = agentworks_workspace::diff::Request {
        mode: request["mode"].as_str().unwrap_or_default().to_owned(),
        base: request["base"].as_str().map(str::to_owned),
        commit: request["commit"].as_str().map(str::to_owned),
        file: request["file"].as_str().map(str::to_owned),
    };
    match tokio::time::timeout(
        Duration::from_secs(10),
        agentworks_workspace::diff::session_diff(&roots, &cwd, &req),
    )
    .await
    {
        Ok(result) => result,
        Err(_) => Err((
            http::StatusCode::REQUEST_TIMEOUT,
            "Git diff inspection timed out".into(),
        )),
    }
}

/// Which providers can actually start here, using the mise environment.
fn available_providers(env: &HashMap<String, String>) -> Vec<&'static str> {
    PROVIDERS
        .into_iter()
        .filter(|provider| !crate::provider::local_only(provider))
        .filter(|provider| match crate::provider::cli_provider(provider) {
            "demo" => true,
            "goose" => cfg!(feature = "goose"),
            _ => {
                let program = match cli_variable(provider) {
                    Some((variable, name)) => configured_cli(variable, name, env).into(),
                    None => harness_program(
                        provider,
                        &crate::provider::agent_config(provider, false, false),
                        env,
                    ),
                };
                resolve(&program, env).is_some()
            }
        })
        .collect()
}

/// The variable and default name of the CLI a Claude or Codex bridge starts.
fn cli_variable(provider: &str) -> Option<(&'static str, &'static str)> {
    match crate::provider::cli_provider(provider) {
        "claude" => Some(("CLAUDE_CODE_EXECUTABLE", "claude")),
        "codex" => Some(("CODEX_PATH", "codex")),
        _ => None,
    }
}

fn configured_cli(variable: &str, name: &str, env: &HashMap<String, String>) -> String {
    env.get(variable)
        .cloned()
        .or_else(|| std::env::var(variable).ok())
        .unwrap_or_else(|| name.into())
}

/// The program a provider's ACP agent runs. A host's configured OpenCode or
/// Antigravity path wins over the one this process found for itself.
fn harness_program(
    provider: &str,
    config: &agent_client_protocol::AcpAgentConfig,
    env: &HashMap<String, String>,
) -> PathBuf {
    let variable = match provider {
        "opencode" => "AGENTWORKS_OPENCODE_PATH",
        "antigravity" => "AGENTWORKS_ANTIGRAVITY_PATH",
        _ => return config.command().to_path_buf(),
    };
    env.get(variable)
        .map(PathBuf::from)
        .unwrap_or_else(|| config.command().to_path_buf())
}

/// Session secrets from the spawn request. Names are validated by the server; this
/// only keeps well-formed environment names and string values.
fn secret_environment(request: &Value) -> Vec<(String, String)> {
    request["environment"]
        .as_object()
        .into_iter()
        .flatten()
        .filter(|(name, _)| {
            !name.is_empty()
                && !name.starts_with(|c: char| c.is_ascii_digit())
                && name
                    .chars()
                    .all(|c| c.is_ascii_uppercase() || c.is_ascii_digit() || c == '_')
        })
        .filter_map(|(name, value)| Some((name.clone(), value.as_str()?.to_owned())))
        .collect()
}

/// Environment the host's settings on the server add for harnesses; set once
/// from the server's welcome.
static HOST_ENVIRONMENT: std::sync::OnceLock<HashMap<String, String>> = std::sync::OnceLock::new();

fn with_host_environment(mut env: HashMap<String, String>) -> HashMap<String, String> {
    if let Some(configured) = HOST_ENVIRONMENT.get() {
        env.extend(configured.iter().map(|(k, v)| (k.clone(), v.clone())));
    }
    env
}

/// The environment harnesses run with in `dir`: mise's, then the host's settings.
async fn harness_env(dir: &Path) -> HashMap<String, String> {
    with_host_environment(mise_env(dir).await)
}

/// `mise env` for a directory, falling back to the global configuration when
/// the directory's own configuration cannot be used (for example, an
/// untrusted project config). Without mise, the inherited environment stands.
async fn mise_env(dir: &Path) -> HashMap<String, String> {
    let Some(mise) = find_mise() else {
        return HashMap::new();
    };
    for dir in [dir, &home()] {
        let output = tokio::time::timeout(
            Duration::from_secs(20),
            Command::new(&mise)
                .args(["env", "--json", "-C"])
                .arg(dir)
                .stdin(Stdio::null())
                .kill_on_drop(true)
                .output(),
        )
        .await;
        match output {
            Ok(Ok(output)) if output.status.success() => {
                if let Ok(map) = serde_json::from_slice::<HashMap<String, String>>(&output.stdout) {
                    return map;
                }
            }
            Ok(Ok(output)) => tracing::warn!(
                "mise env in {} failed: {}",
                dir.display(),
                String::from_utf8_lossy(&output.stderr).trim()
            ),
            _ => tracing::warn!("mise env in {} did not finish", dir.display()),
        }
    }
    HashMap::new()
}

fn find_mise() -> Option<PathBuf> {
    resolve(Path::new("mise"), &HashMap::new()).or_else(|| {
        let local = home().join(".local/bin/mise");
        local.is_file().then_some(local)
    })
}

/// Finds a bare program name on the PATH that the process will actually get.
fn resolve(program: &Path, env: &HashMap<String, String>) -> Option<PathBuf> {
    let path = env
        .get("PATH")
        .map(std::ffi::OsString::from)
        .or_else(|| std::env::var_os("PATH"));
    crate::provider::find_executable(program, path.as_deref())
}

fn expand_home(path: &str) -> PathBuf {
    match path.strip_prefix("~/") {
        Some(rest) => home().join(rest),
        None if path == "~" => home(),
        None => PathBuf::from(path),
    }
}

fn check_dir(path: &str) -> Result<String, String> {
    let expanded = expand_home(path);
    let canonical = agentworks_workspace::paths::canonicalize(&expanded)
        .map_err(|_| format!("{path} does not exist on this host."))?;
    if !canonical.is_dir() {
        return Err(format!("{path} is not a directory on this host."));
    }
    Ok(agentworks_workspace::paths::display(&canonical))
}

/// `$HOME`, or the profile directory on Windows, which does not set `HOME`.
fn home() -> PathBuf {
    std::env::home_dir().unwrap_or_else(|| "/".into())
}

fn hostname() -> Option<String> {
    sysinfo::System::host_name()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn secret_environment_keeps_only_well_formed_string_variables() {
        let request = json!({"environment":{"GITHUB_TOKEN":"a","_X1":"b","lower":"c","2FA":"d","A-B":"e","": "f","NUM":1}});
        let mut vars = secret_environment(&request);
        vars.sort();
        assert_eq!(
            vars,
            [
                ("GITHUB_TOKEN".into(), "a".into()),
                ("_X1".into(), "b".into())
            ]
        );
        assert!(secret_environment(&json!({})).is_empty());
    }
    #[test]
    fn native_codex_serves_both_codex_ids() {
        let env = HashMap::from([
            ("PATH".into(), "/nonexistent".into()),
            (
                "CODEX_PATH".into(),
                std::env::current_exe()
                    .unwrap()
                    .to_string_lossy()
                    .into_owned(),
            ),
        ]);
        let providers = available_providers(&env);
        assert!(providers.contains(&"codex-rust"));
        assert!(providers.contains(&"codex"));
        assert_eq!(providers.contains(&"goose"), cfg!(feature = "goose"));
    }
    #[test]
    fn workers_never_offer_local_only_hermes() {
        let dir = std::env::temp_dir().join(format!("aw-worker-hermes-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("hermes"), "").unwrap();
        let env = HashMap::from([("PATH".into(), dir.to_string_lossy().into_owned())]);
        let providers = available_providers(&env);
        std::fs::remove_dir_all(&dir).unwrap();
        assert!(!providers.contains(&"hermes"));
        assert!(!providers.contains(&"hermes-managed"));
    }
    #[test]
    fn configured_opencode_path_is_found_and_spawned() {
        let exe = std::env::current_exe()
            .unwrap()
            .to_string_lossy()
            .into_owned();
        let env = HashMap::from([
            ("PATH".into(), "/nonexistent".into()),
            ("AGENTWORKS_OPENCODE_PATH".into(), exe.clone()),
        ]);
        assert!(available_providers(&env).contains(&"opencode"));
        let config = crate::provider::agent_config("opencode", false, false);
        assert_eq!(
            harness_program("opencode", &config, &env),
            PathBuf::from(&exe)
        );
        let without = HashMap::from([("PATH".into(), "/nonexistent".into())]);
        assert_eq!(
            harness_program("opencode", &config, &without),
            config.command()
        );
    }
    #[test]
    fn native_claude_serves_both_claude_ids() {
        let env = HashMap::from([
            ("PATH".into(), "/nonexistent".into()),
            (
                "CLAUDE_CODE_EXECUTABLE".into(),
                std::env::current_exe()
                    .unwrap()
                    .to_string_lossy()
                    .into_owned(),
            ),
        ]);
        let providers = available_providers(&env);
        assert!(providers.contains(&"claude-rust"));
        assert!(providers.contains(&"claude"));
    }
    #[tokio::test]
    async fn git_context_is_bounded_and_reads_only_repository_metadata() {
        let dir = std::env::temp_dir().join(format!("worker-git-context-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(dir.join("repo")).unwrap();
        std::fs::create_dir_all(dir.join("outside")).unwrap();
        let dir = std::fs::canonicalize(dir).unwrap();
        let repo = dir.join("repo");
        let run = |args: &[&str]| {
            assert!(
                std::process::Command::new("git")
                    .current_dir(&repo)
                    .args(args)
                    .env_remove("GIT_DIR")
                    .env_remove("GIT_WORK_TREE")
                    .output()
                    .unwrap()
                    .status
                    .success()
            );
        };
        run(&["init", "-b", "topic"]);
        run(&[
            "remote",
            "add",
            "origin",
            "git@ghe.example.com:team/repo.git",
        ]);
        let result =
            workspace_request(&json!({"operation":"gitContext","cwd":repo,"roots":[repo]}))
                .await
                .unwrap();
        assert_eq!(result["branch"], "topic");
        assert_eq!(result["origin"], "ghe.example.com:team/repo.git");
        assert!(
            workspace_request(
                &json!({"operation":"gitContext","cwd":dir.join("outside"),"roots":[repo]})
            )
            .await
            .is_err()
        );
        std::fs::remove_dir_all(dir).unwrap();
    }
    #[tokio::test]
    async fn directory_operations_stay_inside_host_roots() {
        let dir =
            std::env::temp_dir().join(format!("agentworks-worker-dirs-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(dir.join("root")).unwrap();
        std::fs::create_dir_all(dir.join("outside")).unwrap();
        let dir = std::fs::canonicalize(dir).unwrap();
        let root = dir.join("root");
        let roots = json!([root]);
        let created = workspace_request(
            &json!({"operation":"createDirectory","roots":roots,"path":root,"name":"thing"}),
        )
        .await
        .unwrap();
        assert_eq!(created["path"], json!(root.join("thing")));
        let listed =
            workspace_request(&json!({"operation":"browseDirectories","roots":roots,"path":root}))
                .await
                .unwrap();
        assert_eq!(listed["entries"][0]["name"], "thing");
        let top = workspace_request(&json!({"operation":"browseDirectories","roots":roots}))
            .await
            .unwrap();
        assert_eq!(top["entries"][0]["path"], json!(root));
        let outside = dir.join("outside");
        assert!(
            workspace_request(
                &json!({"operation":"createDirectory","roots":roots,"path":outside,"name":"x"})
            )
            .await
            .is_err()
        );
        assert!(
            workspace_request(
                &json!({"operation":"browseDirectories","roots":roots,"path":outside})
            )
            .await
            .is_err()
        );
        assert!(!outside.join("x").exists());
        std::fs::remove_dir_all(dir).unwrap();
    }
    #[tokio::test]
    async fn replacement_waits_for_ownership_and_other_hosts_remain_independent() {
        let dir =
            std::env::temp_dir().join(format!("agentworks-worker-lock-{}", uuid::Uuid::new_v4()));
        let id = uuid::Uuid::new_v4().to_string();
        let first = ownership_at(&dir, &id).await.unwrap();
        assert!(
            tokio::time::timeout(Duration::from_millis(200), ownership_at(&dir, &id))
                .await
                .is_err()
        );
        let other = ownership_at(&dir, &uuid::Uuid::new_v4().to_string())
            .await
            .unwrap();
        drop(first);
        let replacement = ownership_at(&dir, &id).await.unwrap();
        assert!(ownership_at(&dir, "../../outside").await.is_err());
        drop((other, replacement));
        std::fs::remove_dir_all(dir).unwrap();
    }
    #[tokio::test]
    async fn file_operations_stay_inside_host_roots() {
        let dir =
            std::env::temp_dir().join(format!("agentworks-worker-files-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(dir.join("root/app")).unwrap();
        std::fs::create_dir_all(dir.join("root/sibling")).unwrap();
        std::fs::create_dir_all(dir.join("outside")).unwrap();
        let dir = std::fs::canonicalize(dir).unwrap();
        let root = dir.join("root");
        let app = root.join("app");
        std::fs::write(app.join("hello.txt"), "hi remote").unwrap();
        std::fs::write(root.join("sibling/other.txt"), "sibling").unwrap();
        std::fs::write(dir.join("outside/secret.txt"), "secret").unwrap();

        let listed = files_request(
            &json!({"operation":"list","roots":[root],"cwd":app,"path":"","hidden":false}),
        )
        .await
        .unwrap();
        assert_eq!(listed["entries"][0]["name"], "hello.txt");

        let read = files_request(
            &json!({"operation":"read","scope":"location","roots":[root],"cwd":app,"path":"hello.txt"}),
        )
        .await
        .unwrap();
        use base64::Engine as _;
        assert_eq!(
            base64::engine::general_purpose::STANDARD
                .decode(read["bytes"].as_str().unwrap())
                .unwrap(),
            b"hi remote"
        );

        assert_eq!(
            files_request(
                &json!({"operation":"read","scope":"location","roots":[root],"cwd":app,"path":"../sibling/other.txt"})
            )
            .await
            .unwrap_err()
            .0,
            http::StatusCode::FORBIDDEN
        );
        assert!(
            files_request(
                &json!({"operation":"read","scope":"session","roots":[root],"cwd":app,"path":"../sibling/other.txt"})
            )
            .await
            .is_ok()
        );
        assert_eq!(
            files_request(
                &json!({"operation":"read","scope":"session","roots":[root],"cwd":app,"path":"../../outside/secret.txt"})
            )
            .await
            .unwrap_err()
            .0,
            http::StatusCode::FORBIDDEN
        );

        let large = vec![b'z'; (agentworks_workspace::files::MAX_FILE_BYTES as usize) + 64];
        std::fs::write(app.join("big.bin"), &large).unwrap();
        let chunk = files_chunk_request(&json!({
            "scope": "location",
            "roots": [root],
            "cwd": app,
            "path": "big.bin",
            "offset": agentworks_workspace::files::MAX_FILE_BYTES,
            "length": 64
        }))
        .await
        .unwrap();
        assert_eq!(chunk.total_size, large.len() as u64);
        assert_eq!(chunk.bytes, vec![b'z'; 64]);

        std::fs::remove_dir_all(dir).unwrap();
    }
    #[tokio::test]
    async fn diff_operations_stay_inside_host_roots_and_return_patches() {
        let dir =
            std::env::temp_dir().join(format!("agentworks-worker-diff-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(dir.join("root/repo")).unwrap();
        std::fs::create_dir_all(dir.join("outside")).unwrap();
        let dir = std::fs::canonicalize(dir).unwrap();
        let root = dir.join("root");
        let repo = root.join("repo");
        let run = |args: &[&str]| {
            assert!(
                std::process::Command::new("git")
                    .current_dir(&repo)
                    .args(args)
                    .env_remove("GIT_DIR")
                    .env_remove("GIT_WORK_TREE")
                    .output()
                    .unwrap()
                    .status
                    .success()
            );
        };
        run(&["init", "-b", "main"]);
        std::fs::write(repo.join("tracked.txt"), "before\n").unwrap();
        run(&["add", "tracked.txt"]);
        run(&[
            "-c",
            "user.name=Fixture",
            "-c",
            "user.email=fixture@example.test",
            "commit",
            "-m",
            "initial",
        ]);
        std::fs::write(repo.join("tracked.txt"), "after\n").unwrap();

        let list = diff_request(&json!({"roots":[root],"cwd":repo,"mode":"unstaged"}))
            .await
            .unwrap();
        assert_eq!(list["context"]["status"], "git");
        assert_eq!(list["files"], json!(["tracked.txt"]));
        assert_eq!(list["stats"]["added"], 1);
        assert_eq!(list["stats"]["removed"], 1);

        let patch = diff_request(
            &json!({"roots":[root],"cwd":repo,"mode":"unstaged","file":"tracked.txt"}),
        )
        .await
        .unwrap();
        assert!(patch["patch"].as_str().unwrap().contains("+after"));

        assert_eq!(
            diff_request(&json!({"roots":[root],"cwd":dir.join("outside")}))
                .await
                .unwrap_err()
                .0,
            http::StatusCode::FORBIDDEN
        );
        std::fs::remove_dir_all(dir).unwrap();
    }
}
