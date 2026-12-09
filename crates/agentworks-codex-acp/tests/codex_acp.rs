//! Exercise the bridge through the same typed ACP SDK the application uses.
use agent_client_protocol::schema::v1::{
    CancelNotification, CloseSessionRequest, ContentBlock, CreateElicitationRequest,
    CreateElicitationResponse, DeleteSessionRequest, ForkSessionRequest, InitializeRequest,
    LoadSessionRequest, NewSessionRequest, PromptRequest, RequestPermissionOutcome,
    RequestPermissionRequest, RequestPermissionResponse, ResumeSessionRequest,
    SelectedPermissionOutcome, SessionConfigOptionValue, SessionNotification,
    SetSessionConfigOptionRequest, StopReason, SystemPrompt,
};
use agent_client_protocol::{AcpAgent, AcpAgentConfig, Agent, Client, ConnectionTo};
use serde_json::json;
use std::{
    path::PathBuf,
    sync::{Arc, Mutex},
    time::Duration,
};

#[tokio::test]
async fn native_bridge_works_with_typed_acp_client() {
    let root = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../..");
    let updates = Arc::new(Mutex::new(Vec::new()));
    let received = updates.clone();
    let config = AcpAgentConfig::new(env!("CARGO_BIN_EXE_agentworks-codex-acp")).env(
        "CODEX_PATH",
        root.join("tests/codex-acp.test.py").to_string_lossy(),
    );
    tokio::time::timeout(
        Duration::from_secs(10),
        Client
            .builder()
            .on_receive_notification(
                async move |p: SessionNotification, _cx| {
                    received.lock().unwrap().push(serde_json::to_value(p)?);
                    Ok(())
                },
                agent_client_protocol::on_receive_notification!(),
            )
            .on_receive_request(
                async |p: RequestPermissionRequest, responder, _cx| {
                    responder.respond(RequestPermissionResponse::new(
                        RequestPermissionOutcome::Selected(SelectedPermissionOutcome::new(
                            p.options[0].option_id.clone(),
                        )),
                    ))
                },
                agent_client_protocol::on_receive_request!(),
            )
            .on_receive_request(
                async |_: CreateElicitationRequest, responder, _cx| {
                    responder.respond(serde_json::from_value::<CreateElicitationResponse>(
                        json!({"action":"accept","content":{"color":"Blue"}}),
                    )?)
                },
                agent_client_protocol::on_receive_request!(),
            )
            .connect_with(
                AcpAgent::new(config),
                move |cx: ConnectionTo<Agent>| async move {
                    let init: InitializeRequest=serde_json::from_value(json!({"protocolVersion":1,"clientCapabilities":{"subagents":{},"session":{"configOptions":{"boolean":{}}},"elicitation":{"form":{}}}}))?;
                    let initialized=cx.send_request(init).block_task().await?;
                    assert!(serde_json::to_value(initialized)?["agentCapabilities"]["sessionCapabilities"]["close"].is_object());
                    let prompt = SystemPrompt::new(vec![ContentBlock::from("Role and shared context.")]);
                    let session = cx
                        .send_request(NewSessionRequest::new(root.clone()).system_prompt(prompt.clone()))
                        .block_task()
                        .await?;
                    assert!(!session.config_options.as_ref().unwrap().is_empty());
                    let configured=cx.send_request(SetSessionConfigOptionRequest::new(session.session_id.clone(),"fast-mode",SessionConfigOptionValue::boolean(true))).block_task().await?;
                    assert!(serde_json::to_value(configured)?["configOptions"].as_array().unwrap().iter().any(|o|o["id"]=="fast-mode" && o["currentValue"]==true));
                    for text in ["early", "normal", "approval", "question", "subagents", "/status", "/skills", "$check", "/check", "/compact", "/review"] {
                        let response = cx
                            .send_request(PromptRequest::new(
                                session.session_id.clone(),
                                vec![ContentBlock::from(text)],
                            ))
                            .block_task()
                            .await?;
                        assert_eq!(response.stop_reason, StopReason::EndTurn);
                    }
                    // A cancellation while idle must not poison the next turn.
                    cx.send_notification(CancelNotification::new(session.session_id.clone()))?;
                    let response = cx
                        .send_request(PromptRequest::new(
                            session.session_id.clone(),
                            vec![ContentBlock::from("normal")],
                        ))
                        .block_task()
                        .await?;
                    assert_eq!(response.stop_reason, StopReason::EndTurn);
                    cx.send_request(CloseSessionRequest::new(session.session_id.clone())).block_task().await?;
                    cx.send_request(LoadSessionRequest::new(session.session_id.clone(),root.clone()).system_prompt(prompt.clone())).block_task().await?;
                    cx.send_request(CloseSessionRequest::new(session.session_id.clone())).block_task().await?;
                    cx.send_request(ResumeSessionRequest::new(session.session_id.clone(),root.clone()).system_prompt(prompt.clone())).block_task().await?;
                    let fork=cx.send_request(ForkSessionRequest::new(session.session_id.clone(),root).system_prompt(prompt)).block_task().await?;
                    assert_ne!(fork.session_id,session.session_id);
                    cx.send_request(DeleteSessionRequest::new(fork.session_id)).block_task().await?;
                    cx.send_request(DeleteSessionRequest::new(session.session_id)).block_task().await?;
                    Ok(())
                },
            ),
    )
    .await
    .expect("bridge timed out")
    .unwrap();
    let updates = updates.lock().unwrap();
    assert!(updates.iter().any(|p| p["sessionId"] == "child-a"
        && p["update"]["sessionUpdate"] == "subagent_update"
        && p["update"]["sessionId"] == "child-b"));
    assert!(updates.iter().any(|p| p["sessionId"] == "child-a"
        && p["update"]["sessionUpdate"] == "subagent_update"
        && p["update"]["sessionId"] == "child-b"
        && p["update"]["state"]["stopReason"] == "end_turn"));
}

/// A v2 SDK peer, independent of our compatibility client, validates the wire.
#[tokio::test]
async fn native_bridge_accepts_v2_sdk_clients() {
    use agent_client_protocol::schema::{ProtocolVersion, v2};
    let root = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../..");
    let config = AcpAgentConfig::new(env!("CARGO_BIN_EXE_agentworks-codex-acp"))
        .env(
            "CODEX_PATH",
            root.join("tests/codex-acp.test.py").to_string_lossy(),
        )
        .env("CODEX_API_KEY", "test-key");
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
    let updates = Arc::new(Mutex::new(Vec::new()));
    let recorded = updates.clone();
    let hold_permission = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let permission_seen = Arc::new(tokio::sync::Notify::new());
    let release_permission = Arc::new(tokio::sync::Notify::new());
    let hold = hold_permission.clone();
    let seen_notify = permission_seen.clone();
    let release_notify = release_permission.clone();
    tokio::time::timeout(
        Duration::from_secs(10),
        Client
            .v2()
            .on_receive_notification(
                async move |n: v2::UpdateSessionNotification, _cx| {
                    if let v2::SessionUpdate::Other(ref unknown) = n.update
                        && unknown.session_update != "replay_complete"
                    {
                        panic!("Adapter emitted an unknown update: {unknown:?}");
                    }
                    recorded
                        .lock()
                        .unwrap()
                        .push((n.session_id.to_string(), serde_json::to_value(&n.update)?));
                    tx.send((n.session_id.to_string(), n.update)).unwrap();
                    Ok(())
                },
                agent_client_protocol::on_receive_notification!(),
            )
            .on_receive_request(
                async move |p: v2::RequestPermissionRequest, responder, _cx| {
                    let response =
                        v2::RequestPermissionResponse::new(v2::RequestPermissionOutcome::Selected(
                            v2::SelectedPermissionOutcome::new(p.options[0].option_id.clone()),
                        ));
                    if hold.load(std::sync::atomic::Ordering::SeqCst) {
                        let seen_notify = seen_notify.clone();
                        let release_notify = release_notify.clone();
                        tokio::spawn(async move {
                            seen_notify.notify_one();
                            release_notify.notified().await;
                            let _ = responder.respond(response);
                        });
                        return Ok(());
                    }
                    responder.respond(response)
                },
                agent_client_protocol::on_receive_request!(),
            )
            .on_receive_request(
                async |_: v2::CreateElicitationRequest, responder, _cx| {
                    responder.respond(serde_json::from_value::<v2::CreateElicitationResponse>(
                        json!({"action":"accept","content":{"color":"Blue"}}),
                    )?)
                },
                agent_client_protocol::on_receive_request!(),
            )
            .connect_with(
                AcpAgent::new(config),
                move |cx: agent_client_protocol::V2ConnectionTo<Agent>| async move {
                    let init = cx
                        .send_request(v2::InitializeRequest::new(
                            ProtocolVersion::V2,
                            v2::Implementation::new("test", "1"),
                        ))
                        .block_task()
                        .await?;
                    assert_eq!(init.protocol_version, ProtocolVersion::V2);
                    assert!(init.capabilities.session.is_some());
                    assert_eq!(init.auth_methods.len(), 1);
                    cx.send_request(v2::LoginAuthRequest::new("api-key"))
                        .block_task()
                        .await?;
                    let session = cx
                        .send_request(v2::NewSessionRequest::new(root.clone()))
                        .block_task()
                        .await?;
                    let id = session.session_id;
                    assert!(!session.config_options.is_empty());
                    let configured = cx
                        .send_request(v2::SetSessionConfigOptionRequest::new(
                            id.clone(),
                            "fast-mode",
                            v2::SessionConfigOptionValue::Boolean { value: true },
                        ))
                        .block_task()
                        .await?;
                    assert!(
                        serde_json::to_value(configured)?["configOptions"]
                            .as_array()
                            .unwrap()
                            .iter()
                            .any(|o| o["configId"] == "fast-mode" && o["currentValue"] == true)
                    );
                    for text in [
                        "early",
                        "normal",
                        "approval",
                        "question",
                        "subagents",
                        "/status",
                        "/compact",
                        "/review",
                    ] {
                        let accepted = cx
                            .send_request(v2::PromptRequest::new(
                                id.clone(),
                                vec![v2::ContentBlock::from(text)],
                            ))
                            .block_task()
                            .await?;
                        assert!(!accepted.message_id.to_string().is_empty());
                        loop {
                            let (sid, update) = rx.recv().await.unwrap();
                            if sid == id.to_string()
                                && matches!(
                                    update,
                                    v2::SessionUpdate::StateUpdate(v2::StateUpdate::Idle(_))
                                )
                            {
                                break;
                            }
                        }
                    }
                    cx.send_request(v2::CloseSessionRequest::new(id.clone()))
                        .block_task()
                        .await?;
                    let mut resume = v2::ResumeSessionRequest::new(id.clone(), root.clone());
                    resume.replay_from = Some(v2::ReplayFrom::Start(Default::default()));
                    cx.send_request(resume).block_task().await?;
                    let fork = cx
                        .send_request(v2::ForkSessionRequest::new(id.clone(), root))
                        .block_task()
                        .await?;
                    assert_ne!(fork.session_id, id);
                    hold_permission.store(true, std::sync::atomic::Ordering::SeqCst);
                    cx.send_request(v2::PromptRequest::new(
                        fork.session_id.clone(),
                        vec![v2::ContentBlock::from("wait")],
                    ))
                    .block_task()
                    .await?;
                    permission_seen.notified().await;
                    cx.send_request(v2::CloseSessionRequest::new(fork.session_id.clone()))
                        .block_task()
                        .await?;
                    release_permission.notify_waiters();
                    cx.send_request(v2::DeleteSessionRequest::new(fork.session_id))
                        .block_task()
                        .await?;
                    cx.send_request(v2::CloseSessionRequest::new(id))
                        .block_task()
                        .await?;
                    cx.send_request(v2::LogoutAuthRequest::new())
                        .block_task()
                        .await?;
                    Ok(())
                },
            ),
    )
    .await
    .expect("v2 bridge timed out")
    .unwrap();
    let updates = updates.lock().unwrap();
    assert!(updates.iter().any(|(sid, u)| {
        sid == "thread-1"
            && u["sessionUpdate"] == "agent_message_chunk"
            && !u["messageId"].as_str().unwrap_or("").is_empty()
    }));
    assert!(updates.iter().any(|(sid, u)| {
        sid == "thread-1"
            && u["sessionUpdate"] == "tool_call_content_chunk"
            && u["toolCallId"] == "tool-1"
    }));
    assert!(
        updates
            .iter()
            .any(|(sid, u)| sid == "thread-1" && u["sessionUpdate"] == "replay_complete")
    );
    assert!(updates.iter().any(|(sid, u)| {
        sid == "child-a" && u["sessionUpdate"] == "subagent_update" && u["sessionId"] == "child-b"
    }));
}
