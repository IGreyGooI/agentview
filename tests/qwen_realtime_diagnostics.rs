//! Real local WebSocket regression cases; no full-wire observer is enabled.
use agentview::{
    component::{
        execution::{
            ReactionPortFault, ReactionPortFaultCode as Code, ReactionPortFaultReason as Reason,
        },
        prelude::*,
    },
    provider::{
        qwen_realtime::{
            QwenRealtimeMediaEvents, QwenRealtimeProvider, QwenRealtimeVoiceApplication,
        },
        ModelSpec,
    },
};
use futures::{SinkExt, StreamExt};
use serde_json::{json, Value};
use std::{sync::Arc, time::Duration};
use tokio::net::{TcpListener, TcpStream};
use tokio_tungstenite::{
    accept_async,
    tungstenite::{
        protocol::{frame::coding::CloseCode, CloseFrame},
        Message,
    },
    WebSocketStream,
};
const MODEL: &str = "qwen-audio-3.1-realtime-plus";
const DEADLINE: Duration = Duration::from_secs(5);
#[derive(Clone, Copy, Debug)]
enum Failure {
    Close,
    PeerError,
    Json,
    StartupJson,
    WrongOwner,
    Mismatch(&'static str, &'static str),
}
async fn send(socket: &mut WebSocketStream<TcpStream>, event: Value) {
    socket
        .send(Message::Text(event.to_string().into()))
        .await
        .unwrap();
}
async fn receive(socket: &mut WebSocketStream<TcpStream>) -> Value {
    loop {
        match socket.next().await.unwrap().unwrap() {
            Message::Text(text) => return serde_json::from_str(&text).unwrap(),
            Message::Ping(p) => socket.send(Message::Pong(p)).await.unwrap(),
            other => panic!("unexpected {other:?}"),
        }
    }
}
async fn drain(events: &mut QwenRealtimeMediaEvents) -> ReactionPortFault {
    loop {
        if let Err(fault) = events.next_event().await {
            return fault;
        }
    }
}
async fn run_case(failure: Failure) -> (Vec<Arc<Value>>, ReactionPortFault) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let endpoint = format!("ws://{}/realtime", listener.local_addr().unwrap());
    let peer = tokio::spawn(async move {
        let (stream, _) = listener.accept().await.unwrap();
        let mut socket = accept_async(stream).await.unwrap();
        if matches!(failure, Failure::StartupJson) {
            socket.send(Message::Text("{invalid".into())).await.unwrap();
        } else {
            send(&mut socket,json!({"type":"session.created","session":{"id":"diagnostic-session","model":MODEL}})).await;
            let update = receive(&mut socket).await;
            assert_eq!(update["type"], "session.update");
            let mut session = update["session"].clone();
            session["id"] = json!("diagnostic-session");
            session["model"] = json!(MODEL);
            send(
                &mut socket,
                json!({"type":"session.updated","session":session}),
            )
            .await;
            send(&mut socket,json!({"type":"response.created","event_id":"created-event","response":{"id":"active-response","status":"in_progress","output":[]}})).await;
            match failure {
                Failure::Close=>socket.send(Message::Close(Some(CloseFrame{code:CloseCode::Away,reason:"provider maintenance".into()}))).await.unwrap(),
                Failure::PeerError=>send(&mut socket,json!({"type":"error","event_id":"peer-error-event","error":{"code":"invalid_api_key","type":"invalid_request_error"}})).await,
                Failure::Json=>socket.send(Message::Text("{invalid".into())).await.unwrap(),
                Failure::WrongOwner=>send(&mut socket,json!({"type":"response.audio.done","event_id":"wrong-owner-event","response_id":"wrong-response","item_id":"wrong-item","content_index":0})).await,
                Failure::Mismatch(streamed,final_text)=>{
                    for event in [
                        json!({"type":"response.output_item.added","response_id":"active-response","output_index":0,"item":{"type":"message","id":"active-item","status":"in_progress","role":"assistant","content":[]}}),
                        json!({"type":"response.content_part.added","response_id":"active-response","output_index":0,"content_index":0,"item_id":"active-item","part":{"type":"audio"}}),
                        json!({"type":"response.audio_transcript.delta","response_id":"active-response","output_index":0,"content_index":0,"item_id":"active-item","delta":streamed}),
                        json!({"type":"response.audio_transcript.done","event_id":"mismatched-final-event","response_id":"active-response","output_index":0,"content_index":0,"item_id":"active-item","transcript":final_text}),
                    ] {send(&mut socket,event).await;}
                }
                Failure::StartupJson=>unreachable!(),
            }
        }
        // No blocking close handshake: the client's existing failure path drops
        // this connection; one bounded read observes it without holding the test.
        let _ = tokio::time::timeout(Duration::from_secs(1), socket.next()).await;
    });
    let provider = QwenRealtimeProvider::new(
        &endpoint,
        "local-test-credential",
        ModelSpec::new(MODEL, 262144).unwrap(),
    )
    .unwrap();
    let (mut app, _input, mut media) =
        QwenRealtimeVoiceApplication::mount(|| view! {}, provider).unwrap();
    let mut raw = media.subscribe_server_events();
    assert!(
        tokio::time::timeout(DEADLINE, app.run())
            .await
            .unwrap()
            .is_err(),
        "existing failure behavior remains {failure:?}"
    );
    // Inspect before application.shutdown: a retained publisher must not hide
    // the typed root or leave subscribers blocked waiting for Closed.
    let (events, raw_fault) = tokio::time::timeout(DEADLINE, async {
        let mut events = Vec::new();
        loop {
            match raw.next_event().await {
                Ok(event) => events.push(event),
                Err(fault) => break (events, fault),
            }
        }
    })
    .await
    .unwrap();
    let typed_fault = tokio::time::timeout(DEADLINE, drain(&mut media))
        .await
        .unwrap();
    assert_eq!(typed_fault, raw_fault);
    app.shutdown().await.unwrap();
    peer.await.unwrap();
    (events, raw_fault)
}
#[tokio::test]
async fn peer_close_and_peer_error_keep_their_actual_mapping_without_wire_trace() {
    for failure in [Failure::Close, Failure::PeerError] {
        let (events, fault) = run_case(failure).await;
        let terminal = events
            .iter()
            .find(|e| e["type"] == "agentview.transport_terminated")
            .unwrap();
        let source = events
            .iter()
            .find(|e| e["type"] == "agentview.provider_error")
            .unwrap();
        assert_eq!(terminal["diagnostic_id"], source["diagnostic_id"]);
        assert_eq!(terminal["provider_session_id"], "diagnostic-session");
        assert_eq!(terminal["active_response_id"], "active-response");
        assert!(terminal["connection_id"].as_u64().is_some());
        assert_eq!(terminal["terminal"], true);
        match failure {
            Failure::Close => {
                assert_eq!(fault.reason(), Reason::StreamTransport);
                assert_eq!(source["cause"], "peer_close");
                assert_eq!(source["details"]["close_code"], 1001);
                assert_eq!(source["details"]["close_reason"], "provider maintenance");
            }
            Failure::PeerError => {
                assert_eq!(fault.reason(), Reason::Authentication);
                assert_eq!(source["cause"], "peer_error");
                assert_eq!(source["peer_error_code"], "invalid_api_key");
            }
            _ => unreachable!(),
        }
        assert_eq!(
            events
                .iter()
                .filter(|e| e["type"] == "agentview.transport_terminated")
                .count(),
            1
        );
    }
}
#[tokio::test]
async fn malformed_json_before_and_after_ready_keeps_source_and_original_fault() {
    for failure in [Failure::StartupJson, Failure::Json] {
        let (events, fault) = run_case(failure).await;
        assert_eq!(fault.code(), Code::Protocol);
        assert_eq!(fault.reason(), Reason::ResponseProtocol);
        let source = events
            .iter()
            .find(|e| e["type"] == "agentview.provider_error")
            .unwrap();
        assert_eq!(source["cause"], "json_decode");
        assert!(source["source_event_id"].is_null());
        if matches!(failure, Failure::Json) {
            assert_eq!(source["active_response_id"], "active-response");
            assert_eq!(source["provider_session_id"], "diagnostic-session");
        }
    }
}
#[tokio::test]
async fn local_checks_keep_active_owner_separate_and_identify_the_exact_transcript_comparison() {
    for failure in [
        Failure::WrongOwner,
        Failure::Mismatch("武被发配孟州", "武松被发配孟州"),
        Failure::Mismatch("逐步恢复中", "逐步恢复中。"),
    ] {
        let (events, fault) = run_case(failure).await;
        assert_eq!(fault.code(), Code::Protocol);
        let source = events
            .iter()
            .find(|e| e["type"] == "agentview.provider_error")
            .unwrap();
        assert_eq!(source["cause"], "local_protocol");
        assert_eq!(source["active_response_id"], "active-response");
        match failure {
            Failure::WrongOwner => {
                assert_eq!(source["source_response_id"], "wrong-response");
                assert_eq!(source["source_item_id"], "wrong-item");
            }
            Failure::Mismatch(_, _) => {
                assert_eq!(source["check"], "output_value_mismatch");
                assert_eq!(source["source_event_id"], "mismatched-final-event");
                assert_eq!(source["details"]["delta_differs"], true);
                assert!(source["source_line"].as_u64().is_some());
            }
            _ => unreachable!(),
        }
    }
}
