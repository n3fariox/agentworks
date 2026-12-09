use crate::{Request, wire};
use agent_client_protocol::{
    Client, ConnectionTo, Error, JsonRpcNotification, JsonRpcRequest, JsonRpcResponse,
    UntypedMessage,
};
use serde_json::{Value, json};
use std::{
    collections::{BTreeMap, HashMap, HashSet},
    ops::Deref,
    sync::{
        Arc, Mutex,
        atomic::{AtomicU8, Ordering},
    },
};

/// Negotiated version shared with all tasks on one adapter connection.
#[derive(Clone, Default)]
pub struct AgentProtocol(Arc<ProtocolState>);
#[derive(Default)]
struct ProtocolState {
    version: AtomicU8,
    active: Mutex<HashSet<String>>,
    states: Mutex<HashMap<String, String>>,
    replays: Mutex<HashMap<String, ReplayBuffer>>,
    background: Mutex<HashMap<String, BTreeMap<String, Value>>>,
    terminals: Mutex<HashMap<String, BTreeMap<String, Value>>>,
    replay_changed: tokio::sync::Notify,
}
struct ReplayBuffer {
    sessions: HashSet<String>,
    pending: Vec<UntypedMessage>,
}
impl AgentProtocol {
    pub fn version(&self) -> u8 {
        self.0.version.load(Ordering::SeqCst)
    }
    pub fn negotiate(&self, params: &Value) -> Result<u8, Error> {
        let requested = params["protocolVersion"]
            .as_u64()
            .filter(|v| *v <= 65535)
            .ok_or_else(Error::invalid_params)?;
        if requested == 0 {
            return Err(Error::invalid_params().data("Unsupported ACP protocol version"));
        }
        let version = requested.min(2) as u8;
        let old = self.version();
        if old != 0 && old != version {
            return Err(Error::invalid_params()
                .data("ACP version cannot change on an initialized connection"));
        }
        if version == 2
            && (!params["info"].is_object()
                || !params["info"]["name"].is_string()
                || !params["info"]["version"].is_string())
        {
            return Err(Error::invalid_params().data("ACP v2 requires implementation info"));
        }
        self.0.version.store(version, Ordering::SeqCst);
        Ok(version)
    }
}
/// Adapter-side connection that renders shared core events in the selected wire version.
#[derive(Clone)]
pub struct AgentConnection {
    raw: ConnectionTo<Client>,
    protocol: AgentProtocol,
    replay_owner: Option<String>,
}
impl Deref for AgentConnection {
    type Target = ConnectionTo<Client>;
    fn deref(&self) -> &Self::Target {
        &self.raw
    }
}
impl AgentConnection {
    pub fn new(raw: ConnectionTo<Client>, protocol: AgentProtocol) -> Self {
        Self {
            raw,
            protocol,
            replay_owner: None,
        }
    }
    pub fn is_v2(&self) -> bool {
        self.protocol.version() == 2
    }
    pub fn send_notification<N: JsonRpcNotification>(&self, notification: N) -> Result<(), Error> {
        let message = notification.to_untyped_message()?;
        if self.is_v2() && message.method == "session/update" {
            for update in wire::terminal_updates(&message.params["update"]) {
                self.send_update(UntypedMessage {
                    method: message.method.clone(),
                    params: json!({"sessionId":message.params["sessionId"], "update":update}),
                })?;
            }
        }
        self.send_update(message)
    }
    fn send_update(&self, mut message: UntypedMessage) -> Result<(), Error> {
        if self.is_v2() && message.method == "session/update" {
            let Some(update) = wire::agent_update(message.params["update"].take()) else {
                return Ok(());
            };
            message.params["update"] = update;
            if message.params["update"]["sessionUpdate"] == "state_update" {
                let background = self.protocol.0.background.lock().unwrap();
                message.params["update"]["background"] = json!(
                    background
                        .get(message.params["sessionId"].as_str().unwrap_or(""))
                        .map(|items| items.values().cloned().collect::<Vec<_>>())
                        .unwrap_or_default()
                );
            }
            if self.replay_owner.is_none()
                && message.params["update"]["sessionUpdate"] == "state_update"
                && let Some(id) = message.params["sessionId"].as_str()
            {
                if let Some(state) = message.params["update"]["state"].as_str() {
                    self.protocol
                        .0
                        .states
                        .lock()
                        .unwrap()
                        .insert(id.into(), state.into());
                }
                let mut active = self.protocol.0.active.lock().unwrap();
                match message.params["update"]["state"].as_str() {
                    Some("running" | "requires_action") => {
                        active.insert(id.into());
                    }
                    Some("idle" | "unknown") => {
                        active.remove(id);
                    }
                    _ => {}
                }
            }
        }
        if message.method == "session/update" {
            let mut replays = self.protocol.0.replays.lock().unwrap();
            if let Some(owner) = &self.replay_owner {
                if message.params["update"]["sessionUpdate"] == "subagent_update"
                    && let Some(child) = message.params["update"]["sessionId"].as_str()
                    && let Some(replay) = replays.get_mut(owner)
                {
                    replay.sessions.insert(child.into());
                }
            } else if let Some(session) = message.params["sessionId"].as_str()
                && let Some(replay) = replays
                    .values_mut()
                    .find(|replay| replay.sessions.contains(session))
            {
                replay.pending.push(message);
                return Ok(());
            }
            // Hold the gate through enqueueing so a live update cannot overtake
            // the replay marker and buffered updates during finish().
            if self.replay_owner.is_none() {
                self.record_terminal(&message);
            }
            return self.raw.send_notification(message);
        }
        self.raw.send_notification(message)
    }
    fn record_terminal(&self, message: &UntypedMessage) {
        let u = &message.params["update"];
        let (Some(session), Some(id)) = (
            message.params["sessionId"].as_str(),
            u["terminalId"].as_str(),
        ) else {
            return;
        };
        let mut terminals = self.protocol.0.terminals.lock().unwrap();
        let stored = terminals
            .entry(session.into())
            .or_default()
            .entry(id.into())
            .or_insert_with(|| json!({"sessionUpdate":"terminal_update","terminalId":id,"command":null,"cwd":null,"output":null,"exitStatus":null,"capabilities":null,"_meta":null}));
        wire::terminal_snapshot(stored, u);
    }
    pub fn is_replay(&self) -> bool {
        self.replay_owner.is_some()
    }
    pub fn send_request<R: JsonRpcRequest>(&self, request: R) -> Request<R::Response> {
        let this = self.clone();
        Request::new(async move {
            let mut message = request.to_untyped_message()?;
            let method = message.method.clone();
            if this.is_v2() && method == "session/request_permission" {
                message.params = wire::permission(message.params, true);
            }
            if let Some(session) = message.params["sessionId"].as_str() {
                loop {
                    let changed = this.protocol.0.replay_changed.notified();
                    tokio::pin!(changed);
                    changed.as_mut().enable();
                    if !this
                        .protocol
                        .0
                        .replays
                        .lock()
                        .unwrap()
                        .values()
                        .any(|r| r.sessions.contains(session))
                    {
                        break;
                    }
                    changed.await;
                }
            }
            let waiting = this.is_v2()
                && matches!(
                    method.as_str(),
                    "session/request_permission" | "elicitation/create"
                )
                && message.params["sessionId"]
                    .as_str()
                    .is_some_and(|id| this.protocol.0.active.lock().unwrap().contains(id));
            let session = message.params["sessionId"]
                .as_str()
                .unwrap_or("")
                .to_owned();
            if waiting {
                this.state(&session, "requires_action", None)?;
            }
            let result = this.raw.send_request(message).block_task().await;
            let still_active = waiting && this.protocol.0.active.lock().unwrap().contains(&session);
            if still_active {
                this.state(&session, "running", None)?;
            }
            R::Response::from_value(&method, result?)
        })
    }
    pub fn current_state(&self, id: &str) -> String {
        self.protocol
            .0
            .states
            .lock()
            .unwrap()
            .get(id)
            .cloned()
            .unwrap_or_else(|| "idle".into())
    }
    pub fn replay(&self, id: &str) -> Result<Replay, Error> {
        let mut replays = self.protocol.0.replays.lock().unwrap();
        if replays.values().any(|replay| replay.sessions.contains(id)) {
            return Err(Error::invalid_params().data("Replay is already in progress"));
        }
        replays.insert(
            id.into(),
            ReplayBuffer {
                sessions: HashSet::from([id.into()]),
                pending: Vec::new(),
            },
        );
        let mut connection = self.clone();
        connection.replay_owner = Some(id.into());
        Ok(Replay {
            connection,
            finished: false,
        })
    }
    /// Announce entities before adding them; end them before removing them.
    pub fn background(&self, session: &str, key: &str, item: Option<Value>) -> Result<(), Error> {
        if !self.is_v2() || self.replay_owner.is_some() {
            return Ok(());
        }
        {
            let mut background = self.protocol.0.background.lock().unwrap();
            let items = background.entry(session.into()).or_default();
            if let Some(item) = item {
                items.insert(key.into(), item);
            } else {
                items.remove(key);
            }
        }
        self.state(session, &self.current_state(session), None)
    }
    pub fn state(&self, id: &str, state: &str, stop: Option<&str>) -> Result<(), Error> {
        if !self.is_v2() {
            return Ok(());
        }
        let mut update = json!({"sessionUpdate":"state_update","state":state});
        if let Some(stop) = stop {
            update["stopReason"] = json!(stop);
        }
        self.send_notification(UntypedMessage {
            method: "session/update".into(),
            params: json!({"sessionId":id,"update":update}),
        })
    }
}

/// A history output gate. Live updates and new interactive requests wait until
/// the replay boundary. A failed replay flushes without manufacturing a marker.
pub struct Replay {
    connection: AgentConnection,
    finished: bool,
}
impl Deref for Replay {
    type Target = AgentConnection;
    fn deref(&self) -> &Self::Target {
        &self.connection
    }
}
impl Replay {
    pub fn finish(mut self) -> Result<(), Error> {
        self.flush(true)?;
        self.finished = true;
        Ok(())
    }
    fn flush(&self, complete: bool) -> Result<(), Error> {
        let owner = self.connection.replay_owner.as_ref().unwrap();
        let mut replays = self.connection.protocol.0.replays.lock().unwrap();
        if let Some(replay) = replays.remove(owner) {
            self.connection.protocol.0.replay_changed.notify_waiters();
            if complete {
                for session in replay.sessions {
                    self.connection.raw.send_notification(UntypedMessage {method:"session/update".into(),params:json!({"sessionId":session,"update":{"sessionUpdate":"replay_complete"}})})?;
                    // History is isolated from current terminal buffers. Restore the
                    // pre-gate snapshot before applying buffered live chunks once.
                    let terminals = self.connection.protocol.0.terminals.lock().unwrap();
                    if let Some(terminals) = terminals.get(&session) {
                        for terminal in terminals.values() {
                            self.connection.raw.send_notification(UntypedMessage {method:"session/update".into(),params:json!({"sessionId":session,"update":{"sessionUpdate":"terminal_update","terminalId":terminal["terminalId"],"_meta":null}})})?;
                            self.connection.raw.send_notification(UntypedMessage {
                                method: "session/update".into(),
                                params: json!({"sessionId":session,"update":terminal}),
                            })?;
                        }
                    }
                }
            }
            for message in replay.pending {
                self.connection.record_terminal(&message);
                self.connection.raw.send_notification(message)?;
            }
        }
        self.connection.protocol.0.replay_changed.notify_waiters();
        Ok(())
    }
}
impl Drop for Replay {
    fn drop(&mut self) {
        if !self.finished {
            let _ = self.flush(false);
        }
    }
}
