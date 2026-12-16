//! SSH supervisors, worker framing, and remote ACP/terminal transports.
use futures::channel::mpsc::{UnboundedReceiver, UnboundedSender, unbounded};
use futures::{SinkExt, StreamExt};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::{
    collections::{BTreeMap, HashMap, VecDeque},
    io,
    path::PathBuf,
    process::Stdio,
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering},
    },
    time::{Duration, Instant},
};
use tokio::sync::{mpsc, oneshot};
use tokio::{
    io::{AsyncBufRead, AsyncBufReadExt, AsyncRead, AsyncReadExt, BufReader},
    process::Command,
};
use tokio_tungstenite::tungstenite::{Message, protocol::WebSocketConfig};
use tracing::Instrument;

/// A remote execution host. The server reaches it over SSH and starts the
/// Agentworks worker there; all session state stays on this server. The
/// built-in `local` host is synthesized at read time and is never stored here.
#[derive(Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Host {
    pub id: String,
    pub name: String,
    /// Anything `ssh` accepts as a destination: `user@host`, a config alias, or
    /// an `ssh://` URI. Keys, ports and jump hosts come from the SSH config.
    #[serde(default)]
    pub destination: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub identity_file: Option<PathBuf>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub known_hosts_file: Option<PathBuf>,
    /// Shell command on the remote host that runs the Agentworks binary.
    #[serde(default)]
    pub command: String,
    /// Working directories offered for sessions on this host. Paths are the
    /// host's own; `~/` refers to the remote user's home.
    #[serde(default)]
    pub roots: Vec<String>,
    /// Harness executables by tool (`claude`, `codex`, `opencode`,
    /// `antigravity`), as paths on the host. Each sets the variable the harness
    /// reads, so nobody has to know its name.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub tools: BTreeMap<String, String>,
    /// Extra environment for the worker's harnesses, applied over the host's
    /// own and its mise environment.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub environment: BTreeMap<String, String>,
}
/// The variable each configurable harness tool is located by.
pub const TOOL_VARIABLES: [(&str, &str); 4] = [
    ("claude", "CLAUDE_CODE_EXECUTABLE"),
    ("codex", "CODEX_PATH"),
    ("opencode", "AGENTWORKS_OPENCODE_PATH"),
    ("antigravity", "AGENTWORKS_ANTIGRAVITY_PATH"),
];
impl Host {
    /// What the worker applies: the configured variables, then the tool paths.
    pub fn worker_environment(&self) -> BTreeMap<String, String> {
        let mut environment = self.environment.clone();
        for (tool, variable) in TOOL_VARIABLES {
            if let Some(path) = self.tools.get(tool) {
                environment.insert(variable.into(), path.clone());
            }
        }
        environment
    }
}
pub const DEFAULT_REMOTE_COMMAND: &str = "agentworks";
pub const PROTOCOL: u64 = 3;
/// This build's version, `<major>.<minor>.<commit count>` (e.g. `0.1.376`), or
/// `<major>.<minor>.0-dev` when the count is unknown; see build.rs. Unlike the
/// protocol, a different version still connects, but is shown as out of date.
pub const BUILD: &str = env!("AGENTWORKS_BUILD");

/// Whether a worker reporting `build` is out of date with this server. A `-dev`
/// version on either side cannot be compared; a worker too old to report a
/// build is out of date.
pub fn outdated(worker_build: Option<&str>) -> Option<bool> {
    let known = |b: &str| !b.is_empty() && !b.ends_with("-dev");
    match worker_build.filter(|b| !b.is_empty()) {
        None => Some(true),
        Some(b) if known(b) && known(BUILD) => Some(b != BUILD),
        Some(_) => None,
    }
}
const MAX_FRAME: usize = 64 * 1024 * 1024;
/// The worker prints this line on stdout before the WebSocket starts. Anything
/// earlier, such as output from the remote shell's startup files, is skipped.
pub const READY: &str = "agentworks worker ready";
const MAX_PREAMBLE: usize = 64 * 1024;
pub const PROVIDERS: [&str; 11] = [
    "demo",
    "claude",
    "claude-rust",
    "codex",
    "codex-rust",
    "opencode",
    "antigravity",
    "goose",
    "harness",
    "hermes",
    "hermes-managed",
];
const PING_EVERY: Duration = Duration::from_secs(15);
const SILENCE_LIMIT: Duration = Duration::from_secs(45);
/// Covers the SSH handshake plus starting the remote binary.
const CONNECT_TIMEOUT: Duration = Duration::from_secs(45);
const HELLO_TIMEOUT: Duration = Duration::from_secs(50);
const MIN_BACKOFF: Duration = Duration::from_secs(2);
const MAX_BACKOFF: Duration = Duration::from_secs(60);
const LOG_LINES: usize = 6;

#[derive(Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Link {
    /// `connecting`, `connected`, or `offline`.
    pub status: &'static str,
    /// Why the host is offline, including the tail of ssh's output.
    pub detail: String,
    pub since: u64,
    /// What the worker reported in its hello: version, platform, hostname, providers.
    pub worker: Option<Value>,
}

pub struct Hosts {
    links: Mutex<HashMap<String, Link>>,
    /// The generation guards against a just-stopped supervisor writing status
    /// over its replacement.
    tasks: Mutex<HashMap<String, (u64, tokio::task::AbortHandle)>>,
    generation: AtomicU64,
    live: Mutex<HashMap<String, Arc<Live>>>,
    ssh: String,
}

static REGISTRY: std::sync::OnceLock<Arc<Hosts>> = std::sync::OnceLock::new();
/// The server's hosts, for code that only has a session in hand.
pub fn registry() -> Option<&'static Arc<Hosts>> {
    REGISTRY.get()
}

impl Hosts {
    /// Makes these hosts reachable through `registry()`; called once at startup.
    pub fn install(self: &Arc<Self>) {
        let _ = REGISTRY.set(self.clone());
    }
    pub fn new() -> Arc<Self> {
        Arc::new(Self {
            links: Default::default(),
            tasks: Default::default(),
            generation: AtomicU64::new(0),
            live: Default::default(),
            ssh: std::env::var("AGENTWORKS_SSH").unwrap_or_else(|_| "ssh".into()),
        })
    }
    /// Starts (or restarts) the supervisor that keeps this host connected.
    pub fn start(self: &Arc<Self>, host: Host) {
        self.stop(&host.id);
        let generation = self.generation.fetch_add(1, Ordering::Relaxed) + 1;
        let mut tasks = self.tasks.lock().unwrap();
        self.write_link(&host.id, "connecting", String::new(), None);
        let span = tracing::info_span!("host", host = %host.name);
        let task = tokio::spawn(
            self.clone()
                .supervise(host.clone(), generation)
                .instrument(span),
        );
        tasks.insert(host.id, (generation, task.abort_handle()));
    }
    /// Aborting the supervisor drops its ssh child, which is killed on drop.
    pub fn stop(&self, id: &str) {
        if let Some((_, task)) = self.tasks.lock().unwrap().remove(id) {
            task.abort();
        }
        self.links.lock().unwrap().remove(id);
        if let Some(live) = self.live.lock().unwrap().remove(id) {
            live.close("The host was disconnected.");
        }
    }
    pub fn stop_all(&self) {
        for (_, live) in self.live.lock().unwrap().drain() {
            live.close("The server is stopping.");
        }
        for (_, (_, task)) in self.tasks.lock().unwrap().drain() {
            task.abort();
        }
    }
    pub fn link(&self, id: &str) -> Link {
        self.links.lock().unwrap().get(id).cloned().unwrap_or(Link {
            status: "offline",
            detail: "Not started.".into(),
            since: 0,
            worker: None,
        })
    }
    fn write_link(&self, id: &str, status: &'static str, detail: String, worker: Option<Value>) {
        let since = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_millis() as u64;
        self.links.lock().unwrap().insert(
            id.into(),
            Link {
                status,
                detail,
                since,
                worker,
            },
        );
    }
    /// The connected worker for a host, if its link is up.
    pub fn live(&self, id: &str) -> Option<Arc<Live>> {
        self.live.lock().unwrap().get(id).cloned()
    }
    fn set_live(&self, id: &str, generation: u64, live: Option<Arc<Live>>) {
        let tasks = self.tasks.lock().unwrap();
        if tasks.get(id).is_some_and(|(g, _)| *g == generation) {
            let mut map = self.live.lock().unwrap();
            match live {
                Some(live) => map.insert(id.into(), live),
                None => map.remove(id),
            };
        }
    }
    fn set(
        &self,
        id: &str,
        generation: u64,
        status: &'static str,
        detail: String,
        worker: Option<Value>,
    ) {
        let tasks = self.tasks.lock().unwrap();
        if tasks.get(id).is_some_and(|(g, _)| *g == generation) {
            self.write_link(id, status, detail, worker);
        }
    }

    async fn supervise(self: Arc<Self>, host: Host, generation: u64) {
        let mut backoff = MIN_BACKOFF;
        let mut last_failure = String::new();
        loop {
            // Keep the previous failure visible while retrying.
            self.set(
                &host.id,
                generation,
                "connecting",
                last_failure.clone(),
                None,
            );
            let started = Instant::now();
            let reason = self.connect_once(&host, generation).await;
            tracing::warn!("Offline: {reason}");
            // A link that stayed up for a while was healthy; retry promptly.
            if started.elapsed() > MAX_BACKOFF {
                backoff = MIN_BACKOFF;
            }
            self.set(
                &host.id,
                generation,
                "offline",
                format!("{reason} Retrying in {}s.", backoff.as_secs()),
                None,
            );
            last_failure = reason;
            tokio::time::sleep(backoff).await;
            backoff = (backoff * 2).min(MAX_BACKOFF);
        }
    }

    /// Runs one ssh session for its whole life and returns why it ended.
    async fn connect_once(&self, host: &Host, generation: u64) -> String {
        let started = Instant::now();
        let mut child = match Command::new(&self.ssh)
            .args(ssh_args(host))
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true)
            .spawn()
        {
            Ok(child) => child,
            Err(e) => return format!("Could not run {}: {e}.", self.ssh),
        };
        // `Child::wait` closes stdin before waiting, and we poll it to notice
        // ssh exiting, so the link's ends must live outside the child handle.
        let (Some(stdin), Some(stdout)) = (child.stdin.take(), child.stdout.take()) else {
            return "Could not attach to ssh's input and output.".into();
        };
        let log: Arc<Mutex<VecDeque<String>>> = Default::default();
        // The worker logs to stderr, so its lines join the server's log here.
        collect(child.stderr.take(), log.clone());
        let tail = |log: &Arc<Mutex<VecDeque<String>>>| {
            let lines = log.lock().unwrap();
            if lines.is_empty() {
                String::new()
            } else {
                format!(
                    " Last output: {}",
                    lines.iter().cloned().collect::<Vec<_>>().join(" / ")
                )
            }
        };
        let exited = |status: io::Result<std::process::ExitStatus>| async {
            // Give the output readers a moment to capture ssh's last words.
            tokio::time::sleep(Duration::from_millis(200)).await;
            match status {
                Ok(status) => {
                    let output = tail(&log);
                    format!(
                        "ssh exited ({status}).{output}{}",
                        if host.identity_file.is_some() {
                            ""
                        } else {
                            auth_hint(&output)
                        }
                    )
                }
                Err(e) => format!("ssh failed: {e}."),
            }
        };

        let mut stdout = BufReader::new(stdout);
        tokio::select! {
            found = tokio::time::timeout(CONNECT_TIMEOUT, skip_preamble(&mut stdout, &log)) => match found {
                Ok(Ok(())) => {}
                // Usually ssh is exiting; its status and stderr say why.
                Ok(Err(reason)) => return match tokio::time::timeout(Duration::from_secs(2), child.wait()).await {
                    Ok(status) => exited(status).await,
                    Err(_) => format!("{reason}{}", tail(&log)),
                },
                Err(_) => return format!("The worker did not start within {}s.{}", CONNECT_TIMEOUT.as_secs(), tail(&log)),
            },
            status = child.wait() => return exited(status).await,
        }
        // Any bytes buffered past the ready line belong to the WebSocket.
        let stream = tokio::io::join(stdout, stdin);

        let mut ws = match tokio::time::timeout(
            HELLO_TIMEOUT,
            tokio_tungstenite::accept_async_with_config(stream, Some(ws_config())),
        )
        .await
        {
            Ok(Ok(ws)) => ws,
            Ok(Err(e)) => return format!("WebSocket handshake failed: {e}."),
            Err(_) => return "WebSocket handshake timed out.".into(),
        };
        let hello = match tokio::time::timeout(HELLO_TIMEOUT, ws.next()).await {
            Ok(Some(Ok(Message::Text(text)))) => {
                serde_json::from_str::<Value>(&text).unwrap_or(Value::Null)
            }
            _ => return "The worker did not introduce itself.".into(),
        };
        let worker = match check_hello(&hello) {
            Ok(worker) => worker,
            Err(message) => {
                let _ = ws
                    .send(Message::text(
                        json!({"type":"error","message":message}).to_string(),
                    ))
                    .await;
                let _ = ws.close(None).await;
                return message;
            }
        };
        if ws
            .send(Message::text(
                json!({"type":"welcome","protocol":PROTOCOL,"hostId":host.id,"log":crate::log::configured(),"environment":host.worker_environment()}).to_string(),
            ))
            .await
            .is_err()
        {
            return "Connection lost during the handshake.".into();
        }

        // A replacement must own the host lock before any sessions may use it.
        // The previous worker retains that lock throughout process cleanup.
        let ready = match tokio::time::timeout(HELLO_TIMEOUT, ws.next()).await {
            Ok(Some(Ok(Message::Text(text)))) => serde_json::from_str::<Value>(&text)
                .ok()
                .filter(|v| v["type"] == "ready" && v["protocol"] == PROTOCOL),
            _ => None,
        };
        let Some(ready) = ready else {
            return "The worker did not confirm exclusive host ownership.".into();
        };
        // Harnesses found with the host's configured environment replace the
        // ones the hello reported without it.
        let mut worker = worker;
        if ready["providers"].is_array() {
            worker["providers"] = json!(known_providers(&ready));
            worker["tools"] = ready["tools"].clone();
        }

        // One writer owns the socket; sessions and pings queue frames for it.
        let (mut sink, mut frames) = ws.split();
        let (out, mut outgoing) = mpsc::channel::<Message>(256);
        let writer = tokio::spawn(async move {
            while let Some(message) = outgoing.recv().await {
                if sink.send(message).await.is_err() {
                    break;
                }
            }
            let _ = sink.close().await;
        });
        tracing::info!(elapsed_ms = crate::log::ms(started), "Connected");
        let live = Arc::new(Live::new(out.clone(), worker.clone()));
        let _connection = ConnectionGuard {
            live: live.clone(),
            writer,
        };
        self.set_live(&host.id, generation, Some(live.clone()));
        self.set(
            &host.id,
            generation,
            "connected",
            String::new(),
            Some(worker),
        );

        let mut last_heard = Instant::now();
        let mut ping = tokio::time::interval(PING_EVERY);
        ping.tick().await;
        let ended: Result<String, io::Result<std::process::ExitStatus>> = loop {
            tokio::select! {
                frame = frames.next() => match frame {
                    None | Some(Ok(Message::Close(_))) => break Ok("The worker closed the connection.".into()),
                    Some(Err(e)) => break Ok(format!("Connection error: {e}.")),
                    Some(Ok(message)) => {
                        last_heard = Instant::now();
                        live.receive(message);
                    }
                },
                status = child.wait() => break Err(status),
                _ = ping.tick() => {
                    if last_heard.elapsed() > SILENCE_LIMIT {
                        break Ok("The worker stopped responding.".into());
                    }
                    if out.try_send(Message::Ping(Default::default())).is_err() {
                        break Ok("Connection lost.".into());
                    }
                }
            }
        };
        // Sessions on this host see their streams end, as after a server restart.
        self.set_live(&host.id, generation, None);
        live.close("The host disconnected.");
        match ended {
            Err(status) => exited(status).await,
            // If ssh is exiting too, its output usually says why.
            Ok(reason) => {
                match tokio::time::timeout(Duration::from_millis(500), child.wait()).await {
                    Ok(status) => format!("{reason} {}", exited(status).await),
                    Err(_) => reason,
                }
            }
        }
    }
}

/// Also runs when a reconnect or shutdown aborts the supervisor future.
struct ConnectionGuard {
    live: Arc<Live>,
    writer: tokio::task::JoinHandle<()>,
}
impl Drop for ConnectionGuard {
    fn drop(&mut self) {
        self.live.close("The host disconnected.");
        self.writer.abort();
    }
}

/// Dropping the last dashboard's server collector sends explicit stop. A full
/// transport queue cannot block cancellation; the worker lease is the fallback.
pub struct MetricsSubscription {
    live: Arc<Live>,
    id: u64,
    sample: tokio::sync::watch::Receiver<Value>,
}
impl MetricsSubscription {
    pub fn same_connection(&self, live: &Arc<Live>) -> bool {
        Arc::ptr_eq(&self.live, live)
    }
    pub fn latest(&self) -> Result<Value, String> {
        if self.live.closed.load(Ordering::Acquire) || self.sample.has_changed().is_err() {
            return Err("Remote metrics connection closed".into());
        }
        self.live
            .out
            .try_send(Message::text(
                json!({"type":"metricsStart","subscription":self.id}).to_string(),
            ))
            .map_err(|_| "Remote metrics lease could not be renewed")?;
        Ok(self.sample.borrow().clone())
    }
}
impl Drop for MetricsSubscription {
    fn drop(&mut self) {
        let mut metrics = self.live.metrics.lock().unwrap();
        if metrics.as_ref().is_some_and(|(id, _)| *id == self.id) {
            *metrics = None;
            let _ = self.live.out.try_send(Message::text(
                json!({"type":"metricsStop","subscription":self.id}).to_string(),
            ));
        }
    }
}

/// Generous limits: one ACP line, such as a replayed transcript or an image,
/// travels as one frame.
pub fn ws_config() -> WebSocketConfig {
    WebSocketConfig::default()
        .max_message_size(Some(MAX_FRAME))
        .max_frame_size(Some(MAX_FRAME))
}

#[derive(Debug)]
enum Reply {
    Text(String),
    Binary(Vec<u8>),
}

/// A connected worker, as seen by the rest of the server. Each remote process
/// gets a channel number; its ACP lines travel as binary frames prefixed with
/// that number, and control messages travel as JSON text frames.
pub struct Live {
    closed: AtomicBool,
    out: mpsc::Sender<Message>,
    channels: Mutex<HashMap<u32, UnboundedSender<io::Result<String>>>>,
    next_channel: AtomicU32,
    terminals: Mutex<HashMap<u32, tokio::sync::watch::Sender<crate::terminal::Frame>>>,
    requests: Mutex<HashMap<u64, oneshot::Sender<Result<Reply, String>>>>,
    next_request: AtomicU64,
    worker: Value,
    mcp: Mutex<HashMap<u32, (std::net::SocketAddr, String)>>,
    mcp_slots: Arc<tokio::sync::Semaphore>,

    metrics: Mutex<Option<(u64, tokio::sync::watch::Sender<Value>)>>,
}

impl Live {
    /// Capabilities and host metadata advertised by this worker at connection time.
    pub fn worker(&self) -> &Value {
        &self.worker
    }

    fn new(out: mpsc::Sender<Message>, worker: Value) -> Self {
        Self {
            closed: AtomicBool::new(false),
            out,
            channels: Default::default(),
            next_channel: AtomicU32::new(0),
            terminals: Default::default(),
            requests: Default::default(),
            next_request: AtomicU64::new(0),
            worker,
            mcp: Default::default(),
            mcp_slots: Arc::new(tokio::sync::Semaphore::new(16)),

            metrics: Default::default(),
        }
    }
    pub fn has_provider(&self, provider: &str) -> bool {
        !self.closed.load(Ordering::Acquire)
            && self.worker["providers"]
                .as_array()
                .is_some_and(|p| p.iter().any(|p| p == provider))
    }
    pub fn supports_file_stream(&self) -> bool {
        !self.closed.load(Ordering::Acquire)
            && self.worker["files"] == true
            && self.worker["fileStream"] == true
    }
    fn receive(&self, message: Message) {
        match message {
            Message::Binary(data)
                if data.len() >= 12
                    && u32::from_be_bytes([data[0], data[1], data[2], data[3]]) == 0 =>
            {
                let id = u64::from_be_bytes(data[4..12].try_into().unwrap());
                if let Some(tx) = self.requests.lock().unwrap().remove(&id) {
                    let _ = tx.send(Ok(Reply::Binary(data[12..].to_vec())));
                }
            }
            Message::Binary(data) if data.len() >= 4 => {
                let channel = u32::from_be_bytes([data[0], data[1], data[2], data[3]]);
                if channel == 0 {
                    return;
                }
                let line = String::from_utf8_lossy(&data[4..]).into_owned();
                if let Some(tx) = self.channels.lock().unwrap().get(&channel) {
                    let _ = tx.unbounded_send(Ok(line));
                }
            }
            Message::Text(text) => {
                let Ok(value) = serde_json::from_str::<Value>(&text) else {
                    return;
                };
                match value["type"].as_str() {
                    Some("mcpRequest") => {
                        if !value["request"].as_u64().is_some_and(|id| id > 0) {
                            return;
                        }
                        let Ok(slot) = self.mcp_slots.clone().try_acquire_owned() else {
                            let _ = self.out.try_send(Message::text(json!({"type":"mcpReply","request":value["request"],"result":crate::mcp_relay::unavailable()}).to_string()));
                            return;
                        };
                        let binding = if self.closed.load(Ordering::Acquire)
                            || !crate::mcp_relay::valid_call(&value["call"])
                        {
                            None
                        } else {
                            let token = value["call"]["token"].as_str().unwrap_or("");
                            self.mcp
                                .lock()
                                .unwrap()
                                .values()
                                .find(|(_, t)| t == token)
                                .cloned()
                        };
                        let out = self.out.clone();
                        tokio::spawn(async move {
                            let _slot = slot;
                            let result = if let Some((endpoint, token)) = binding {
                                crate::mcp_relay::forward(
                                    endpoint,
                                    &token,
                                    value["call"]["operation"].as_str().unwrap_or(""),
                                    value["call"]["arguments"].clone(),
                                )
                                .await
                            } else {
                                crate::mcp_relay::denied()
                            };
                            let _ = out.try_send(Message::text(json!({"type":"mcpReply","request":value["request"],"result":result}).to_string()));
                        });
                    }
                    Some("metricsEvent") => {
                        if text.len() > crate::metrics::MAX_EVENT_BYTES
                            || !crate::metrics::valid_sample(&value["sample"])
                        {
                            return;
                        }
                        let metrics = self.metrics.lock().unwrap();
                        if let Some((id, tx)) = metrics.as_ref()
                            && value["subscription"].as_u64() == Some(*id)
                        {
                            tx.send_replace(value["sample"].clone());
                        }
                    }
                    Some("terminalFrame") => {
                        let channel = value["channel"].as_u64().unwrap_or(0) as u32;
                        if let Ok(mut frame) =
                            serde_json::from_value::<crate::terminal::Frame>(value["frame"].clone())
                        {
                            let mut terminals = self.terminals.lock().unwrap();
                            if let Some(tx) = terminals.get(&channel) {
                                let Some(history) = frame.history.restore(&tx.borrow().history)
                                else {
                                    return;
                                };
                                frame.history = history;
                                tx.send_replace(frame.clone());
                            }
                            if frame.exited {
                                terminals.remove(&channel);
                            }
                        }
                    }
                    Some("exit") => {
                        let channel = value["channel"].as_u64().unwrap_or(0) as u32;
                        self.mcp.lock().unwrap().remove(&channel);
                        if let Some(tx) = self.channels.lock().unwrap().remove(&channel) {
                            let message = value["message"].as_str().unwrap_or("");
                            if !message.is_empty() {
                                let _ =
                                    tx.unbounded_send(Err(io::Error::other(message.to_string())));
                            }
                        }
                    }
                    Some("reply") => {
                        let id = value["request"].as_u64().unwrap_or(0);
                        if let Some(tx) = self.requests.lock().unwrap().remove(&id) {
                            let _ = tx.send(match value["error"].as_str() {
                                Some(error) => Err(error.to_string()),
                                None => Ok(Reply::Text(if value.get("result").is_some() {
                                    value["result"].to_string()
                                } else {
                                    value["path"].as_str().unwrap_or("").to_string()
                                })),
                            });
                        }
                    }
                    _ => {}
                }
            }
            _ => {}
        }
    }
    fn close(&self, reason: &str) {
        self.closed.store(true, Ordering::Release);
        self.mcp.lock().unwrap().clear();

        self.metrics.lock().unwrap().take();
        for (_, tx) in self.channels.lock().unwrap().drain() {
            let _ = tx.unbounded_send(Err(io::Error::other(reason.to_string())));
        }
        for (_, tx) in self.terminals.lock().unwrap().drain() {
            tx.send_modify(|frame| {
                frame.seq += 1;
                frame.exited = true;
                frame.error = Some(reason.to_string());
                frame.delta.clear();
            });
        }
        for (_, tx) in self.requests.lock().unwrap().drain() {
            let _ = tx.send(Err(reason.to_string()));
        }
    }
    /// One server collector owns this subscription, regardless of browser count.
    pub fn metrics(self: &Arc<Self>) -> Result<MetricsSubscription, String> {
        if self.worker["hostMetrics"] != 1 {
            return Err("Update this host's worker to enable host metrics".into());
        }
        let mut metrics = self.metrics.lock().unwrap();
        if self.closed.load(Ordering::Acquire) {
            return Err("Host disconnected".into());
        }
        if metrics.is_some() {
            return Err("Previous metrics subscription is stopping".into());
        }
        let id = self.next_request.fetch_add(1, Ordering::Relaxed) + 1;
        let (tx, sample) =
            tokio::sync::watch::channel(crate::metrics::unavailable("Waiting for remote metrics"));
        self.out
            .try_send(Message::text(
                json!({"type":"metricsStart","subscription":id}).to_string(),
            ))
            .map_err(|_| "Remote metrics transport unavailable")?;
        *metrics = Some((id, tx));
        Ok(MetricsSubscription {
            live: self.clone(),
            id,
            sample,
        })
    }
    pub fn home_terminal(self: &Arc<Self>) -> Result<crate::terminal::Handle, String> {
        let home = self.worker["home"]
            .as_str()
            .filter(|home| agentworks_workspace::paths::normalize(home).is_some())
            .ok_or_else(|| "Update the remote worker to enable host terminals.".to_string())?;
        self.terminal(home)
    }
    pub fn provider_auth_terminal(
        self: &Arc<Self>,
        kind: &str,
        id: &str,
    ) -> Result<crate::terminal::Handle, String> {
        if self.worker["providerAuthTerminal"] != true {
            return Err("Update the remote worker to enable subscription sign-in".into());
        }
        self.terminal_request("", json!({"kind":kind,"id":id}))
    }
    pub fn terminal(self: &Arc<Self>, cwd: &str) -> Result<crate::terminal::Handle, String> {
        self.terminal_request(cwd, Value::Null)
    }
    fn terminal_request(
        self: &Arc<Self>,
        cwd: &str,
        auth: Value,
    ) -> Result<crate::terminal::Handle, String> {
        if self.worker["terminal"] != true {
            return Err("Update the remote worker to enable terminals.".into());
        }
        let channel = self.next_channel.fetch_add(1, Ordering::Relaxed) + 1;
        let (frames, receiver) = tokio::sync::watch::channel(crate::terminal::Frame {
            cols: 80,
            rows: 24,
            ..Default::default()
        });
        {
            let mut terminals = self.terminals.lock().unwrap();
            if self.closed.load(Ordering::Acquire) {
                return Err("The host disconnected.".into());
            }
            terminals.insert(channel, frames);
        }
        if self
            .out
            .try_send(Message::text(
                json!({"type":"terminalOpen","channel":channel,"cwd":cwd,"providerAuth":auth})
                    .to_string(),
            ))
            .is_err()
        {
            self.terminals.lock().unwrap().remove(&channel);
            return Err("The host disconnected.".into());
        }
        let (input, mut incoming) = mpsc::channel::<crate::terminal::Input>(64);
        let stopped = Arc::new(AtomicBool::new(false));
        let stop = stopped.clone();
        let live = self.clone();
        let mut closed = receiver.clone();
        tokio::spawn(async move {
            let mut check = tokio::time::interval(Duration::from_millis(100));
            loop {
                tokio::select! {
                    _ = check.tick() => {if stop.load(Ordering::Acquire) || live.closed.load(Ordering::Acquire) {break;}},
                    input = incoming.recv() => {
                        let Some(input) = input else {break;};
                        if live.out.try_send(Message::text(json!({"type":"terminalInput","channel":channel,"input":input}).to_string())).is_err() {break;}
                    }
                }
            }
            let _ = live.out.try_send(Message::text(
                json!({"type":"terminalClose","channel":channel}).to_string(),
            ));
            // Keep the link alive until the worker confirms PTY cleanup. The
            // timeout also covers a blocked worker before host teardown.
            let _ = tokio::time::timeout(Duration::from_secs(5), async {
                while closed.changed().await.is_ok() {}
            })
            .await;
            if let Some(tx) = live.terminals.lock().unwrap().remove(&channel) {
                tx.send_modify(|frame| {
                    frame.seq += 1;
                    frame.exited = true;
                    frame.error = Some("Terminal connection closed".into());
                    frame.delta.clear();
                });
            }
        });
        Ok(crate::terminal::Handle {
            input,
            frames: receiver,
            stopped,
        })
    }
    /// Asks the worker to resolve a directory on its machine, returning the
    /// canonical path.
    pub async fn check_dir(&self, path: &str) -> Result<String, String> {
        self.request(json!({"type":"checkDir","path":path})).await
    }
    pub async fn workspace(&self, mut request: Value) -> Result<Value, String> {
        if self.worker["workspace"] != true {
            return Err("Update the worker on this host to enable remote worktrees.".into());
        }
        request["type"] = json!("workspace");
        let result = self.request(request).await?;
        serde_json::from_str(&result).map_err(|_| "Invalid workspace reply".into())
    }
    fn parse_status_reply(
        result: &str,
        invalid_reply: &str,
    ) -> Result<Value, (http::StatusCode, String)> {
        let value: Value = serde_json::from_str(result)
            .map_err(|_| (http::StatusCode::BAD_GATEWAY, invalid_reply.to_owned()))?;
        if let Some(error) = value.get("error").and_then(Value::as_str) {
            let status = value["status"]
                .as_u64()
                .and_then(|c| u16::try_from(c).ok())
                .and_then(|c| http::StatusCode::from_u16(c).ok())
                .unwrap_or(http::StatusCode::BAD_REQUEST);
            return Err((status, error.to_owned()));
        }
        Ok(value)
    }
    async fn status_request(
        &self,
        kind: &str,
        mut request: Value,
        invalid_reply: &str,
    ) -> Result<Value, (http::StatusCode, String)> {
        request["type"] = json!(kind);
        let result = self
            .request(request)
            .await
            .map_err(|e| (http::StatusCode::CONFLICT, e))?;
        Self::parse_status_reply(&result, invalid_reply)
    }
    pub async fn files(&self, request: Value) -> Result<Value, (http::StatusCode, String)> {
        if self.worker["files"] != true {
            return Err((
                http::StatusCode::CONFLICT,
                "Update the worker on this host to view files there.".into(),
            ));
        }
        self.status_request("files", request, "Invalid file reply")
            .await
    }
    pub async fn file_chunk(
        &self,
        mut request: Value,
    ) -> Result<agentworks_workspace::files::FileChunk, (http::StatusCode, String)> {
        if self.worker["files"] != true || self.worker["fileStream"] != true {
            return Err((
                http::StatusCode::CONFLICT,
                "Update the worker on this host to stream file downloads.".into(),
            ));
        }
        request["type"] = json!("files");
        request["operation"] = json!("readChunk");
        match self
            .request_raw(request)
            .await
            .map_err(|e| (http::StatusCode::CONFLICT, e))?
        {
            Reply::Text(text) => {
                Self::parse_status_reply(&text, "Invalid file chunk reply")?;
                Err((
                    http::StatusCode::BAD_GATEWAY,
                    "Unexpected text file chunk reply".into(),
                ))
            }
            Reply::Binary(mut payload) => {
                if payload.len() < 10 {
                    return Err((
                        http::StatusCode::BAD_GATEWAY,
                        "Invalid remote file chunk".into(),
                    ));
                }
                let total_size = u64::from_be_bytes(payload[..8].try_into().unwrap());
                let mime_len = u16::from_be_bytes(payload[8..10].try_into().unwrap()) as usize;
                if payload.len() < 10 + mime_len {
                    return Err((
                        http::StatusCode::BAD_GATEWAY,
                        "Invalid remote file chunk header".into(),
                    ));
                }
                let mime_raw = std::str::from_utf8(&payload[10..10 + mime_len]).map_err(|_| {
                    (
                        http::StatusCode::BAD_GATEWAY,
                        "Invalid remote file MIME".into(),
                    )
                })?;
                let mime = agentworks_workspace::files::safe_mime(mime_raw);
                let bytes = payload.split_off(10 + mime_len);
                Ok(agentworks_workspace::files::FileChunk {
                    mime,
                    total_size,
                    bytes,
                })
            }
        }
    }
    pub async fn git_diff(&self, request: Value) -> Result<Value, (http::StatusCode, String)> {
        if self.worker["gitDiff"] != true {
            return Err((
                http::StatusCode::CONFLICT,
                "Update the worker on this host to view Git diffs there.".into(),
            ));
        }
        self.status_request("gitDiff", request, "Invalid diff reply")
            .await
    }
    pub async fn antigravity_quota(&self) -> Result<Value, String> {
        if self.worker["antigravityQuota"] != true {
            return Err("Update this host's worker to retrieve Antigravity quota".into());
        }
        let result = self.request(json!({"type":"antigravityQuota"})).await?;
        serde_json::from_str(&result).map_err(|_| "Invalid Antigravity quota reply".into())
    }
    pub async fn model_providers(&self, mut request: Value) -> Result<Value, String> {
        if self.worker["modelProviders"] != true {
            return Err("Update this host's worker to configure model providers".into());
        }
        request["type"] = json!("modelProviders");
        let result = self.request(request).await?;
        serde_json::from_str(&result).map_err(|_| "Invalid model provider reply".into())
    }
    async fn request(&self, request: Value) -> Result<String, String> {
        match self.request_raw(request).await? {
            Reply::Text(text) => Ok(text),
            Reply::Binary(_) => Err("Unexpected binary reply".into()),
        }
    }
    async fn request_raw(&self, mut request: Value) -> Result<Reply, String> {
        // Lifecycle operations perform several bounded Git checks plus adapter
        // shutdown. Directory validation retains its shorter deadline.
        let timeout = if request["type"] == "antigravityQuota" {
            Duration::from_secs(40)
        } else if request["type"] == "workspace" && request["operation"] == "runWorktreeHooks" {
            Duration::from_secs(360)
        } else if request["type"] == "workspace" && request["operation"] == "populateWorktree" {
            // A checkout of a large repository; Git's own deadline is shorter.
            Duration::from_secs(660)
        } else if request["type"] == "workspace" {
            Duration::from_secs(120)
        } else if request["type"] == "files" {
            Duration::from_secs(30)
        } else {
            Duration::from_secs(15)
        };
        let id = self.next_request.fetch_add(1, Ordering::Relaxed) + 1;
        let (tx, rx) = oneshot::channel();
        {
            let mut requests = self.requests.lock().unwrap();
            if self.closed.load(Ordering::Acquire) {
                return Err("The host disconnected.".into());
            }
            requests.insert(id, tx);
        }
        let _pending = DirectoryRequest { live: self, id };
        let kind = request["operation"]
            .as_str()
            .or(request["type"].as_str())
            .unwrap_or("")
            .to_owned();
        request["request"] = json!(id);
        let request = request.to_string();
        let started = Instant::now();
        if self.out.send(Message::text(request)).await.is_err() {
            self.requests.lock().unwrap().remove(&id);
            return Err("The host disconnected.".into());
        }
        let result = match tokio::time::timeout(timeout, rx).await {
            Ok(Ok(result)) => result,
            _ => {
                self.requests.lock().unwrap().remove(&id);
                Err("The host did not answer.".into())
            }
        };
        tracing::debug!(
            request = kind,
            elapsed_ms = crate::log::ms(started),
            ok = result.is_ok(),
            "Host request finished"
        );
        result
    }
    /// Starts an agent adapter on the worker. The returned transport carries
    /// its ACP lines; dropping the guard stops the remote process.
    pub fn spawn(
        self: &Arc<Self>,
        provider: &str,
        cwd: &str,
        host_profile: bool,
    ) -> Result<(RemoteLines, Spawned), String> {
        self.spawn_profile(provider, cwd, host_profile, None, None)
    }
    /// `session` names the Agentworks session in the harness environment.
    /// Older workers ignore it.
    pub fn spawn_profile(
        self: &Arc<Self>,
        provider: &str,
        cwd: &str,
        host_profile: bool,
        model_provider: Option<&crate::model_providers::Connection>,
        session: Option<&str>,
    ) -> Result<(RemoteLines, Spawned), String> {
        self.spawn_session(
            provider,
            cwd,
            host_profile,
            model_provider,
            session,
            &Default::default(),
        )
    }
    /// Like `spawn_profile`, adding session secrets to the adapter's environment.
    /// The spawn frame carrying them is never logged on either end.
    pub fn spawn_session(
        self: &Arc<Self>,
        provider: &str,
        cwd: &str,
        host_profile: bool,
        model_provider: Option<&crate::model_providers::Connection>,
        session: Option<&str>,
        environment: &std::collections::BTreeMap<&str, &str>,
    ) -> Result<(RemoteLines, Spawned), String> {
        if model_provider.is_some_and(|p| p.store_profile.is_some() || p.override_session_provider)
            && self.worker["gooseSessionBinding"] != true
        {
            return Err("Update this host's worker to preserve the history store and provider binding of this Goose session".into());
        }
        if !environment.is_empty() && self.worker["secretEnvironment"] != true {
            return Err("Update this host's worker to use session secrets".into());
        }
        if model_provider.is_some_and(|p| p.profile.kind == "chatgpt_codex")
            && self.worker["managedCodexAuth"] != true
        {
            return Err("Update this host's worker to use server-managed Codex sign-in".into());
        }
        if model_provider.is_some() && provider == "opencode" {
            if self.worker["opencodeModelProviders"] != true {
                return Err(
                    "Update this host's worker to use model provider profiles with OpenCode".into(),
                );
            }
        } else if model_provider.is_some() && self.worker["sharedModelProviders"] != true {
            return Err("Update this host's worker to use model provider profiles".into());
        }
        let channel = self.next_channel.fetch_add(1, Ordering::Relaxed) + 1;
        let (incoming_tx, incoming) = unbounded();
        {
            let mut channels = self.channels.lock().unwrap();
            if self.closed.load(Ordering::Acquire) {
                return Err("The host disconnected.".into());
            }
            channels.insert(channel, incoming_tx);
        }
        let mut spawn = json!({"type":"spawn","channel":channel,"provider":provider,"cwd":cwd,"hostProfile":host_profile,"modelConnection":model_provider,"session":session});
        if !environment.is_empty() {
            spawn["environment"] = json!(environment);
        }
        if self.out.try_send(Message::text(spawn.to_string())).is_err() {
            self.channels.lock().unwrap().remove(&channel);
            return Err("The host disconnected.".into());
        }
        let (outgoing, mut lines) = futures::channel::mpsc::channel::<String>(64);
        let out = self.out.clone();
        let forward = tokio::spawn(async move {
            while let Some(line) = lines.next().await {
                let mut frame = Vec::with_capacity(line.len() + 4);
                frame.extend_from_slice(&channel.to_be_bytes());
                frame.extend_from_slice(line.as_bytes());
                if out.send(Message::binary(frame)).await.is_err() {
                    break;
                }
            }
        });
        let outgoing: RemoteSink = Box::pin(outgoing.sink_map_err(io::Error::other));
        Ok((
            agent_client_protocol::Lines::new(outgoing, incoming),
            Spawned {
                live: self.clone(),
                channel,
                forward,
            },
        ))
    }
}

/// An API timeout/cancellation must not leave an unanswered request registered.
struct DirectoryRequest<'a> {
    live: &'a Live,
    id: u64,
}
impl Drop for DirectoryRequest<'_> {
    fn drop(&mut self) {
        self.live.requests.lock().unwrap().remove(&self.id);
    }
}

type RemoteSink = std::pin::Pin<Box<dyn futures::Sink<String, Error = io::Error> + Send>>;
pub type RemoteLines =
    agent_client_protocol::Lines<RemoteSink, UnboundedReceiver<io::Result<String>>>;

/// Keeps a remote process alive; dropping it asks the worker to stop it.
pub struct Spawned {
    live: Arc<Live>,
    channel: u32,
    forward: tokio::task::JoinHandle<()>,
}
impl Spawned {
    /// Bind only this live ACP channel to the session's existing bridge credential.
    pub fn bind_mcp(&self, endpoint: std::net::SocketAddr, token: String) {
        let mut bindings = self.live.mcp.lock().unwrap();
        if self.live.worker["mcpRelay"].is_object()
            && !self.live.closed.load(Ordering::Acquire)
            && self
                .live
                .channels
                .lock()
                .unwrap()
                .contains_key(&self.channel)
        {
            bindings.insert(self.channel, (endpoint, token));
        }
    }
}
impl Drop for Spawned {
    fn drop(&mut self) {
        self.live.mcp.lock().unwrap().remove(&self.channel);
        self.forward.abort();
        if self
            .live
            .channels
            .lock()
            .unwrap()
            .remove(&self.channel)
            .is_some()
        {
            let kill = json!({"type":"kill","channel":self.channel}).to_string();
            if let Err(mpsc::error::TrySendError::Full(message)) =
                self.live.out.try_send(Message::text(kill))
            {
                let out = self.live.out.clone();
                tokio::spawn(async move {
                    let _ = out.send(message).await;
                });
            }
        }
    }
}

fn ssh_args(host: &Host) -> Vec<String> {
    let mut args: Vec<String> = [
        "-T",
        "-o",
        "BatchMode=yes",
        "-o",
        "ServerAliveInterval=15",
        "-o",
        "ServerAliveCountMax=3",
        "-o",
        "ConnectTimeout=20",
    ]
    .map(String::from)
    .into();
    args.extend(managed_ssh_args(host));
    args.push("--".into());
    args.push(host.destination.clone());
    // ssh hands this line to the remote user's shell. The command is operator
    // configuration.
    args.push(format!("{} agent --stdio", host.command));
    args
}

pub fn known_hosts_option(path: &std::path::Path) -> String {
    // -o values are parsed as ssh_config syntax, even though no shell is used.
    let path = path.to_string_lossy().replace('%', "%%");
    format!(
        "UserKnownHostsFile={}",
        serde_json::to_string(&path).unwrap()
    )
}

pub fn managed_ssh_args(host: &Host) -> Vec<String> {
    let mut args = Vec::new();
    if let Some(identity) = &host.identity_file {
        args.extend([
            "-i".into(),
            identity.to_string_lossy().into_owned(),
            "-o".into(),
            "IdentitiesOnly=yes".into(),
            "-o".into(),
            "IdentityAgent=none".into(),
        ]);
    }
    if let Some(known) = &host.known_hosts_file {
        args.extend([
            "-o".into(),
            known_hosts_option(known),
            "-o".into(),
            "StrictHostKeyChecking=yes".into(),
        ]);
    }
    args
}

/// A service often starts without the login session's SSH agent, which makes
/// passphrase-protected keys unusable and ssh's own message unhelpful.
fn auth_hint(output: &str) -> &'static str {
    let agent = std::env::var_os("SSH_AUTH_SOCK").is_some_and(|s| !s.is_empty());
    if output.contains("Permission denied") && !agent {
        " This server has no SSH agent (SSH_AUTH_SOCK is not set), so passphrase-protected keys cannot be used. See Remote hosts in the README."
    } else {
        ""
    }
}

fn known_providers(message: &Value) -> Vec<&'static str> {
    message
        .get("providers")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(Value::as_str)
        .filter_map(|p| PROVIDERS.iter().copied().find(|known| *known == p))
        .filter(|p| !crate::provider::local_only(p))
        .collect()
}

/// Validates the worker's hello and keeps known metadata and capabilities.
fn check_hello(hello: &Value) -> Result<Value, String> {
    if hello.get("type").and_then(Value::as_str) != Some("hello") {
        return Err("The worker sent an unexpected first message.".into());
    }
    let protocol = hello.get("protocol").and_then(Value::as_u64).unwrap_or(0);
    if protocol != PROTOCOL {
        return Err(format!(
            "The worker speaks protocol {protocol}; this server needs {PROTOCOL}. Update the Agentworks binary on the host."
        ));
    }
    let text = |key: &str, max: usize| {
        hello
            .get(key)
            .and_then(Value::as_str)
            .unwrap_or("")
            .chars()
            .take(max)
            .collect::<String>()
    };
    let providers = known_providers(hello);
    Ok(json!({
        "version": text("version", 40),
        "build": text("build", 80),
        "platform": text("platform", 40),
        "hostname": text("hostname", 80),
        "providers": providers,
        "tools": hello["tools"],
        "mcpRelay": hello["mcpRelay"],
        "workspace": hello["workspace"] == true,
        "gitSettings": hello["gitSettings"] == true,
        "gitContext": hello["gitContext"] == true,
        "gitDiff": hello["gitDiff"] == true,
        "deferredWorktree": hello["deferredWorktree"] == true,
        "modelProviders": hello["modelProviders"] == true,
        "antigravityQuota": hello["antigravityQuota"] == true,
        "sharedModelProviders": hello["sharedModelProviders"] == true,
        "gooseSessionBinding": hello["gooseSessionBinding"] == true,
        "opencodeModelProviders": hello["opencodeModelProviders"] == true,
        "worktreeCleanup": hello["worktreeCleanup"] == true,
        "directories": hello["directories"] == true,
        "files": hello["files"] == true,
        "fileStream": hello["fileStream"] == true,
        "terminal": hello["terminal"].as_bool().unwrap_or(false),
        "hostMetrics": if hello["hostMetrics"].as_u64() == Some(1) { 1 } else { 0 },
        "providerAuthTerminal": hello["providerAuthTerminal"] == true,
        "managedCodexAuth": hello["managedCodexAuth"] == true,
        "home": text("home", 4096),
    }))
}

fn push_line(log: &Mutex<VecDeque<String>>, line: &str) {
    let line: String = line.trim().chars().take(300).collect();
    if line.is_empty() {
        return;
    }
    let mut log = log.lock().unwrap();
    if log.len() == LOG_LINES {
        log.pop_front();
    }
    log.push_back(line);
}

fn collect(
    output: Option<impl AsyncRead + Unpin + Send + 'static>,
    log: Arc<Mutex<VecDeque<String>>>,
) {
    let Some(output) = output else { return };
    tokio::spawn(
        async move {
            let mut lines = BufReader::new(output).lines();
            while let Ok(Some(line)) = lines.next_line().await {
                tracing::info!(target: "agentworks::worker", "{line}");
                push_line(&log, &line);
            }
        }
        .in_current_span(),
    );
}

/// Reads ssh's stdout up to the worker's ready line, keeping what came before
/// for diagnostics.
async fn skip_preamble(
    stdout: &mut (impl AsyncBufRead + Unpin),
    log: &Arc<Mutex<VecDeque<String>>>,
) -> Result<(), String> {
    let mut seen = 0;
    loop {
        let mut line = Vec::new();
        let read = (&mut *stdout)
            .take((MAX_PREAMBLE - seen + 1) as u64)
            .read_until(b'\n', &mut line)
            .await
            .map_err(|e| format!("Reading from ssh failed: {e}."))?;
        if read == 0 {
            return Err("ssh closed the connection before the worker started.".into());
        }
        seen += read;
        if seen > MAX_PREAMBLE {
            return Err("Too much output before the worker started.".into());
        }
        let text = String::from_utf8_lossy(&line);
        if text.trim_end() == READY {
            return Ok(());
        }
        push_line(log, &text);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn builds_compare_only_when_both_are_known() {
        let prefix = concat!(
            env!("CARGO_PKG_VERSION_MAJOR"),
            ".",
            env!("CARGO_PKG_VERSION_MINOR"),
            "."
        );
        let patch = BUILD.strip_prefix(prefix).unwrap();
        assert!(patch == "0-dev" || patch.parse::<u64>().is_ok(), "{BUILD}");
        assert_eq!(outdated(None), Some(true));
        assert_eq!(outdated(Some("")), Some(true));
        assert_eq!(outdated(Some("0.1.0-dev")), None);
        if BUILD.ends_with("-dev") {
            assert_eq!(outdated(Some("0.1.12")), None);
        } else {
            assert_eq!(outdated(Some(BUILD)), Some(false));
            assert_eq!(outdated(Some("0.0.1")), Some(true));
            // Workers from before commit-count versions report a commit hash.
            assert_eq!(outdated(Some("0.1.0+0123456789ab")), Some(true));
        }
    }

    #[tokio::test]
    async fn mcp_credentials_are_scoped_to_live_channels_and_links() {
        let (out, mut frames) = mpsc::channel(16);
        let live = Arc::new(Live::new(out, json!({"mcpRelay":{},"providers":["demo"]})));
        let (_lines, guard) = live.spawn("demo", "/remote", false).unwrap();
        frames.recv().await.unwrap();
        guard.bind_mcp("127.0.0.1:1".parse().unwrap(), "session-token".into());
        assert_eq!(live.mcp.lock().unwrap().len(), 1);
        live.receive(Message::text(json!({"type":"mcpRequest","request":1,"call":{"token":"other-host-token","operation":"read_inbox","arguments":{}}}).to_string()));
        let reply: Value =
            serde_json::from_str(frames.recv().await.unwrap().to_text().unwrap()).unwrap();
        assert_eq!(reply["result"]["error"]["status"], 403);
        live.receive(Message::text(
            json!({"type":"exit","channel":guard.channel}).to_string(),
        ));
        assert!(live.mcp.lock().unwrap().is_empty());
        guard.bind_mcp("127.0.0.1:1".parse().unwrap(), "stale".into());
        assert!(live.mcp.lock().unwrap().is_empty());
        drop(guard);
        let (_lines, guard) = live.spawn("demo", "/remote", false).unwrap();
        guard.bind_mcp("127.0.0.1:1".parse().unwrap(), "live".into());
        drop(guard);
        assert!(live.mcp.lock().unwrap().is_empty());
        let (_lines, guard) = live.spawn("demo", "/remote", false).unwrap();
        guard.bind_mcp("127.0.0.1:1".parse().unwrap(), "live".into());
        live.close("disconnected");
        guard.bind_mcp("127.0.0.1:1".parse().unwrap(), "stale".into());
        assert!(live.mcp.lock().unwrap().is_empty());
    }

    #[tokio::test]
    async fn rebound_goose_sessions_never_spawn_on_workers_without_binding_support() {
        let connection: crate::model_providers::Connection = serde_json::from_value(json!({"profile":{"id":"target","name":"target","baseUrl":"https://target.invalid/v1","defaultModel":"chosen"},"api_key":null,"store_profile":"original","override_session_provider":true})).unwrap();
        let (out, mut frames) = mpsc::channel(16);
        let old = Arc::new(Live::new(out, json!({"sharedModelProviders":true})));
        let error = old
            .spawn_profile(
                "goose",
                "/remote",
                false,
                Some(&connection),
                Some("session"),
            )
            .err()
            .unwrap();
        assert!(error.contains("Update this host's worker"));
        assert!(frames.try_recv().is_err());
        let (out, mut frames) = mpsc::channel(16);
        let worker = check_hello(&json!({"type":"hello","protocol":PROTOCOL,"sharedModelProviders":true,"gooseSessionBinding":true})).unwrap();
        let new = Arc::new(Live::new(out, worker));
        let (_lines, _guard) = new
            .spawn_profile(
                "goose",
                "/remote",
                false,
                Some(&connection),
                Some("session"),
            )
            .unwrap();
        let frame: Value =
            serde_json::from_str(frames.recv().await.unwrap().to_text().unwrap()).unwrap();
        assert_eq!(frame["modelConnection"]["store_profile"], "original");
        assert_eq!(frame["modelConnection"]["override_session_provider"], true);
        assert_eq!(
            check_hello(&json!({"type":"hello","protocol":PROTOCOL})).unwrap()["gooseSessionBinding"],
            false
        );
    }

    #[tokio::test]
    async fn session_secrets_need_a_capable_worker_and_ride_only_their_spawn_frame() {
        let environment = std::collections::BTreeMap::from([("GITHUB_TOKEN", "fixture-value")]);
        let (out, mut frames) = mpsc::channel(16);
        let old = Arc::new(Live::new(out, json!({"providers":["demo"]})));
        let error = old
            .spawn_session("demo", "/remote", false, None, None, &environment)
            .err()
            .unwrap();
        assert!(error.contains("Update this host's worker"));
        assert!(
            frames.try_recv().is_err(),
            "nothing is sent to an old worker"
        );
        let (_lines, _guard) = old.spawn("demo", "/remote", false).unwrap();
        let frame: Value =
            serde_json::from_str(frames.recv().await.unwrap().to_text().unwrap()).unwrap();
        assert!(frame.get("environment").is_none());

        let (out, mut frames) = mpsc::channel(16);
        let live = Arc::new(Live::new(
            out,
            json!({"providers":["demo"],"secretEnvironment":true}),
        ));
        let (_lines, _guard) = live
            .spawn_session("demo", "/remote", false, None, None, &environment)
            .unwrap();
        let frame: Value =
            serde_json::from_str(frames.recv().await.unwrap().to_text().unwrap()).unwrap();
        assert_eq!(frame["type"], "spawn");
        assert_eq!(
            frame["environment"],
            json!({"GITHUB_TOKEN":"fixture-value"})
        );
    }

    #[tokio::test]
    async fn metrics_capability_events_stop_and_disconnect_are_fenced() {
        let (out, mut sent) = mpsc::channel(16);
        let old = Arc::new(Live::new(out.clone(), json!({})));
        assert!(old.metrics().is_err());
        assert!(sent.try_recv().is_err());
        let hello =
            check_hello(&json!({"type":"hello","protocol":PROTOCOL,"hostMetrics":1})).unwrap();
        assert_eq!(hello["hostMetrics"], 1);
        let live = Arc::new(Live::new(out, hello));
        let subscription = live.metrics().unwrap();
        let start: Value =
            serde_json::from_str(sent.recv().await.unwrap().to_text().unwrap()).unwrap();
        assert_eq!(start["type"], "metricsStart");
        let id = start["subscription"].as_u64().unwrap();
        assert!(live.metrics().is_err()); // a second collector cannot start
        let (events, mut incoming) = mpsc::channel(8);
        let mut worker = crate::metrics::WorkerMetrics::default();
        worker.start(id, events);
        let event = tokio::time::timeout(Duration::from_secs(2), incoming.recv())
            .await
            .unwrap()
            .unwrap();
        live.receive(event);
        let sample = subscription.latest().unwrap();
        assert!(crate::metrics::valid_sample(&sample));
        assert_eq!(
            sample["cpu"]["reason"],
            "Warming up: waiting for interval delta"
        );
        let renewed: Value =
            serde_json::from_str(sent.recv().await.unwrap().to_text().unwrap()).unwrap();
        assert_eq!(renewed["subscription"], id);
        live.receive(Message::text(
            json!({"type":"metricsEvent","subscription":id+1,"sample":{"reason":"late"}})
                .to_string(),
        ));
        assert_eq!(*subscription.sample.borrow(), sample);
        live.receive(Message::text(
            json!({"type":"metricsEvent","subscription":id,"sample":{"cpu":{"percent":"bad"}}})
                .to_string(),
        ));
        assert_eq!(*subscription.sample.borrow(), sample);
        drop(subscription);
        let stop: Value =
            serde_json::from_str(sent.recv().await.unwrap().to_text().unwrap()).unwrap();
        assert_eq!(stop, json!({"type":"metricsStop","subscription":id}));
        worker.stop(id);
        let next = live.metrics().unwrap();
        assert_ne!(next.id, id);
        let replacement = Arc::new(Live::new(live.out.clone(), json!({"hostMetrics":1})));
        assert!(!next.same_connection(&replacement));
        live.receive(Message::text(
            json!({"type":"metricsEvent","subscription":id,"sample":{"reason":"late after stop"}})
                .to_string(),
        ));
        assert_eq!(next.sample.borrow()["reason"], "Waiting for remote metrics");
        live.close("disconnected");
        assert!(next.latest().is_err());
        assert!(live.metrics().is_err());
    }

    #[tokio::test]
    async fn aborting_a_connection_closes_sessions_and_pending_directory_checks() {
        let (out, _rx) = mpsc::channel(8);
        let live = Arc::new(Live::new(out, json!({"providers":["demo"]})));
        let (channel_tx, mut channel_rx) = unbounded();
        live.channels.lock().unwrap().insert(1, channel_tx);
        let (request_tx, request_rx) = oneshot::channel();
        live.requests.lock().unwrap().insert(1, request_tx);
        let writer = tokio::spawn(std::future::pending::<()>());
        let aborted = writer.abort_handle();
        drop(ConnectionGuard {
            live: live.clone(),
            writer,
        });
        assert!(!live.has_provider("demo"));
        assert!(live.spawn("demo", "/remote", false).is_err());
        assert!(
            live.check_dir("/remote")
                .await
                .unwrap_err()
                .contains("disconnected")
        );
        assert!(
            channel_rx
                .next()
                .await
                .unwrap()
                .unwrap_err()
                .to_string()
                .contains("disconnected")
        );
        assert!(channel_rx.next().await.is_none());
        assert!(
            request_rx
                .await
                .unwrap()
                .unwrap_err()
                .contains("disconnected")
        );
        tokio::task::yield_now().await;
        assert!(aborted.is_finished());
    }

    #[tokio::test]
    async fn cancelling_directory_validation_removes_its_pending_request() {
        let (out, mut frames) = mpsc::channel(8);
        let live = Arc::new(Live::new(out, json!({"providers":["demo"]})));
        let checking = live.clone();
        let task = tokio::spawn(async move { checking.check_dir("/remote/path").await });
        frames.recv().await.unwrap();
        assert_eq!(live.requests.lock().unwrap().len(), 1);
        task.abort();
        assert!(task.await.unwrap_err().is_cancelled());
        assert!(live.requests.lock().unwrap().is_empty());
    }

    #[tokio::test]
    async fn older_workers_reject_worktrees_without_sending_an_unknown_request() {
        let (out, mut frames) = mpsc::channel(8);
        let live = Live::new(out, json!({"providers":["demo"]}));
        assert!(
            live.workspace(json!({"operation":"list"}))
                .await
                .unwrap_err()
                .contains("Update the worker")
        );
        assert!(
            live.git_diff(json!({"cwd":"/remote"}))
                .await
                .unwrap_err()
                .1
                .contains("Update the worker")
        );
        assert!(frames.try_recv().is_err());
        assert!(live.requests.lock().unwrap().is_empty());
    }

    #[test]
    fn hello_preserves_explicit_git_context_and_diff_support() {
        for (capability, expected) in [
            (Some(json!(true)), true),
            (Some(json!(false)), false),
            (Some(json!("true")), false),
            (None, false),
        ] {
            let mut hello = json!({"type":"hello","protocol":PROTOCOL});
            if let Some(capability) = capability {
                hello["gitContext"] = capability.clone();
                hello["gitDiff"] = capability;
            }
            let worker = check_hello(&hello).unwrap();
            assert_eq!(worker["gitContext"], expected);
            assert_eq!(worker["gitDiff"], expected);
        }
    }

    #[test]
    fn hello_preserves_tool_paths_and_explicit_workspace_support() {
        let worker = check_hello(&json!({"type":"hello","protocol":PROTOCOL,"providers":["codex"],"tools":{"codex":"/remote/bin/codex"},"workspace":true,"worktreeCleanup":true,"directories":true})).unwrap();
        assert_eq!(worker["tools"]["codex"], "/remote/bin/codex");
        assert_eq!(worker["workspace"], true);
        assert_eq!(worker["worktreeCleanup"], true);
        assert_eq!(worker["directories"], true);
        let old =
            check_hello(&json!({"type":"hello","protocol":PROTOCOL,"providers":["demo"]})).unwrap();
        assert_eq!(old["workspace"], false);
        assert_eq!(old["worktreeCleanup"], false);
        assert_eq!(old["directories"], false);
    }

    #[test]
    fn ssh_command_runs_the_worker_over_stdio_and_cannot_take_options_from_the_destination() {
        let host = Host {
            id: "h".into(),
            name: "Box".into(),
            destination: "dev@box".into(),
            identity_file: None,
            known_hosts_file: None,
            command: "~/bin/agentworks".into(),
            roots: Vec::new(),
            tools: Default::default(),
            environment: Default::default(),
        };
        let args = ssh_args(&host);
        let dash = args.iter().position(|a| a == "--").unwrap();
        assert_eq!(
            &args[dash + 1..],
            ["dev@box", "~/bin/agentworks agent --stdio"]
        );
        assert!(!args.contains(&"-R".to_string()));
        assert!(args.contains(&"BatchMode=yes".to_string()));
    }

    #[tokio::test]
    async fn preamble_is_skipped_and_logged_and_bytes_after_ready_are_kept() {
        let log: Arc<Mutex<VecDeque<String>>> = Default::default();
        let mut input: &[u8] = b"Welcome to box\n\nagentworks worker ready\nGET /worker";
        skip_preamble(&mut input, &log).await.unwrap();
        assert_eq!(input, b"GET /worker");
        assert_eq!(
            log.lock().unwrap().iter().collect::<Vec<_>>(),
            ["Welcome to box"]
        );
        let mut closed: &[u8] = b"bash: agentworks: command not found\n";
        assert!(
            skip_preamble(&mut closed, &log)
                .await
                .unwrap_err()
                .contains("before the worker started")
        );
        let noise = vec![b'x'; MAX_PREAMBLE + 10];
        let mut flood: &[u8] = &[noise.as_slice(), b"\n"].concat();
        assert!(
            skip_preamble(&mut flood, &log)
                .await
                .unwrap_err()
                .contains("Too much output")
        );
        assert_eq!(
            flood.len(),
            10,
            "Preamble reads must stop at the byte limit even without a newline"
        );
    }

    #[test]
    fn hello_requires_matching_protocol_and_drops_unknown_providers() {
        assert!(check_hello(&json!({"type":"welcome"})).is_err());
        let old = check_hello(&json!({"type":"hello","protocol":0})).unwrap_err();
        assert!(old.contains("Update the Agentworks binary"), "{old}");
        let worker = check_hello(
            &json!({"type":"hello","protocol":PROTOCOL,"version":"0.1.0","platform":"linux-x86_64",
            "hostname":"box","providers":["demo","claude","rm -rf"]}),
        )
        .unwrap();
        assert_eq!(worker["providers"], json!(["demo", "claude"]));
        assert_eq!(worker["hostname"], "box");
        assert_eq!(worker["fileStream"], false);
    }

    #[tokio::test]
    async fn file_chunk_receives_binary_reply_and_reports_errors() {
        let (out, mut frames) = mpsc::channel(8);
        let live = Arc::new(Live::new(out, json!({"files": true, "fileStream": true})));
        assert!(live.supports_file_stream());

        let caller = live.clone();
        let task = tokio::spawn(async move {
            caller
                .file_chunk(json!({"scope":"location","cwd":"/w","roots":["/w"],"path":"a.bin","offset":0,"length":4}))
                .await
        });
        let sent = frames.recv().await.unwrap();
        let req: Value = serde_json::from_str(sent.to_text().unwrap()).unwrap();
        assert_eq!(req["type"], "files");
        assert_eq!(req["operation"], "readChunk");
        let id = req["request"].as_u64().unwrap();

        let mime = b"application/octet-stream";
        let mut frame = Vec::new();
        frame.extend_from_slice(&0u32.to_be_bytes());
        frame.extend_from_slice(&id.to_be_bytes());
        frame.extend_from_slice(&1234u64.to_be_bytes());
        frame.extend_from_slice(&(mime.len() as u16).to_be_bytes());
        frame.extend_from_slice(mime);
        frame.extend_from_slice(b"data");
        live.receive(Message::binary(frame));

        let chunk = task.await.unwrap().unwrap();
        assert_eq!(chunk.mime, "application/octet-stream");
        assert_eq!(chunk.total_size, 1234);
        assert_eq!(chunk.bytes, b"data");

        // Text error replies still propagate HTTP status and message.
        let caller = live.clone();
        let err_task = tokio::spawn(async move {
            caller
                .file_chunk(json!({"scope":"location","cwd":"/w","roots":["/w"],"path":"missing","offset":0,"length":4}))
                .await
        });
        let sent = frames.recv().await.unwrap();
        let req: Value = serde_json::from_str(sent.to_text().unwrap()).unwrap();
        let id = req["request"].as_u64().unwrap();
        live.receive(Message::text(
            json!({"type":"reply","request":id,"result":{"status":404,"error":"File unavailable"}})
                .to_string(),
        ));
        let (status, msg) = err_task.await.unwrap().unwrap_err();
        assert_eq!(status, http::StatusCode::NOT_FOUND);
        assert_eq!(msg, "File unavailable");
    }
}
