use super::*;
use agent_client_protocol::{
    Agent, Client, ConnectionTo, UntypedMessage,
    schema::{ProtocolVersion, v1},
};
use serde_json::{Value, json};
use std::sync::{Arc, Mutex};
use std::time::Duration;

fn message(method: &str, params: Value) -> UntypedMessage {
    UntypedMessage {
        method: method.into(),
        params,
    }
}

#[test]
fn config_and_permission_round_trip() {
    let original = json!({"configOptions":[{"id":"model","name":"Model","type":"select","currentValue":"a","options":[{"group":"g","name":"Group","options":[{"value":"a","name":"A"}]}]}]});
    let mut converted = original.clone();
    wire::config(&mut converted, true);
    let _: agent_client_protocol::schema::v2::SetSessionConfigOptionResponse =
        serde_json::from_value(converted.clone()).unwrap();
    assert_eq!(converted["configOptions"][0]["configId"], "model");
    wire::config(&mut converted, false);
    assert_eq!(converted, original);
    let permission = json!({"sessionId":"s","toolCall":{"toolCallId":"t","title":"Run tests","rawInput":{"command":"bazel test"}},"options":[{"optionId":"yes","name":"Allow","kind":"allow_once"}]});
    let converted = wire::permission(permission, true);
    let _: agent_client_protocol::schema::v2::RequestPermissionRequest =
        serde_json::from_value(converted.clone()).unwrap();
    assert_eq!(converted["subject"]["type"], "tool_call");
    assert_eq!(
        wire::permission(converted, false)["toolCall"]["rawInput"]["command"],
        "bazel test"
    );
    let init_v2 = json!({
        "protocolVersion": 2,
        "info": {"name": "codex", "version": "1"},
        "capabilities": {"session": {"systemPrompt": {}, "fork": {}}},
        "authMethods": [{"type": "agent", "methodId": "api-key", "name": "API key"}]
    });
    let init_v1: v1::InitializeResponse =
        serde_json::from_value(wire::initialize_response(init_v2)).unwrap();
    assert_eq!(init_v1.auth_methods[0].id().0.as_ref(), "api-key");
}

#[test]
fn native_updates_use_known_v2_variants() {
    use agent_client_protocol::schema::v2::SessionUpdate;
    for update in [
        json!({"sessionUpdate":"plan","entries":[{"content":"Test","priority":"medium","status":"pending"}]}),
        json!({"sessionUpdate":"tool_call","toolCallId":"t","title":"Tests","status":"pending"}),
        json!({"sessionUpdate":"available_commands_update","availableCommands":[{"name":"review","description":"Review","input":{"hint":"PR"}}]}),
    ] {
        let converted = wire::agent_update(update).unwrap();
        let parsed: SessionUpdate = serde_json::from_value(converted).unwrap();
        assert!(!matches!(parsed, SessionUpdate::Other(_)));
    }
}

#[tokio::test]
async fn acceptance_waits_for_idle_and_repeated_idle_is_not_completion() {
    let protocol = ClientProtocol::default();
    protocol.prefer_v2(true);
    let incoming = protocol.clone();
    let gate = Arc::new(tokio::sync::Notify::new());
    let release = gate.clone();
    let seen = Arc::new(Mutex::new(Vec::new()));
    let wire = seen.clone();
    let agent = Agent.builder().without_acp_version_guard().on_receive_request(async move |request: UntypedMessage, responder, cx| {
        wire.lock().unwrap().push(request.clone());
        match request.method.as_str() {
            "initialize" => responder.respond(json!({"protocolVersion":2,"info":{"name":"fixture","version":"1"},"capabilities":{"session":{}}})),
            "session/prompt" => {
                cx.send_notification(message("session/update",json!({"sessionId":"s","update":{"sessionUpdate":"state_update","state":"idle","stopReason":"end_turn"}})))?;
                cx.send_notification(message("session/update",json!({"sessionId":"s","update":{"sessionUpdate":"state_update","state":"running"}})))?;
                responder.respond(json!({"messageId":"u1"}))?;
                let gate = release.clone();
                cx.clone().spawn(async move {
                    gate.notified().await;
                    cx.send_notification(message("session/update",json!({"sessionId":"s","update":{"sessionUpdate":"state_update","state":"idle","stopReason":"end_turn"}})))
                })
            }
            _ => responder.respond(json!({})),
        }
    }, agent_client_protocol::on_receive_request!());
    tokio::time::timeout(
        Duration::from_secs(3),
        Client
            .builder()
            .without_acp_version_guard()
            .on_receive_notification(
                async move |mut n: UntypedMessage, _cx| {
                    incoming.update(&mut n.params);
                    Ok(())
                },
                agent_client_protocol::on_receive_notification!(),
            )
            .connect_with(agent, move |raw: ConnectionTo<Agent>| async move {
                let cx = ClientConnection::new(raw, protocol);
                let init = cx
                    .send_request(v1::InitializeRequest::new(ProtocolVersion::V1))
                    .block_task()
                    .await?;
                assert_eq!(init.protocol_version, ProtocolVersion::V2);
                let request = cx
                    .send_request(v1::PromptRequest::new(
                        "s",
                        vec![v1::ContentBlock::from("hello")],
                    ))
                    .block_task();
                tokio::pin!(request);
                assert!(
                    tokio::time::timeout(Duration::from_millis(30), &mut request)
                        .await
                        .is_err()
                );
                gate.notify_one();
                assert_eq!(request.await?.stop_reason, v1::StopReason::EndTurn);
                Ok(())
            }),
    )
    .await
    .unwrap()
    .unwrap();
    let messages = seen.lock().unwrap();
    assert_eq!(messages[0].params["protocolVersion"], 2);
    assert!(messages[0].params["info"].is_object());
    assert!(messages[1].params["idempotencyKey"].is_string());
}

#[tokio::test]
async fn completion_before_acknowledgment_is_not_lost() {
    let protocol = ClientProtocol::default();
    protocol.prefer_v2(true);
    let incoming = protocol.clone();
    let agent = Agent.builder().without_acp_version_guard().on_receive_request(async move |request: UntypedMessage, responder, cx| {
        if request.method == "initialize" {return responder.respond(json!({"protocolVersion":2,"info":{"name":"fixture","version":"1"},"capabilities":{"session":{}}}));}
        for state in ["running", "idle"] {
            cx.send_notification(message("session/update", json!({"sessionId":"s","update":{"sessionUpdate":"state_update","state":state,"stopReason":"cancelled"}})))?;
        }
        responder.respond(json!({"messageId":"u1"}))
    },agent_client_protocol::on_receive_request!());
    tokio::time::timeout(
        Duration::from_secs(3),
        Client
            .builder()
            .without_acp_version_guard()
            .on_receive_notification(
                async move |mut n: UntypedMessage, _cx| {
                    incoming.update(&mut n.params);
                    Ok(())
                },
                agent_client_protocol::on_receive_notification!(),
            )
            .connect_with(agent, move |raw: ConnectionTo<Agent>| async move {
                let cx = ClientConnection::new(raw, protocol);
                cx.send_request(v1::InitializeRequest::new(ProtocolVersion::V1))
                    .block_task()
                    .await?;
                let result = cx
                    .send_request(v1::PromptRequest::new(
                        "s",
                        vec![v1::ContentBlock::from("hello")],
                    ))
                    .block_task()
                    .await?;
                assert_eq!(result.stop_reason, v1::StopReason::Cancelled);
                Ok(())
            }),
    )
    .await
    .unwrap()
    .unwrap();
}

#[tokio::test]
async fn v2_preference_can_negotiate_a_v1_agent() {
    let protocol = ClientProtocol::default();
    protocol.prefer_v2(true);
    let agent = Agent.builder().on_receive_request(
        async |r: UntypedMessage, responder, _cx| {
            responder.respond(if r.method == "initialize" {
                json!({"protocolVersion":1,"agentCapabilities":{},"authMethods":[]})
            } else {
                json!({"stopReason":"end_turn"})
            })
        },
        agent_client_protocol::on_receive_request!(),
    );
    tokio::time::timeout(
        Duration::from_secs(3),
        Client.builder().without_acp_version_guard().connect_with(
            agent,
            move |raw: ConnectionTo<Agent>| async move {
                let cx = ClientConnection::new(raw, protocol);
                let init = cx
                    .send_request(v1::InitializeRequest::new(ProtocolVersion::V1))
                    .block_task()
                    .await?;
                assert_eq!(init.protocol_version, ProtocolVersion::V1);
                assert!(!cx.protocol().is_v2());
                let result = cx
                    .send_request(v1::PromptRequest::new(
                        "s",
                        vec![v1::ContentBlock::from("hello")],
                    ))
                    .block_task()
                    .await?;
                assert_eq!(result.stop_reason, v1::StopReason::EndTurn);
                Ok(())
            },
        ),
    )
    .await
    .unwrap()
    .unwrap();
}

#[tokio::test]
async fn replay_gates_live_updates_until_the_marker() {
    let protocol = AgentProtocol::default();
    let seen = Arc::new(Mutex::new(Vec::new()));
    let incoming = seen.clone();
    let agent=Agent.builder().without_acp_version_guard().on_receive_request(async move |_r:UntypedMessage,responder,raw| {
        protocol.negotiate(&json!({"protocolVersion":2,"info":{"name":"fixture","version":"1"}}))?;
        let cx=AgentConnection::new(raw,protocol.clone());
        let gate=cx.replay("s")?;
        cx.send_notification(message("session/update",json!({"sessionId":"s","update":{"sessionUpdate":"agent_message_chunk","messageId":"m","content":{"type":"text","text":"live"}}})))?;
        gate.send_notification(message("session/update",json!({"sessionId":"s","update":{"sessionUpdate":"agent_message_chunk","messageId":"m","content":{"type":"text","text":"history"}}})))?;
        gate.finish()?;
        responder.respond(json!({}))
    },agent_client_protocol::on_receive_request!());
    Client
        .builder()
        .without_acp_version_guard()
        .on_receive_notification(
            async move |n: UntypedMessage, _cx| {
                incoming.lock().unwrap().push(n.params["update"].clone());
                Ok(())
            },
            agent_client_protocol::on_receive_notification!(),
        )
        .connect_with(agent, |cx: ConnectionTo<Agent>| async move {
            cx.send_request(message("_test/replay", json!({})))
                .block_task()
                .await?;
            Ok(())
        })
        .await
        .unwrap();
    let seen = seen.lock().unwrap();
    assert_eq!(seen[0]["content"]["text"], "history");
    assert_eq!(seen[1]["sessionUpdate"], "replay_complete");
    assert_eq!(seen[2]["content"]["text"], "live");
}

#[test]
fn native_terminal_events_use_standard_v2_base64_and_live_snapshots() {
    use base64::{Engine, engine::general_purpose::STANDARD};
    let updates = wire::terminal_updates(
        &json!({"sessionUpdate":"tool_call_update","toolCallId":"t","rawInput":{"command":"echo hi"},"_meta":{"terminal_info":{"terminal_id":"t"},"terminal_output_delta":{"terminal_id":"t","data":"hi 🚀"},"terminal_exit":{"terminal_id":"t","exit_code":0}}}),
    );
    assert_eq!(updates.len(), 3);
    let mut stored = json!({"sessionUpdate":"terminal_update","terminalId":"t"});
    for update in updates {
        // The independent typed schema checks standard terminal update/chunk shapes.
        serde_json::from_value::<agent_client_protocol::schema::v2::SessionUpdate>(update.clone())
            .unwrap();
        wire::terminal_snapshot(&mut stored, &update);
    }
    assert_eq!(
        STANDARD
            .decode(stored["output"]["data"].as_str().unwrap())
            .unwrap(),
        "hi 🚀".as_bytes()
    );
    assert_eq!(stored["exitStatus"]["exitCode"], 0);
    assert_eq!(stored["command"], "echo hi");
    assert!(stored["capabilities"].is_null());
}

#[tokio::test]
async fn replay_restores_live_terminals_before_flushing_buffered_chunks_once() {
    use base64::{Engine, engine::general_purpose::STANDARD};
    let protocol = AgentProtocol::default();
    let seen = Arc::new(Mutex::new(Vec::new()));
    let incoming = seen.clone();
    let agent=Agent.builder().without_acp_version_guard().on_receive_request(async move |_r:UntypedMessage,responder,raw| {
        protocol.negotiate(&json!({"protocolVersion":2,"info":{"name":"fixture","version":"1"}}))?;
        let cx=AgentConnection::new(raw,protocol.clone());
        let notify = |data: Value| message("session/update",json!({"sessionId":"s","update":data}));
        cx.send_notification(notify(json!({"sessionUpdate":"terminal_update","terminalId":"t","output":{"data":STANDARD.encode("live")},"capabilities":{"cancel":{}}})))?;
        let gate=cx.replay("s")?;
        cx.send_notification(notify(json!({"sessionUpdate":"terminal_output_chunk","terminalId":"t","data":STANDARD.encode("!")})))?;
        gate.send_notification(notify(json!({"sessionUpdate":"terminal_update","terminalId":"t","output":{"data":STANDARD.encode("old")},"exitStatus":{"exitCode":0}})))?;
        gate.finish()?;
        responder.respond(json!({}))
    },agent_client_protocol::on_receive_request!());
    Client
        .builder()
        .without_acp_version_guard()
        .on_receive_notification(
            async move |n: UntypedMessage, _cx| {
                incoming.lock().unwrap().push(n.params["update"].clone());
                Ok(())
            },
            agent_client_protocol::on_receive_notification!(),
        )
        .connect_with(agent, |cx: ConnectionTo<Agent>| async move {
            cx.send_request(message("_test/replay", json!({})))
                .block_task()
                .await?;
            Ok(())
        })
        .await
        .unwrap();
    let seen = seen.lock().unwrap();
    assert_eq!(seen[2]["sessionUpdate"], "replay_complete");
    assert_eq!(
        STANDARD
            .decode(seen[4]["output"]["data"].as_str().unwrap())
            .unwrap(),
        b"live"
    );
    assert_eq!(seen[4]["capabilities"], json!({"cancel":{}}));
    assert!(seen[4]["exitStatus"].is_null());
    assert_eq!(seen[5]["sessionUpdate"], "terminal_output_chunk");
    assert_eq!(seen.len(), 6);
}
