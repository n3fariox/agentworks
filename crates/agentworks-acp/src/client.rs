use crate::{Request, wire};
use agent_client_protocol::{Agent, ConnectionTo, Error, JsonRpcRequest, JsonRpcResponse};
use serde_json::{Value, json};
use std::{
    collections::HashMap,
    ops::Deref,
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering},
    },
};
use tokio::sync::watch;

#[derive(Clone, Default)]
pub struct ClientProtocol(Arc<Inner>);
#[derive(Default)]
struct Inner {
    v2: AtomicBool,
    prefer_v2: AtomicBool,
    legacy_async_tasks: AtomicBool,
    sessions: Mutex<HashMap<String, watch::Sender<Foreground>>>,
    entities: Mutex<crate::entities::Entities>,
}
#[derive(Clone, Default)]
struct Foreground {
    active: bool,
    completions: u64,
    result: Option<Result<Value, Error>>,
}
impl ClientProtocol {
    /// Preview opt-in is connection-scoped, and must be set before initialize.
    pub fn prefer_v2(&self, enabled: bool) {
        self.0.prefer_v2.store(enabled, Ordering::SeqCst);
    }
    pub fn is_v2(&self) -> bool {
        self.0.v2.load(Ordering::SeqCst)
    }
    fn foreground(&self, id: &str) -> watch::Receiver<Foreground> {
        self.0
            .sessions
            .lock()
            .unwrap()
            .entry(id.into())
            .or_insert_with(|| watch::channel(Foreground::default()).0)
            .subscribe()
    }
    /// Retain the wire event and add application views for standard v2 entities.
    pub fn updates(&self, mut params: Value) -> Vec<Value> {
        self.update(&mut params);
        if self.is_v2() {
            self.0.entities.lock().unwrap().project(params)
        } else {
            vec![params]
        }
    }
    /// Observe in dispatch order, before forwarding to application handlers.
    /// Repeated idle snapshots (including background changes) are not completions.
    pub fn update(&self, params: &mut Value) {
        if !self.is_v2() || !params["update"].is_object() {
            return;
        }
        let Some(id) = params["sessionId"].as_str() else {
            return;
        };
        let update = &params["update"];
        if update["sessionUpdate"] == "state_update" {
            let mut sessions = self.0.sessions.lock().unwrap();
            let sender = sessions
                .entry(id.into())
                .or_insert_with(|| watch::channel(Foreground::default()).0);
            sender.send_modify(|state| match update["state"].as_str() {
                Some("running" | "requires_action") => state.active = true,
                Some("idle") if state.active => {
                    state.active = false;
                    state.completions += 1;
                    state.result = Some(if update["stopReason"] == "error" {
                        Err(serde_json::from_value(update["error"].clone()).unwrap_or_else(|_| Error::internal_error().data("Agent failed after accepting the prompt")))
                    } else {
                        Ok(json!({"stopReason":update.get("stopReason").filter(|v|v.is_string()).cloned().unwrap_or(json!("end_turn"))}))
                    });
                }
                Some("idle") => state.active = false,
                _ => {},
            });
        }
        if let Some(kind) = params["update"]["sessionUpdate"]
            .as_str()
            .and_then(|v| v.strip_prefix("_agentworks/"))
            .filter(|v| v.starts_with("async_task_"))
            .map(str::to_owned)
        {
            params["update"]["sessionUpdate"] = json!(kind);
        }
        wire::config(&mut params["update"], false);
        params["update"]["acpProtocolVersion"] = json!(2);
    }
}

/// Client requests use the application's established types; protocol-dependent
/// serialization and completion are resolved at this connection boundary.
#[derive(Clone)]
pub struct ClientConnection {
    raw: ConnectionTo<Agent>,
    protocol: ClientProtocol,
}
impl Deref for ClientConnection {
    type Target = ConnectionTo<Agent>;
    fn deref(&self) -> &Self::Target {
        &self.raw
    }
}
impl ClientConnection {
    pub fn new(raw: ConnectionTo<Agent>, protocol: ClientProtocol) -> Self {
        Self { raw, protocol }
    }
    pub fn protocol(&self) -> &ClientProtocol {
        &self.protocol
    }
    pub fn send_request<R: JsonRpcRequest>(&self, request: R) -> Request<R::Response> {
        let this = self.clone();
        Request::new(async move {
            let mut message = request.to_untyped_message()?;
            let original = message.method.clone();
            if original == "initialize" {
                let v1 = message.clone();
                let preferred = this.protocol.0.prefer_v2.load(Ordering::SeqCst);
                if preferred {
                    message.params = wire::initialize_request(message.params);
                }
                let response = this.raw.send_request(message).block_task().await;
                // A rejected initialize leaves the connection uninitialized. Only
                // explicit version/parameter rejection permits the legacy retry.
                let mut response = match response {
                    Err(e) if preferred && matches!(i32::from(e.code), -32602 | -32022) => {
                        this.raw.send_request(v1.clone()).block_task().await?
                    }
                    other => other?,
                };
                match response["protocolVersion"].as_u64() {
                    Some(2) if preferred => {
                        this.protocol.0.v2.store(true, Ordering::SeqCst);
                        this.protocol.0.legacy_async_tasks.store(
                            response["_meta"]["agentworks"]["asyncTasks"] == 1,
                            Ordering::SeqCst,
                        );
                        response = wire::initialize_response(response);
                    }
                    Some(1) => {
                        // Continue using the capabilities the legacy peer actually
                        // saw. Re-initializing with different capabilities would
                        // violate its established connection contract.
                    }
                    _ => {
                        return Err(Error::invalid_params()
                            .data("Adapter selected an unsupported ACP version"));
                    }
                }
                return R::Response::from_value(&original, response);
            }
            if !this.protocol.is_v2() {
                let value = this.raw.send_request(message).block_task().await?;
                return R::Response::from_value(&original, value);
            }
            if original == "_session/async_task/stop" {
                let owner = message.params["sessionId"]
                    .as_str()
                    .ok_or_else(Error::invalid_params)?;
                let id = message.params["asyncTaskId"]
                    .as_str()
                    .ok_or_else(Error::invalid_params)?;
                let target = this.protocol.0.entities.lock().unwrap().cancel(owner, id);
                let Some((method, params)) = target else {
                    if this.protocol.0.legacy_async_tasks.load(Ordering::SeqCst) {
                        let response = this.raw.send_request(message).block_task().await?;
                        return R::Response::from_value(&original, response);
                    }
                    return R::Response::from_value(&original, json!({"stopped":false}));
                };
                this.raw
                    .send_request(agent_client_protocol::UntypedMessage {
                        method: method.into(),
                        params,
                    })
                    .block_task()
                    .await?;
                return R::Response::from_value(&original, json!({"stopped":true}));
            }
            match original.as_str() {
                "session/load" => {
                    message.method = "session/resume".into();
                    message.params["replayFrom"] = json!({"type":"start"});
                    if let Some(owner) = message.params["sessionId"].as_str() {
                        this.protocol.0.entities.lock().unwrap().begin_replay(owner);
                    }
                }
                "authenticate" => message.method = "auth/login".into(),
                "session/set_mode" => {
                    message.method = "session/set_config_option".into();
                    message.params["configId"] = json!("mode");
                    message.params["value"] = message.params["modeId"].clone();
                    message.params.as_object_mut().unwrap().remove("modeId");
                    message.params["type"] = json!("id");
                }
                "session/set_config_option" if message.params["type"].is_null() => {
                    message.params["type"] = json!(if message.params["value"].is_boolean() {
                        "boolean"
                    } else {
                        "id"
                    });
                }
                _ => {}
            }
            if original == "session/prompt" {
                let id = message.params["sessionId"]
                    .as_str()
                    .ok_or_else(Error::invalid_params)?;
                let mut state = this.protocol.foreground(id);
                let completed = state.borrow().completions;
                message.params["idempotencyKey"] = json!(uuid::Uuid::new_v4().to_string());
                let accepted = this.raw.send_request(message).block_task().await?;
                if !accepted["messageId"].is_string() {
                    return Err(Error::invalid_params()
                        .data("ACP v2 prompt acknowledgment has no messageId"));
                }
                // State may have advanced before the acknowledgment arrived.
                loop {
                    let snapshot = state.borrow_and_update().clone();
                    if snapshot.completions > completed {
                        let value = snapshot
                            .result
                            .unwrap_or_else(|| Err(Error::internal_error()))?;
                        return R::Response::from_value(&original, value);
                    }
                    tokio::select! {
                        changed = state.changed() => changed.map_err(|_|Error::internal_error())?,
                        _ = this.raw.incoming_closed() => return Err(Error::internal_error().data("Agent disconnected before foreground work completed; prompt was not retried")),
                    }
                }
            }
            let mut value = this.raw.send_request(message).block_task().await?;
            wire::config(&mut value, false);
            R::Response::from_value(&original, value)
        })
    }
}
