use std::{
    convert::Infallible,
    sync::{Arc, Mutex},
    time::Duration,
};

use agentview::{
    component::{
        execution::{FrameRevision, ReactionOutcome},
        prelude::*,
    },
    llm_call::TextTurnEvent,
    provider::{
        qwen_realtime::{
            QwenRealtimeAudioEvent, QwenRealtimeProvider, QwenRealtimeResponseStatus,
            QwenRealtimeServerEvents, QwenRealtimeVoiceApplication, QwenRealtimeVoiceprintAudioUrl,
        },
        ModelSpec,
    },
};
use base64::{engine::general_purpose::STANDARD, Engine as _};
use futures::{SinkExt, StreamExt};
use serde_json::{json, Value};
use tokio::{
    net::{TcpListener, TcpStream},
    sync::{oneshot, Notify},
};
use tokio_tungstenite::{
    accept_hdr_async,
    tungstenite::{
        handshake::server::{Request, Response},
        Message,
    },
    WebSocketStream,
};

const MODEL: &str = "qwen-audio-3.1-realtime-plus";
const CREDENTIAL: &str = "local-voice-test-credential";
const SESSION: &str = "sess_autonomous_voice";
const DEADLINE: Duration = Duration::from_secs(10);

fn text_voice_provider(endpoint: &str) -> QwenRealtimeProvider {
    QwenRealtimeProvider::new(
        endpoint,
        CREDENTIAL,
        ModelSpec::new(MODEL, 262_144).unwrap(),
    )
    .unwrap()
}

async fn receive_user_text(socket: &mut WebSocketStream<TcpStream>) -> Value {
    loop {
        let event = receive(socket).await;
        match event["type"].as_str().unwrap() {
            "session.update" => acknowledge_update(socket, &event).await,
            "conversation.item.delete" => {
                send(
                    socket,
                    json!({"type":"conversation.item.deleted", "item_id":event["item_id"]}),
                )
                .await;
            }
            "conversation.item.create" if event["item"]["role"] == "user" => return event,
            "conversation.item.create" => acknowledge_item(socket, &event).await,
            other => panic!("unexpected text handoff {other}"),
        }
    }
}

#[tokio::test]
async fn formal_text_reuses_voice_socket_and_keeps_equal_inputs_and_exact_content() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let endpoint = format!("ws://{}/api-ws/v1/realtime", listener.local_addr().unwrap());
    let (initialized, ready) = oneshot::channel();
    let source = "  用户原文\n<标签> & \"引号\" 😀  ";
    let server = tokio::spawn(async move {
        let mut socket = accept_session(&listener).await;
        let update = receive(&mut socket).await;
        acknowledge_update(&mut socket, &update).await;
        initialized.send(()).unwrap();
        let mut ids = Vec::new();
        for round in 0..2 {
            let event = receive_user_text(&mut socket).await;
            assert_eq!(
                event["item"]["content"],
                json!([{"type":"input_text", "text":source}])
            );
            ids.push(event["item"]["id"].clone());
            assert!(
                tokio::time::timeout(Duration::from_millis(20), socket.next())
                    .await
                    .is_err()
            );
            acknowledge_item(&mut socket, &event).await;
            assert_eq!(receive(&mut socket).await["type"], "response.create");
            send_audio_reply(
                &mut socket,
                &format!("typed_{round}"),
                &format!("answer_{round}"),
                "收到原文。",
                &[1, 0],
                None,
            )
            .await;
        }
        assert_ne!(ids[0], ids[1]);
        await_session_close(&mut socket).await;
    });
    let (mut application, input, _events) =
        QwenRealtimeVoiceApplication::mount(|| view! {}, text_voice_provider(&endpoint)).unwrap();
    let operation = async {
        ready.await.unwrap();
        for round in 0..2 {
            let correlation = format!("input-{round}");
            let turn = input
                .submit_text_with_correlation(correlation.clone(), source)
                .await
                .unwrap();
            assert_eq!(turn.response_id, format!("typed_{round}"));
            let result = turn.completed().await.unwrap();
            assert_eq!(result.status, QwenRealtimeResponseStatus::Completed);
            assert_eq!(result.text, "收到原文。");
            assert_eq!(
                input.text_correlation_for_response(&result.response_id),
                Some(correlation)
            );
        }
        input.finish().await.unwrap();
    };
    let (outcome, ()) = tokio::time::timeout(DEADLINE, async {
        tokio::join!(application.run(), operation)
    })
    .await
    .unwrap();
    assert_eq!(outcome.unwrap(), ReactionOutcome::Completed);
    application.shutdown().await.unwrap();
    server.await.unwrap();
}

#[tokio::test]
async fn formal_text_cancels_while_microphone_forwarding_and_its_queue_are_blocked() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let endpoint = format!("ws://{}/api-ws/v1/realtime", listener.local_addr().unwrap());
    let server =
        tokio::spawn(async move {
            let mut socket = accept_session(&listener).await;
            let update = receive(&mut socket).await;
            acknowledge_update(&mut socket, &update).await;
            send_input(&mut socket, "old_input").await;
            send(
                &mut socket,
                json!({"type":"response.created", "response":{
                    "id":"blocked_old", "status":"in_progress", "output":[],
                }}),
            )
            .await;
            // Smart Turn pauses microphone forwarding during interruption. That
            // pause must leave an independent way for formal text to cancel it.
            send(
                &mut socket,
                json!({"type":"input_audio_buffer.speech_started",
            "item_id":"pending_barge", "audio_start_ms":200}),
            )
            .await;
            assert_eq!(
                receive(&mut socket).await,
                json!({"type":"response.cancel"})
            );
            send(
                &mut socket,
                json!({"type":"response.done", "response":{
                    "id":"blocked_old", "status":"cancelled", "output":[],
                    "status_details":{"type":"cancelled", "reason":"client_cancelled"},
                }}),
            )
            .await;
            send(
                &mut socket,
                json!({"type":"input_audio_buffer.speech_stopped",
            "item_id":"pending_barge", "audio_end_ms":300, "reason":"turn_invalid"}),
            )
            .await;
            let user = receive_user_text(&mut socket).await;
            assert_eq!(user["item"]["content"][0]["text"], "打断后回答");
            acknowledge_item(&mut socket, &user).await;
            assert_eq!(receive(&mut socket).await["type"], "response.create");
            send(
                &mut socket,
                json!({"type":"response.created", "response":{
                    "id":"after_block", "status":"in_progress", "output":[],
                }}),
            )
            .await;
            send(&mut socket, json!({"type":"response.done", "response":{
            "id":"after_block", "status":"completed", "output":[{
                "id":"after_block_item", "type":"message", "status":"completed", "role":"assistant",
                "content":[{"type":"audio", "transcript":"已打断。"}],
            }],
        }})).await;
            loop {
                match socket.next().await.unwrap().unwrap() {
                    Message::Text(raw) => {
                        let event: Value = serde_json::from_str(raw.as_str()).unwrap();
                        match event["type"].as_str().unwrap() {
                            "session.update" => acknowledge_update(&mut socket, &event).await,
                            "input_audio_buffer.append" => {}
                            "conversation.item.delete" => send(
                                &mut socket,
                                json!({
                                    "type":"conversation.item.deleted", "item_id":event["item_id"],
                                }),
                            )
                            .await,
                            other => panic!("unexpected close command {other}"),
                        }
                    }
                    Message::Close(_) => {
                        let _ = socket.close(None).await;
                        break;
                    }
                    other => panic!("unexpected close frame {other:?}"),
                }
            }
        });
    let (mut application, input, events) =
        QwenRealtimeVoiceApplication::mount(|| view! {}, text_voice_provider(&endpoint)).unwrap();
    let mut raw = events.subscribe_server_events();
    let operation = async {
        loop {
            let event = raw.next_event().await.unwrap();
            if event["type"] == "input_audio_buffer.speech_started"
                && event["item_id"] == "pending_barge"
            {
                break;
            }
        }
        let (saturated, saturation) = oneshot::channel();
        let microphone = input.clone();
        let flood = tokio::spawn(async move {
            for _ in 0..41 {
                microphone.append_pcm16(&[1, 0]).await.unwrap();
            }
            saturated.send(()).unwrap();
            // The next append cannot enter the full Component/provider queues.
            microphone.append_pcm16(&[1, 0]).await.unwrap();
        });
        saturation.await.unwrap();
        let turn = input
            .submit_text_with_correlation("urgent", "打断后回答")
            .await
            .unwrap();
        let mut cancel_observed = false;
        while let Some(event) = raw.next_event().await.ok() {
            if event["type"] == "agentview.text_response_cancel_sent" {
                assert_eq!(event["response_id"], "blocked_old");
                cancel_observed = true;
                break;
            }
        }
        assert!(cancel_observed);
        flood.abort();
        let result = turn.completed().await.unwrap();
        assert_eq!(result.text, "已打断。");
        assert_eq!(result.response_id, "after_block");
        input.finish().await.unwrap();
    };
    let (outcome, ()) = tokio::time::timeout(DEADLINE, async {
        tokio::join!(application.run(), operation)
    })
    .await
    .unwrap();
    assert_eq!(outcome.unwrap(), ReactionOutcome::Completed);
    application.shutdown().await.unwrap();
    server.await.unwrap();
}

#[tokio::test]
async fn newer_text_cancels_a_prior_text_whose_response_identity_arrives_later() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let endpoint = format!("ws://{}/api-ws/v1/realtime", listener.local_addr().unwrap());
    let (initialized, ready) = oneshot::channel();
    let (first_sent, first_pending) = oneshot::channel();
    let server = tokio::spawn(async move {
        let mut socket = accept_session(&listener).await;
        let update = receive(&mut socket).await;
        acknowledge_update(&mut socket, &update).await;
        initialized.send(()).unwrap();
        let first = receive_user_text(&mut socket).await;
        acknowledge_item(&mut socket, &first).await;
        assert_eq!(receive(&mut socket).await["type"], "response.create");
        first_sent.send(()).unwrap();
        // The operation sends this marker after observing the socket owner's
        // local text-queue event, before this response has its identity.
        assert_eq!(receive_audio(&mut socket).await, vec![1, 0]);
        send(
            &mut socket,
            json!({"type":"response.created", "response":{
                "id":"delayed_first", "status":"in_progress", "output":[],
            }}),
        )
        .await;
        assert_eq!(
            receive(&mut socket).await,
            json!({"type":"response.cancel"})
        );
        assert!(
            tokio::time::timeout(Duration::from_millis(20), socket.next())
                .await
                .is_err()
        );
        send(
            &mut socket,
            json!({"type":"response.done", "response":{
                "id":"delayed_first", "status":"cancelled", "output":[],
            }}),
        )
        .await;
        let second = receive_user_text(&mut socket).await;
        assert_eq!(second["item"]["content"][0]["text"], "后来的文字");
        acknowledge_item(&mut socket, &second).await;
        assert_eq!(receive(&mut socket).await["type"], "response.create");
        send_audio_reply(
            &mut socket,
            "second_text",
            "second_item",
            "只回答后来的文字。",
            &[2, 0],
            None,
        )
        .await;
        await_session_close(&mut socket).await;
    });
    let (mut application, input, events) =
        QwenRealtimeVoiceApplication::mount(|| view! {}, text_voice_provider(&endpoint)).unwrap();
    let mut raw = events.subscribe_server_events();
    let operation = async {
        ready.await.unwrap();
        let first = async {
            let turn = input
                .submit_text_with_correlation("first", "先来的文字")
                .await
                .unwrap();
            let reply = turn.completed().await.unwrap();
            assert_eq!(reply.response_id, "delayed_first");
            assert_eq!(reply.status, QwenRealtimeResponseStatus::Cancelled);
        };
        let second = async {
            first_pending.await.unwrap();
            let submission = input.submit_text_with_correlation("second", "后来的文字");
            tokio::pin!(submission);
            assert!(futures::poll!(&mut submission).is_pending());
            loop {
                let event = raw.next_event().await.unwrap();
                if event["type"] == "agentview.text_input_queued"
                    && event["correlation"] == "second"
                {
                    break;
                }
            }
            input.append_pcm16(&[1, 0]).await.unwrap();
            let reply = submission.await.unwrap().completed().await.unwrap();
            assert_eq!(reply.response_id, "second_text");
            assert_eq!(reply.text, "只回答后来的文字。");
        };
        tokio::join!(first, second);
        input.finish().await.unwrap();
    };
    let (outcome, ()) = tokio::time::timeout(DEADLINE, async {
        tokio::join!(application.run(), operation)
    })
    .await
    .unwrap();
    assert_eq!(outcome.unwrap(), ReactionOutcome::Completed);
    application.shutdown().await.unwrap();
    server.await.unwrap();
}

#[tokio::test]
async fn speech_races_keep_the_acknowledged_text_without_borrowing_the_voice_response() {
    for race in 0..3 {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let endpoint = format!("ws://{}/api-ws/v1/realtime", listener.local_addr().unwrap());
        let (initialized, ready) = oneshot::channel();
        let server = tokio::spawn(async move {
            let mut socket = accept_session(&listener).await;
            let update = receive(&mut socket).await;
            acknowledge_update(&mut socket, &update).await;
            initialized.send(()).unwrap();
            let user = receive_user_text(&mut socket).await;
            let first_create = if race == 0 {
                send_input(&mut socket, "racing_input").await;
                acknowledge_item(&mut socket, &user).await;
                None
            } else {
                acknowledge_item(&mut socket, &user).await;
                let create = receive(&mut socket).await;
                assert_eq!(create["type"], "response.create");
                send_input(&mut socket, "racing_input").await;
                if race == 2 {
                    send(
                        &mut socket,
                        json!({"type":"error", "error":{
                            "type":"invalid_request_error", "code":"invalid_state",
                            "event_id":create["event_id"], "param":"response.create",
                        }}),
                    )
                    .await;
                }
                Some(create)
            };
            send_audio_reply(
                &mut socket,
                "racing_voice",
                "voice_item",
                "语音的答案。",
                &[1, 0],
                None,
            )
            .await;
            let second_create = loop {
                let event = receive(&mut socket).await;
                match event["type"].as_str().unwrap() {
                    "session.update" => acknowledge_update(&mut socket, &event).await,
                    "conversation.item.create" => {
                        assert_ne!(
                            event["item"]["role"], "user",
                            "ACKed user input must not be inserted again"
                        );
                        acknowledge_item(&mut socket, &event).await;
                    }
                    "conversation.item.delete" => {
                        send(
                            &mut socket,
                            json!({
                                "type":"conversation.item.deleted", "item_id":event["item_id"],
                            }),
                        )
                        .await
                    }
                    "response.create" => break event,
                    other => panic!("unexpected deferred text command {other}"),
                }
            };
            if let Some(first_create) = first_create {
                assert_ne!(first_create["event_id"], second_create["event_id"]);
                // A refusal of the retired create may arrive after the next
                // create. It cannot reject that newer generation or voice.
                send(
                    &mut socket,
                    json!({"type":"error", "error":{
                        "type":"invalid_request_error", "code":"invalid_state",
                        "event_id":first_create["event_id"], "param":"response.create",
                    }}),
                )
                .await;
            }
            send_audio_reply(
                &mut socket,
                "confirmed_text",
                "text_item",
                "文字的答案。",
                &[2, 0],
                None,
            )
            .await;
            await_session_close(&mut socket).await;
        });
        let (mut application, input, _events) =
            QwenRealtimeVoiceApplication::mount(|| view! {}, text_voice_provider(&endpoint))
                .unwrap();
        let operation = async {
            ready.await.unwrap();
            let turn = input
                .submit_text_with_correlation("text_owner", "正式文字")
                .await
                .unwrap();
            assert_eq!(turn.response_id, "confirmed_text");
            let result = turn.completed().await.unwrap();
            assert_eq!(result.text, "文字的答案。");
            assert_eq!(result.status, QwenRealtimeResponseStatus::Completed);
            assert_eq!(input.text_correlation_for_response("racing_voice"), None);
            assert_eq!(
                input.text_correlation_for_response("confirmed_text"),
                Some("text_owner".into())
            );
            input.finish().await.unwrap();
        };
        let (outcome, ()) = tokio::time::timeout(DEADLINE, async {
            tokio::join!(application.run(), operation)
        })
        .await
        .unwrap();
        assert_eq!(outcome.unwrap(), ReactionOutcome::Completed);
        application.shutdown().await.unwrap();
        server.await.unwrap();
    }
}

#[tokio::test]
async fn rejected_or_failed_text_turns_keep_the_socket_and_return_the_actual_terminal() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let endpoint = format!("ws://{}/api-ws/v1/realtime", listener.local_addr().unwrap());
    let (initialized, ready) = oneshot::channel();
    let server = tokio::spawn(async move {
        let mut socket = accept_session(&listener).await;
        let update = receive(&mut socket).await;
        acknowledge_update(&mut socket, &update).await;
        initialized.send(()).unwrap();
        for (round, status) in ["rejected", "failed", "incomplete", "completed"]
            .into_iter()
            .enumerate()
        {
            let user = receive_user_text(&mut socket).await;
            assert_eq!(user["item"]["content"][0]["text"], format!("input-{round}"));
            acknowledge_item(&mut socket, &user).await;
            let create = receive(&mut socket).await;
            assert_eq!(create["type"], "response.create");
            if status == "rejected" {
                send(
                    &mut socket,
                    json!({"type":"error", "error":{
                        "event_id":create["event_id"], "type":"invalid_request_error",
                        "code":"invalid_state", "param":"response.create",
                    }}),
                )
                .await;
                continue;
            }
            let response_id = format!("terminal_{round}");
            send(
                &mut socket,
                json!({"type":"response.created", "response":{
                    "id":response_id, "status":"in_progress", "output":[],
                }}),
            )
            .await;
            let output = if status == "completed" {
                json!([{
                    "id":"terminal_answer", "type":"message", "status":"completed", "role":"assistant",
                    "content":[{"type":"audio", "transcript":"仅终态中的真实回答"}],
                }])
            } else {
                json!([])
            };
            send(
                &mut socket,
                json!({"type":"response.done", "response":{
                    "id":response_id, "status":status, "output":output,
                    "status_details":{"error":{"type":"server_error", "code":"server_error"}},
                }}),
            )
            .await;
        }
        await_session_close(&mut socket).await;
    });
    let (mut application, input, _events) =
        QwenRealtimeVoiceApplication::mount(|| view! {}, text_voice_provider(&endpoint)).unwrap();
    let operation = async {
        ready.await.unwrap();
        assert!(input.submit_text("input-0").await.is_err());
        let failed = input
            .submit_text("input-1")
            .await
            .unwrap()
            .completed()
            .await
            .unwrap();
        assert_eq!(failed.status, QwenRealtimeResponseStatus::Failed);
        assert!(failed.error.is_some());
        let incomplete = input
            .submit_text("input-2")
            .await
            .unwrap()
            .completed()
            .await
            .unwrap();
        assert_eq!(incomplete.status, QwenRealtimeResponseStatus::Incomplete);
        let completed = input
            .respond_with_correlation("service", "input-3")
            .await
            .unwrap()
            .completed()
            .await
            .unwrap();
        assert_eq!(completed.status, QwenRealtimeResponseStatus::Completed);
        assert_eq!(completed.response_id, "terminal_3");
        assert_eq!(completed.text, "仅终态中的真实回答");
        assert_eq!(
            input.text_correlation_for_response("terminal_3"),
            Some("service".into())
        );
        input.finish().await.unwrap();
    };
    let (outcome, ()) = tokio::time::timeout(DEADLINE, async {
        tokio::join!(application.run(), operation)
    })
    .await
    .unwrap();
    assert_eq!(outcome.unwrap(), ReactionOutcome::Completed);
    application.shutdown().await.unwrap();
    server.await.unwrap();
}

#[tokio::test]
async fn mergeable_replies_share_one_turn_after_voice_and_keep_later_notices_queued() {
    fn render_batch(instructions: &[&str]) -> String {
        serde_json::to_string(instructions).unwrap()
    }

    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let endpoint = format!("ws://{}/api-ws/v1/realtime", listener.local_addr().unwrap());
    let (queued_together, together_queued) = oneshot::channel();
    let (queued_later, later_queued) = oneshot::channel();
    let server = tokio::spawn(async move {
        let mut socket = accept_session(&listener).await;
        let update = receive(&mut socket).await;
        acknowledge_update(&mut socket, &update).await;
        send_input(&mut socket, "user-before-notices").await;
        // Hold the active user reply until both service calls have entered the
        // queue. The helper rejects any command before this reply's terminal,
        // including cancellation or an early notification response.create.
        send_audio_reply(
            &mut socket,
            "user-voice-reply",
            "user-voice-item",
            "先回答用户。",
            &[1, 0],
            Some(together_queued),
        )
        .await;

        let combined = receive_user_text(&mut socket).await;
        assert_eq!(
            combined["item"]["content"],
            json!([{"type":"input_text", "text":render_batch(&["通知 A", "通知 B"])}])
        );
        acknowledge_item(&mut socket, &combined).await;
        assert_eq!(receive(&mut socket).await["type"], "response.create");
        // C is admitted after this batch already has its provider response ID.
        // It stays queued throughout the shared A/B reply and starts afterward.
        send_audio_reply(
            &mut socket,
            "combined-notice-reply",
            "combined-notice-item",
            "一起处理两条通知。",
            &[2, 0],
            Some(later_queued),
        )
        .await;

        let later = receive_user_text(&mut socket).await;
        assert_eq!(
            later["item"]["content"],
            json!([{"type":"input_text", "text":"通知 C"}])
        );
        acknowledge_item(&mut socket, &later).await;
        assert_eq!(receive(&mut socket).await["type"], "response.create");
        send_audio_reply(
            &mut socket,
            "later-notice-reply",
            "later-notice-item",
            "再处理后来的通知。",
            &[3, 0],
            None,
        )
        .await;
        await_session_close(&mut socket).await;
    });
    let (mut application, input, mut events) =
        QwenRealtimeVoiceApplication::mount(|| view! {}, text_voice_provider(&endpoint)).unwrap();
    let operation = async {
        loop {
            if matches!(events.next_event().await.unwrap(),
                QwenRealtimeAudioEvent::ResponseStarted { response_id }
                    if response_id == "user-voice-reply")
            {
                break;
            }
        }
        let first = input.respond_with_mergeable_correlation("source-a", "通知 A", render_batch);
        tokio::pin!(first);
        assert!(futures::poll!(&mut first).is_pending());
        let second = input.respond_with_mergeable_correlation("source-b", "通知 B", render_batch);
        tokio::pin!(second);
        assert!(futures::poll!(&mut second).is_pending());
        queued_together.send(()).unwrap();
        let (first, second) = tokio::join!(first, second);
        let first = first.unwrap();
        let second = second.unwrap();
        assert_eq!(first.response_id, "combined-notice-reply");
        assert_eq!(second.response_id, first.response_id);
        assert_eq!(
            input.text_correlations_for_response(&first.response_id),
            ["source-a", "source-b"]
        );
        assert_eq!(
            input.text_correlation_for_response(&first.response_id),
            None
        );

        let later = input.respond_with_mergeable_correlation("source-c", "通知 C", render_batch);
        tokio::pin!(later);
        assert!(futures::poll!(&mut later).is_pending());
        queued_later.send(()).unwrap();
        let (first, second, later) = tokio::join!(first.completed(), second.completed(), later);
        for result in [first.unwrap(), second.unwrap()] {
            assert_eq!(result.response_id, "combined-notice-reply");
            assert_eq!(result.status, QwenRealtimeResponseStatus::Completed);
            assert_eq!(result.text, "一起处理两条通知。");
        }
        let later = later.unwrap();
        assert_eq!(later.response_id, "later-notice-reply");
        assert_eq!(
            input.text_correlations_for_response(&later.response_id),
            ["source-c"]
        );
        assert_eq!(
            input.text_correlation_for_response(&later.response_id),
            Some("source-c".into())
        );
        let later = later.completed().await.unwrap();
        assert_eq!(later.status, QwenRealtimeResponseStatus::Completed);
        assert_eq!(later.text, "再处理后来的通知。");
        input.finish().await.unwrap();
    };
    let (outcome, ()) = tokio::time::timeout(DEADLINE, async {
        tokio::join!(application.run(), operation)
    })
    .await
    .expect("queued notifications should settle through their shared provider turn");
    assert_eq!(outcome.unwrap(), ReactionOutcome::Completed);
    application.shutdown().await.unwrap();
    server.await.unwrap();
}

#[tokio::test]
async fn queued_context_reply_follows_smart_turn_commit_without_speech_stopped() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let endpoint = format!("ws://{}/api-ws/v1/realtime", listener.local_addr().unwrap());
    let server = tokio::spawn(async move {
        let mut socket = accept_session(&listener).await;
        let initial = receive(&mut socket).await;
        acknowledge_update(&mut socket, &initial).await;
        assert_eq!(receive_audio(&mut socket).await, [11, 0, 12, 0]);

        // Qwen Smart Turn can commit this same speech item and begin its
        // automatic reply without ever emitting speech_stopped, as observed
        // on the device reminder path. Its completed reply must release the
        // queued notification instead of retaining the old speech gate.
        for event in [
            json!({"type":"input_audio_buffer.speech_started",
                "item_id":"smart-turn-user-input", "audio_start_ms":0}),
            json!({"type":"input_audio_buffer.committed", "item_id":"smart-turn-user-input"}),
            json!({"type":"conversation.item.created", "item":{
                "id":"smart-turn-user-input", "type":"message", "role":"user", "status":"completed",
                "content":[{"type":"input_audio"}],
            }}),
            json!({"type":"conversation.item.input_audio_transcription.completed",
                "item_id":"smart-turn-user-input", "content_index":0, "transcript":"请回答。"}),
            json!({"type":"response.created", "response":{
                "id":"smart-turn-user-response", "status":"in_progress", "output":[],
            }}),
        ] {
            send(&mut socket, event).await;
        }

        // This PCM marker follows admission of the correlated notification,
        // so the existing user response is still active when the queue arrives.
        assert_eq!(receive_audio(&mut socket).await, [21, 0, 22, 0]);
        assert!(
            tokio::time::timeout(Duration::from_millis(50), socket.next())
                .await
                .is_err(),
            "the queued notification must wait for the automatic user reply"
        );
        send(
            &mut socket,
            json!({"type":"response.done", "response":{
                "id":"smart-turn-user-response", "status":"completed", "output":[],
            }}),
        )
        .await;

        let cue = receive_user_text(&mut socket).await;
        assert_eq!(cue["item"]["content"][0]["text"], "提醒用户做饭。");
        acknowledge_item(&mut socket, &cue).await;
        let generate = receive(&mut socket).await;
        assert_eq!(generate["type"], "response.create");
        assert!(generate["event_id"]
            .as_str()
            .unwrap()
            .starts_with("context_response_"));
        send_audio_reply(
            &mut socket,
            "smart-turn-reminder-response",
            "smart-turn-reminder-item",
            "该做饭了。",
            &[3, 0, 4, 0],
            None,
        )
        .await;
        await_session_close(&mut socket).await;
    });
    let (mut application, input, mut events) =
        QwenRealtimeVoiceApplication::mount(|| view! {}, text_voice_provider(&endpoint)).unwrap();
    let mut raw = events.subscribe_server_events();
    let operation = async {
        input.append_pcm16(&[11, 0, 12, 0]).await.unwrap();
        loop {
            if matches!(events.next_event().await.unwrap(),
                QwenRealtimeAudioEvent::ResponseStarted { response_id }
                    if response_id == "smart-turn-user-response")
            {
                break;
            }
        }
        input
            .queue_context_response("due-reminder", "提醒用户做饭。")
            .await
            .unwrap();
        input.append_pcm16(&[21, 0, 22, 0]).await.unwrap();
        loop {
            let event = raw.next_event().await.unwrap();
            if event["type"] == "agentview.context_response_completed"
                && event["correlation"] == "due-reminder"
            {
                assert_eq!(event["response_id"], "smart-turn-reminder-response");
                assert_eq!(event["status"], "completed");
                break;
            }
        }
        input.finish().await.unwrap();
    };
    let (outcome, ()) = tokio::time::timeout(DEADLINE, async {
        tokio::join!(application.run(), operation)
    })
    .await
    .expect("a committed Smart Turn must release the queued reminder");
    assert_eq!(outcome.unwrap(), ReactionOutcome::Completed);
    application.shutdown().await.unwrap();
    server.await.unwrap();
}

#[tokio::test]
async fn formal_text_cancels_old_response_and_precedes_fifo_completions_with_isolated_rejection() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let endpoint = format!("ws://{}/api-ws/v1/realtime", listener.local_addr().unwrap());
    let (initialized, ready) = oneshot::channel();
    let server = tokio::spawn(async move {
        let mut socket = accept_session(&listener).await;
        let update = receive(&mut socket).await;
        acknowledge_update(&mut socket, &update).await;
        send_input(&mut socket, "voice-before-text").await;
        send(&mut socket, json!({"type":"response.created", "response":{"id":"old_voice", "status":"in_progress", "output":[]}})).await;
        initialized.send(()).unwrap();
        assert_eq!(
            receive(&mut socket).await,
            json!({"type":"response.cancel"})
        );
        assert!(
            tokio::time::timeout(Duration::from_millis(20), socket.next())
                .await
                .is_err()
        );
        send(&mut socket, json!({"type":"response.done", "response":{"id":"old_voice", "status":"cancelled", "output":[]}})).await;
        let user = receive_user_text(&mut socket).await;
        assert_eq!(user["item"]["content"][0]["text"], "现在回答这个问题");
        acknowledge_item(&mut socket, &user).await;
        assert_eq!(receive(&mut socket).await["type"], "response.create");
        send_audio_reply(
            &mut socket,
            "new_text",
            "text_answer",
            "新问题的答案。",
            &[1, 0],
            None,
        )
        .await;
        let first = receive_user_text(&mut socket).await;
        assert_eq!(first["item"]["content"][0]["text"], "完成一");
        send(&mut socket, json!({"type":"error", "error":{"type":"invalid_request_error", "code":"invalid_state", "param":"conversation.item.create"}})).await;
        let second = receive_user_text(&mut socket).await;
        assert_eq!(second["item"]["content"][0]["text"], "完成二");
        acknowledge_item(&mut socket, &second).await;
        assert_eq!(receive(&mut socket).await["type"], "response.create");
        send_audio_reply(
            &mut socket,
            "completion_two",
            "completion_answer",
            "第二个结果。",
            &[2, 0],
            None,
        )
        .await;
        await_session_close(&mut socket).await;
    });
    let (mut application, input, mut events) =
        QwenRealtimeVoiceApplication::mount(|| view! {}, text_voice_provider(&endpoint)).unwrap();
    let mut raw = events.subscribe_server_events();
    let operation = async {
        ready.await.unwrap();
        loop {
            if matches!(events.next_event().await.unwrap(),
                QwenRealtimeAudioEvent::ResponseStarted { response_id } if response_id == "old_voice")
            {
                break;
            }
        }
        input.queue_context_response("one", "完成一").await.unwrap();
        input.queue_context_response("two", "完成二").await.unwrap();
        let submission = input.submit_text_with_correlation("user", "现在回答这个问题");
        tokio::pin!(submission);
        assert!(futures::poll!(&mut submission).is_pending());
        input.finish().await.unwrap();
        let user = submission.await.unwrap();
        assert_eq!(user.completed().await.unwrap().text, "新问题的答案。");
        let mut failed = false;
        loop {
            let event = raw.next_event().await.unwrap();
            if event["type"] == "agentview.context_response_failed" && event["correlation"] == "one"
            {
                failed = true;
            }
            if event["type"] == "agentview.context_response_completed"
                && event["correlation"] == "two"
            {
                assert_eq!(event["response_id"], "completion_two");
                assert_eq!(event["status"], "completed");
                break;
            }
        }
        assert!(failed);
    };
    let (outcome, ()) = tokio::time::timeout(DEADLINE, async {
        tokio::join!(application.run(), operation)
    })
    .await
    .unwrap();
    assert_eq!(outcome.unwrap(), ReactionOutcome::Completed);
    application.shutdown().await.unwrap();
    server.await.unwrap();
}

#[tokio::test]
async fn context_replacement_targets_one_response_and_waits_for_terminal_and_fresh_frame_acks() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let endpoint = format!("ws://{}/api-ws/v1/realtime", listener.local_addr().unwrap());
    let (release_old, old_released) = oneshot::channel();
    let server = tokio::spawn(async move {
        let mut socket = accept_session(&listener).await;
        let initial = receive(&mut socket).await;
        acknowledge_update(&mut socket, &initial).await;
        receive_repeated_instruction(&mut socket).await;
        send_input(&mut socket, "replacement-old-input").await;
        send(
            &mut socket,
            json!({"type":"response.created", "response":{
                "id":"replacement-old", "status":"in_progress", "output":[],
            }}),
        )
        .await;

        let cancel = receive(&mut socket).await;
        assert_eq!(cancel["type"], "response.cancel");
        assert!(cancel["event_id"].is_string());
        old_released.await.unwrap();
        assert!(tokio::time::timeout(Duration::from_millis(30), socket.next()).await.is_err(),
            "stale and duplicate commands must not cancel twice or install context before the terminal");
        send(
            &mut socket,
            json!({"type":"response.done", "response":{
                "id":"replacement-old", "status":"cancelled", "output":[],
            }}),
        )
        .await;

        let refresh = receive_context_update(&mut socket).await;
        assert!(
            tokio::time::timeout(Duration::from_millis(30), socket.next())
                .await
                .is_err()
        );
        acknowledge_update(&mut socket, &refresh).await;
        receive_repeated_instruction(&mut socket).await;
        let cue = receive(&mut socket).await;
        assert_eq!(cue["type"], "conversation.item.create");
        assert_eq!(cue["item"]["role"], "user");
        assert!(
            tokio::time::timeout(Duration::from_millis(30), socket.next())
                .await
                .is_err(),
            "replacement generation must wait for its cue acknowledgement"
        );
        let mut item = cue["item"].clone();
        item["id"] = json!("replacement-cue");
        send(
            &mut socket,
            json!({"type":"conversation.item.created", "item":item}),
        )
        .await;
        assert_eq!(receive(&mut socket).await["type"], "response.create");
        send_tool_reply(&mut socket).await;

        let continuation = receive_context_update(&mut socket).await;
        acknowledge_update(&mut socket, &continuation).await;
        let tool = receive(&mut socket).await;
        assert_eq!(tool["item"]["type"], "function_call_output");
        let output: Value = serde_json::from_str(tool["item"]["output"].as_str().unwrap()).unwrap();
        assert_eq!(output, json!({"generation":1}));
        acknowledge_item(&mut socket, &tool).await;
        receive_repeated_instruction(&mut socket).await;
        assert_eq!(receive(&mut socket).await["type"], "response.create");
        send_audio_reply(
            &mut socket,
            "replacement-final",
            "replacement-answer",
            "已采用最新结果。",
            &[1, 0],
            None,
        )
        .await;
        await_session_close(&mut socket).await;
    });
    let probe = RefreshProbe::default();
    let root_probe = probe.clone();
    let (mut application, input, mut events) = QwenRealtimeVoiceApplication::mount(
        move || refreshable_assistant(root_probe.clone()),
        text_voice_provider(&endpoint),
    )
    .unwrap();
    let mut raw = events.subscribe_server_events();
    let operation = async {
        loop {
            if matches!(events.next_event().await.unwrap(), QwenRealtimeAudioEvent::ResponseStarted { response_id } if response_id == "replacement-old")
            {
                break;
            }
        }
        input
            .replace_context_response("retired-response".into(), "使用更新后的状态回答。".into())
            .await
            .unwrap();
        let stale = next_context_replacement_event(&mut raw).await;
        assert_eq!(stale["type"], "agentview.context_replacement_skipped");
        assert_eq!(stale["reason"], "stale_response");
        probe
            .state
            .lock()
            .unwrap()
            .as_ref()
            .unwrap()
            .set(1)
            .unwrap();
        input
            .replace_context_response("replacement-old".into(), "使用更新后的状态回答。".into())
            .await
            .unwrap();
        assert_eq!(
            next_context_replacement_event(&mut raw).await["type"],
            "agentview.context_replacement_cancel_sent"
        );
        input
            .replace_context_response("replacement-old".into(), "重复请求。".into())
            .await
            .unwrap();
        let duplicate = next_context_replacement_event(&mut raw).await;
        assert_eq!(duplicate["reason"], "cancellation_pending");
        release_old.send(()).unwrap();
        loop {
            if matches!(events.next_event().await.unwrap(), QwenRealtimeAudioEvent::ResponseEnded { response_id, .. } if response_id == "replacement-final")
            {
                break;
            }
        }
        input.finish().await.unwrap();
    };
    let (outcome, ()) = tokio::time::timeout(DEADLINE, async {
        tokio::join!(application.run(), operation)
    })
    .await
    .unwrap();
    assert_eq!(outcome.unwrap(), ReactionOutcome::Completed);
    application.shutdown().await.unwrap();
    server.await.unwrap();
    assert_eq!(probe.calls.lock().unwrap()[0].0, 1);
}

#[tokio::test]
async fn rejected_context_replacement_keeps_a_new_formal_text_cancellation_pending() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let endpoint = format!("ws://{}/api-ws/v1/realtime", listener.local_addr().unwrap());
    let (text_queued, queued_text) = oneshot::channel();
    let server =
        tokio::spawn(async move {
            let mut socket = accept_session(&listener).await;
            let initial = receive(&mut socket).await;
            acknowledge_update(&mut socket, &initial).await;
            send_input(&mut socket, "replacement-rejected-input").await;
            send(
                &mut socket,
                json!({"type":"response.created", "response":{
                    "id":"replacement-rejected", "status":"in_progress", "output":[],
                }}),
            )
            .await;
            let cancel = receive(&mut socket).await;
            assert_eq!(cancel["type"], "response.cancel");
            queued_text.await.unwrap();
            assert!(
                tokio::time::timeout(Duration::from_millis(30), socket.next())
                    .await
                    .is_err(),
                "the queued user input shares the replacement's outstanding cancellation"
            );
            send(&mut socket, json!({"type":"error", "error":{
            "type":"invalid_request_error", "code":"invalid_state", "param":"response.cancel",
            "event_id":cancel["event_id"], "message":"Replacement cancellation refused",
        }})).await;
            assert_eq!(
                receive(&mut socket).await,
                json!({"type":"response.cancel"})
            );
            send(
                &mut socket,
                json!({"type":"response.done", "response":{
                    "id":"replacement-rejected", "status":"cancelled", "output":[],
                }}),
            )
            .await;
            let user = receive_user_text(&mut socket).await;
            assert_eq!(user["item"]["content"][0]["text"], "优先回答这个新问题");
            acknowledge_item(&mut socket, &user).await;
            assert_eq!(receive(&mut socket).await["type"], "response.create");
            send_audio_reply(
                &mut socket,
                "replacement-user",
                "replacement-user-item",
                "回答新的问题。",
                &[1, 0],
                None,
            )
            .await;
            await_session_close(&mut socket).await;
        });
    let (mut application, input, mut events) =
        QwenRealtimeVoiceApplication::mount(|| view! {}, text_voice_provider(&endpoint)).unwrap();
    let mut raw = events.subscribe_server_events();
    let operation = async {
        loop {
            if matches!(events.next_event().await.unwrap(), QwenRealtimeAudioEvent::ResponseStarted { response_id } if response_id == "replacement-rejected")
            {
                break;
            }
        }
        input
            .replace_context_response("replacement-rejected".into(), "替换当前回答。".into())
            .await
            .unwrap();
        assert_eq!(
            next_context_replacement_event(&mut raw).await["type"],
            "agentview.context_replacement_cancel_sent"
        );
        let submission = input.submit_text("优先回答这个新问题");
        tokio::pin!(submission);
        assert!(futures::poll!(&mut submission).is_pending());
        loop {
            if raw.next_event().await.unwrap()["type"] == "agentview.text_input_queued" {
                break;
            }
        }
        text_queued.send(()).unwrap();
        let skipped = next_context_replacement_event(&mut raw).await;
        assert_eq!(skipped["reason"], "user_turn");
        let reply = submission.await.unwrap().completed().await.unwrap();
        assert_eq!(reply.response_id, "replacement-user");
        assert_eq!(reply.status, QwenRealtimeResponseStatus::Completed);
        input.finish().await.unwrap();
    };
    let (outcome, ()) = tokio::time::timeout(DEADLINE, async {
        tokio::join!(application.run(), operation)
    })
    .await
    .unwrap();
    assert_eq!(outcome.unwrap(), ReactionOutcome::Completed);
    application.shutdown().await.unwrap();
    server.await.unwrap();
}

#[tokio::test]
async fn context_replacement_yields_to_voice_before_terminal_and_during_cue_ack() {
    exercise_replacement_voice_race(false).await;
    exercise_replacement_voice_race(true).await;
}

#[tokio::test]
async fn context_replacement_yields_to_formal_text_accepted_while_cue_ack_is_pending() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let endpoint = format!("ws://{}/api-ws/v1/realtime", listener.local_addr().unwrap());
    let (cue_seen, cue_ready) = oneshot::channel();
    let (release_ack, acknowledge_cue) = oneshot::channel();
    let server = tokio::spawn(async move {
        let mut socket = accept_session(&listener).await;
        let initial = receive(&mut socket).await;
        acknowledge_update(&mut socket, &initial).await;
        send_input(&mut socket, "replacement-queued-text-input").await;
        send(
            &mut socket,
            json!({"type":"response.created", "response":{
                "id":"replacement-queued-text", "status":"in_progress", "output":[],
            }}),
        )
        .await;
        assert_eq!(receive(&mut socket).await["type"], "response.cancel");
        send(
            &mut socket,
            json!({"type":"response.done", "response":{
                "id":"replacement-queued-text", "status":"cancelled", "output":[],
            }}),
        )
        .await;
        let refresh = receive_context_update(&mut socket).await;
        acknowledge_update(&mut socket, &refresh).await;
        let mut cue = receive(&mut socket).await;
        assert_eq!(cue["type"], "conversation.item.create");
        assert_eq!(cue["item"]["role"], "user");
        cue["item"]["id"] = json!("replacement-queued-text-cue");
        cue_seen.send(()).unwrap();
        acknowledge_cue.await.unwrap();
        acknowledge_item(&mut socket, &cue).await;

        let user = receive_user_text(&mut socket).await;
        assert_eq!(user["item"]["content"][0]["text"], "刚接纳的新问题");
        acknowledge_item(&mut socket, &user).await;
        assert_eq!(receive(&mut socket).await["type"], "response.create");
        send_audio_reply(
            &mut socket,
            "queued-text-answer",
            "queued-text-item",
            "回答新问题。",
            &[1, 0],
            None,
        )
        .await;
        await_session_close(&mut socket).await;
    });
    let (mut application, input, mut events) =
        QwenRealtimeVoiceApplication::mount(|| view! {}, text_voice_provider(&endpoint)).unwrap();
    let mut raw = events.subscribe_server_events();
    let operation = async {
        loop {
            if matches!(events.next_event().await.unwrap(), QwenRealtimeAudioEvent::ResponseStarted { response_id } if response_id == "replacement-queued-text")
            {
                break;
            }
        }
        input
            .replace_context_response("replacement-queued-text".into(), "替换当前回答。".into())
            .await
            .unwrap();
        assert_eq!(
            next_context_replacement_event(&mut raw).await["type"],
            "agentview.context_replacement_cancel_sent"
        );
        cue_ready.await.unwrap();
        let submission = input.submit_text("刚接纳的新问题");
        tokio::pin!(submission);
        assert!(futures::poll!(&mut submission).is_pending());
        // No socket polling can admit this text while the cue ACK is withheld.
        // Its accepted sequence must still suppress replacement generation.
        release_ack.send(()).unwrap();
        let skipped = next_context_replacement_event(&mut raw).await;
        assert_eq!(skipped["reason"], "user_turn");
        let reply = submission.await.unwrap().completed().await.unwrap();
        assert_eq!(reply.response_id, "queued-text-answer");
        input.finish().await.unwrap();
    };
    let (outcome, ()) = tokio::time::timeout(DEADLINE, async {
        tokio::join!(application.run(), operation)
    })
    .await
    .unwrap();
    assert_eq!(outcome.unwrap(), ReactionOutcome::Completed);
    application.shutdown().await.unwrap();
    server.await.unwrap();
}

async fn exercise_replacement_voice_race(during_cue_ack: bool) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let endpoint = format!("ws://{}/api-ws/v1/realtime", listener.local_addr().unwrap());
    let server = tokio::spawn(async move {
        let mut socket = accept_session(&listener).await;
        let initial = receive(&mut socket).await;
        acknowledge_update(&mut socket, &initial).await;
        send_input(&mut socket, "replacement-voice-old-input").await;
        send(
            &mut socket,
            json!({"type":"response.created", "response":{
                "id":"replacement-voice-old", "status":"in_progress", "output":[],
            }}),
        )
        .await;
        assert_eq!(receive(&mut socket).await["type"], "response.cancel");
        if !during_cue_ack {
            send(&mut socket, json!({"type":"input_audio_buffer.speech_started", "item_id":"replacement-voice-input", "audio_start_ms":0})).await;
        }
        send(
            &mut socket,
            json!({"type":"response.done", "response":{
                "id":"replacement-voice-old", "status":"cancelled", "output":[],
            }}),
        )
        .await;
        let refresh = receive_context_update(&mut socket).await;
        acknowledge_update(&mut socket, &refresh).await;
        let cue = if during_cue_ack {
            let mut cue = receive(&mut socket).await;
            assert_eq!(cue["type"], "conversation.item.create");
            assert_eq!(cue["item"]["role"], "user");
            cue["item"]["id"] = json!("replacement-voice-cue");
            send(&mut socket, json!({"type":"input_audio_buffer.speech_started", "item_id":"replacement-voice-input", "audio_start_ms":0})).await;
            Some(cue)
        } else {
            None
        };
        send_committed_input(&mut socket, "replacement-voice-input", 100).await;
        send_audio_reply(
            &mut socket,
            "replacement-voice-user",
            "replacement-voice-user-item",
            "先回答用户。",
            &[1, 0],
            None,
        )
        .await;
        if let Some(cue) = cue {
            acknowledge_item(&mut socket, &cue).await;
            let delete = receive(&mut socket).await;
            assert_eq!(delete["type"], "conversation.item.delete");
            assert_eq!(delete["item_id"], "replacement-voice-cue");
            send(
                &mut socket,
                json!({"type":"conversation.item.deleted", "item_id":delete["item_id"]}),
            )
            .await;
        }
        await_session_close(&mut socket).await;
    });
    let (mut application, input, mut events) =
        QwenRealtimeVoiceApplication::mount(|| view! {}, text_voice_provider(&endpoint)).unwrap();
    let mut raw = events.subscribe_server_events();
    let operation = async {
        loop {
            if matches!(events.next_event().await.unwrap(), QwenRealtimeAudioEvent::ResponseStarted { response_id } if response_id == "replacement-voice-old")
            {
                break;
            }
        }
        input
            .replace_context_response("replacement-voice-old".into(), "根据新状态重答。".into())
            .await
            .unwrap();
        assert_eq!(
            next_context_replacement_event(&mut raw).await["type"],
            "agentview.context_replacement_cancel_sent"
        );
        let skipped = next_context_replacement_event(&mut raw).await;
        assert_eq!(skipped["reason"], "user_turn");
        loop {
            if matches!(events.next_event().await.unwrap(), QwenRealtimeAudioEvent::ResponseEnded { response_id, .. } if response_id == "replacement-voice-user")
            {
                break;
            }
        }
        input.finish().await.unwrap();
    };
    let (outcome, ()) = tokio::time::timeout(DEADLINE, async {
        tokio::join!(application.run(), operation)
    })
    .await
    .unwrap();
    assert_eq!(outcome.unwrap(), ReactionOutcome::Completed);
    application.shutdown().await.unwrap();
    server.await.unwrap();
}

async fn next_context_replacement_event(events: &mut QwenRealtimeServerEvents) -> Arc<Value> {
    loop {
        let event = events.next_event().await.unwrap();
        if event["type"]
            .as_str()
            .is_some_and(|kind| kind.starts_with("agentview.context_replacement_"))
        {
            return event;
        }
    }
}

#[tokio::test]
async fn text_native_tool_continuation_retains_correlation_and_waits_for_settlement() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let endpoint = format!("ws://{}/api-ws/v1/realtime", listener.local_addr().unwrap());
    let (initialized, ready) = oneshot::channel();
    let server = tokio::spawn(async move {
        let mut socket = accept_session(&listener).await;
        let update = receive(&mut socket).await;
        acknowledge_update(&mut socket, &update).await;
        receive_repeated_instruction(&mut socket).await;
        initialized.send(()).unwrap();
        let user = receive_user_text(&mut socket).await;
        acknowledge_item(&mut socket, &user).await;
        assert_eq!(receive(&mut socket).await["type"], "response.create");
        send_tool_reply(&mut socket).await;
        let mut actual_receipt = false;
        loop {
            let event = receive(&mut socket).await;
            match event["type"].as_str().unwrap() {
                "session.update" => acknowledge_update(&mut socket, &event).await,
                "conversation.item.create" => {
                    assert_ne!(event["item"]["role"], "user");
                    actual_receipt |= event["item"]["type"] == "function_call_output"
                        && event["item"]["call_id"] == "call_status";
                    acknowledge_item(&mut socket, &event).await;
                }
                "conversation.item.delete" => {
                    send(
                        &mut socket,
                        json!({"type":"conversation.item.deleted", "item_id":event["item_id"]}),
                    )
                    .await
                }
                "response.create" => break,
                other => panic!("unexpected tool continuation {other}"),
            }
        }
        assert!(actual_receipt);
        send_audio_reply(
            &mut socket,
            "after_tool",
            "final_result",
            "323",
            &[1, 0],
            None,
        )
        .await;
        await_session_close(&mut socket).await;
    });
    let probe = RefreshProbe::default();
    let root = probe.clone();
    let (mut application, input, _events) = QwenRealtimeVoiceApplication::mount(
        move || refreshable_assistant(root.clone()),
        text_voice_provider(&endpoint),
    )
    .unwrap();
    let operation = async {
        ready.await.unwrap();
        let turn = input
            .submit_text_with_correlation("wechat-owner", "请计算")
            .await
            .unwrap();
        let result = turn.completed().await.unwrap();
        assert_eq!(result.response_id, "after_tool");
        assert_eq!(result.text, "323");
        assert_eq!(
            input.text_correlation_for_call("call_status"),
            Some("wechat-owner".into())
        );
        assert_eq!(
            input.text_correlation_for_response("after_tool"),
            Some("wechat-owner".into())
        );
        assert_eq!(probe.calls.lock().unwrap().len(), 1);
        assert!(probe.completions.lock().unwrap().len() >= 2);
        input.finish().await.unwrap();
    };
    let (outcome, ()) = tokio::time::timeout(DEADLINE, async {
        tokio::join!(application.run(), operation)
    })
    .await
    .unwrap();
    assert_eq!(outcome.unwrap(), ReactionOutcome::Completed);
    application.shutdown().await.unwrap();
    server.await.unwrap();
}

#[tokio::test]
async fn user_native_tool_continuation_precedes_a_queued_background_context_reply() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let endpoint = format!("ws://{}/api-ws/v1/realtime", listener.local_addr().unwrap());
    let server = tokio::spawn(async move {
        let mut socket = accept_session(&listener).await;
        let initial = receive(&mut socket).await;
        acknowledge_update(&mut socket, &initial).await;
        receive_repeated_instruction(&mut socket).await;
        assert_eq!(receive_audio(&mut socket).await, [11, 0, 12, 0]);
        send_input(&mut socket, "user-tool-input").await;
        send(
            &mut socket,
            json!({"type":"response.created", "response":{
                "id":"response_status", "status":"in_progress", "output":[],
            }}),
        )
        .await;

        // The control pump forwards the background request before this PCM
        // marker. Keep the user's automatic response active until both have
        // reached the same socket owner, then complete its native tool call.
        assert_eq!(receive_audio(&mut socket).await, [21, 0, 22, 0]);
        finish_tool_reply(&mut socket).await;
        let mut receipt_delivered = false;
        loop {
            let event = receive(&mut socket).await;
            match event["type"].as_str().unwrap() {
                "session.update" => acknowledge_update(&mut socket, &event).await,
                "conversation.item.delete" => {
                    send(
                        &mut socket,
                        json!({"type":"conversation.item.deleted", "item_id":event["item_id"]}),
                    )
                    .await;
                }
                "conversation.item.create" => {
                    assert_ne!(
                        event["item"]["role"], "user",
                        "a queued background cue must not enter the user's native tool continuation"
                    );
                    if event["item"]["type"] == "function_call_output" {
                        assert_eq!(event["item"]["call_id"], "call_status");
                        let output: Value =
                            serde_json::from_str(event["item"]["output"].as_str().unwrap())
                                .unwrap();
                        assert_eq!(output, json!({"generation":0}));
                        receipt_delivered = true;
                    }
                    acknowledge_item(&mut socket, &event).await;
                }
                "response.create" => {
                    assert!(receipt_delivered);
                    assert!(
                        event.get("event_id").is_none(),
                        "the first generation after the tool receipt belongs to the user"
                    );
                    break;
                }
                other => panic!("unexpected user tool continuation command {other}"),
            }
        }
        send_audio_reply(
            &mut socket,
            "user-tool-answer",
            "user-tool-answer-item",
            "用户工具结果已返回。",
            &[1, 0],
            None,
        )
        .await;

        let cue = receive_user_text(&mut socket).await;
        let mut cue_item = cue["item"].clone();
        cue_item["id"] = json!("background-after-user-tool");
        send(
            &mut socket,
            json!({"type":"conversation.item.created", "item":cue_item}),
        )
        .await;
        let generate = receive(&mut socket).await;
        assert_eq!(generate["type"], "response.create");
        assert!(generate["event_id"]
            .as_str()
            .unwrap()
            .starts_with("context_response_"));
        send_audio_reply(
            &mut socket,
            "background-after-user-answer",
            "background-after-user-answer-item",
            "后台任务结果已返回。",
            &[2, 0],
            None,
        )
        .await;
        await_session_close(&mut socket).await;
    });
    let probe = RefreshProbe::default();
    let root_probe = probe.clone();
    let (mut app, input, mut events) = QwenRealtimeVoiceApplication::mount(
        move || refreshable_assistant(root_probe.clone()),
        text_voice_provider(&endpoint),
    )
    .unwrap();
    let operation = async {
        input.append_pcm16(&[11, 0, 12, 0]).await.unwrap();
        loop {
            if matches!(events.next_event().await.unwrap(),
                QwenRealtimeAudioEvent::ResponseStarted { response_id } if response_id == "response_status")
            {
                break;
            }
        }
        input
            .queue_context_response("background-task-result", "播报后台任务完成结果。")
            .await
            .unwrap();
        input.append_pcm16(&[21, 0, 22, 0]).await.unwrap();
        let mut responses = Vec::new();
        loop {
            if let QwenRealtimeAudioEvent::ResponseEnded {
                response_id,
                status,
                ..
            } = events.next_event().await.unwrap()
            {
                assert_eq!(status, QwenRealtimeResponseStatus::Completed);
                let finished = response_id == "background-after-user-answer";
                responses.push(response_id);
                if finished {
                    break;
                }
            }
        }
        assert_eq!(
            responses,
            [
                "response_status",
                "user-tool-answer",
                "background-after-user-answer"
            ]
        );
        assert_eq!(input.text_correlation_for_call("call_status"), None);
        assert_eq!(
            input.text_correlation_for_response("user-tool-answer"),
            None
        );
        assert_eq!(
            input.text_correlation_for_response("background-after-user-answer"),
            Some("background-task-result".into())
        );
        input.finish().await.unwrap();
    };
    let (outcome, ()) =
        tokio::time::timeout(DEADLINE, async { tokio::join!(app.run(), operation) })
            .await
            .unwrap();
    assert_eq!(outcome.unwrap(), ReactionOutcome::Completed);
    app.shutdown().await.unwrap();
    server.await.unwrap();
    assert_eq!(probe.calls.lock().unwrap().len(), 1);
}

#[derive(Clone, Default)]
struct VoiceProbe {
    text_frames: Arc<Mutex<Vec<(String, FrameRevision)>>>,
    tool_frames: Arc<Mutex<Vec<FrameRevision>>>,
    completed_frames: Arc<Mutex<Vec<FrameRevision>>>,
    external_state: Arc<Mutex<Option<Signal<u32>>>>,
    rendered_values: Arc<Mutex<Vec<u32>>>,
    rendered: Arc<Notify>,
}

#[derive(Clone, Default)]
struct RefreshProbe {
    state: Arc<Mutex<Option<Signal<u32>>>>,
    calls: Arc<Mutex<Vec<(u32, EventContext)>>>,
    completions: Arc<Mutex<Vec<EventContext>>>,
}

#[component]
fn refreshable_assistant(probe: RefreshProbe) -> Component {
    let state = use_signal(|| 0u32);
    *probe.state.lock().unwrap() = Some(state.clone());
    let generation = state.with(|value| *value).unwrap();
    let completions = probe.completions.clone();
    use_reaction_completion(move |context| async move {
        completions.lock().unwrap().push(context);
        Ok::<_, Infallible>(())
    });
    view! {
        #[system_once]
        "Use the current task state when answering."

        #[developer(ephemeral, repeat)]
        { format!("Current task generation: {generation}") }

        NativeToolCall {
            name: "report_status",
            description: "Read the task state delivered by this Frame.",
            on_call: move |context: EventContext| {
                probe.calls.lock().unwrap().push((generation, context));
                Ok::<_, Infallible>(json!({"generation": generation}))
            },
        }
    }
}

#[component]
fn voice_assistant(probe: VoiceProbe) -> Component {
    let external_state = use_signal(|| 0u32);
    *probe.external_state.lock().unwrap() = Some(external_state.clone());
    probe
        .rendered_values
        .lock()
        .unwrap()
        .push(external_state.with(|value| *value).unwrap());
    probe.rendered.notify_one();
    let completed_frames = probe.completed_frames.clone();
    use_reaction_completion(move |context: EventContext| async move {
        completed_frames
            .lock()
            .unwrap()
            .push(context.frame_revision().unwrap());
        Ok::<_, Infallible>(())
    });
    let completed = use_signal(|| false);
    let queried = use_signal(|| false);
    let completion_state = completed.clone();
    let text_frames = probe.text_frames.clone();
    use_provider_event_handler(ProviderEvent::TEXT, move |context, event| {
        let completion_state = completion_state.clone();
        let text_frames = text_frames.clone();
        async move {
            if let TextTurnEvent::TextComplete(text) = event {
                text_frames
                    .lock()
                    .unwrap()
                    .push((text, context.frame_revision().unwrap()));
                completion_state.set(true).unwrap();
            }
            Ok::<_, Infallible>(())
        }
    });
    let tools = if completed.with(|completed| *completed).unwrap()
        && !queried.with(|queried| *queried).unwrap()
    {
        view! {
            NativeToolCall {
                name: "report_status",
                description: "Report the current voice application status.",
                on_call: move |context: EventContext| {
                    probe.tool_frames.lock().unwrap().push(context.frame_revision().unwrap());
                    queried.set(true).unwrap();
                    Ok::<_, Infallible>(json!({"status": "ready"}))
                },
            }
        }
    } else {
        view! {}
    };
    view! {
        #[system_once]
        "Answer briefly in Chinese."

        #[developer(repeat)]
        "Use the current application state and confirmed tool results when answering."

        { tools }
    }
}

#[component]
fn interruptible_voice_assistant(probe: VoiceProbe) -> Component {
    let completed_frames = probe.completed_frames.clone();
    use_reaction_completion(move |context: EventContext| async move {
        completed_frames
            .lock()
            .unwrap()
            .push(context.frame_revision().unwrap());
        Ok::<_, Infallible>(())
    });
    use_provider_event_handler(ProviderEvent::TEXT, move |context, event| {
        let text_frames = probe.text_frames.clone();
        async move {
            if let TextTurnEvent::TextComplete(text) = event {
                text_frames
                    .lock()
                    .unwrap()
                    .push((text, context.frame_revision().unwrap()));
            }
            Ok::<_, Infallible>(())
        }
    });
    view! {
        #[system_once]
        "Listen continuously and answer briefly in Chinese."
    }
}

async fn send(socket: &mut WebSocketStream<TcpStream>, event: Value) {
    socket
        .send(Message::Text(event.to_string().into()))
        .await
        .unwrap();
}

async fn receive(socket: &mut WebSocketStream<TcpStream>) -> Value {
    loop {
        let message = tokio::time::timeout(DEADLINE, socket.next())
            .await
            .expect("voice application should send the next event")
            .expect("voice application should keep its socket open")
            .unwrap();
        match message {
            Message::Text(text) => return serde_json::from_str(text.as_str()).unwrap(),
            Message::Ping(payload) => socket.send(Message::Pong(payload)).await.unwrap(),
            other => panic!("expected a voice protocol event, got {other:?}"),
        }
    }
}

async fn acknowledge_update(socket: &mut WebSocketStream<TcpStream>, event: &Value) {
    let mut session = event["session"].clone();
    session["id"] = json!(SESSION);
    session["model"] = json!(MODEL);
    session["modalities"] = json!(["text", "audio"]);
    session["turn_detection"] = json!({"type": "smart_turn_v2"});
    send(
        socket,
        json!({"type": "session.updated", "session": session}),
    )
    .await;
}

async fn acknowledge_item(socket: &mut WebSocketStream<TcpStream>, event: &Value) {
    let mut item = event["item"].clone();
    if item.get("id").is_none() {
        item["id"] = json!("item_application_context");
    }
    send(
        socket,
        json!({"type": "conversation.item.created", "item": item}),
    )
    .await;
}

async fn receive_audio(socket: &mut WebSocketStream<TcpStream>) -> Vec<u8> {
    loop {
        let event = receive(socket).await;
        match event["type"].as_str().unwrap() {
            "conversation.item.create" => acknowledge_item(socket, &event).await,
            "input_audio_buffer.append" => {
                return STANDARD.decode(event["audio"].as_str().unwrap()).unwrap();
            }
            other => panic!("speech must be streamed without client turn commands, got {other}"),
        }
    }
}

async fn receive_repeated_instruction(socket: &mut WebSocketStream<TcpStream>) -> Value {
    let event = receive(socket).await;
    assert_eq!(event["type"], "conversation.item.create");
    let item = &event["item"];
    assert_eq!(item["type"], "message");
    assert_eq!(item["role"], "system");
    assert_eq!(item["content"].as_array().unwrap().len(), 1);
    assert_eq!(item["content"][0]["type"], "input_text");
    acknowledge_item(socket, &event).await;
    event["item"].clone()
}

async fn receive_context_update(socket: &mut WebSocketStream<TcpStream>) -> Value {
    loop {
        let event = receive(socket).await;
        match event["type"].as_str().unwrap() {
            "session.update" => return event,
            "conversation.item.delete" => {
                send(
                    socket,
                    json!({"type":"conversation.item.deleted", "item_id":event["item_id"]}),
                )
                .await;
            }
            other => panic!("context refresh must not generate a reply, got {other}"),
        }
    }
}

async fn next_context_refresh_outcome(events: &mut QwenRealtimeServerEvents) -> Arc<Value> {
    loop {
        let event = events.next_event().await.unwrap();
        if event["type"]
            .as_str()
            .is_some_and(|kind| kind.starts_with("agentview.context_refresh_"))
        {
            return event;
        }
    }
}

async fn next_context_response_outcome(events: &mut QwenRealtimeServerEvents) -> Arc<Value> {
    loop {
        let event = events.next_event().await.unwrap();
        if matches!(
            event["type"].as_str(),
            Some("agentview.context_response_requested" | "agentview.context_response_skipped")
        ) {
            return event;
        }
    }
}

#[derive(Clone, Copy)]
enum VoiceprintCase {
    Completed,
    Failed,
    FailedBeforeReady,
}

#[tokio::test]
async fn native_voiceprint_registers_only_in_initial_update_without_waiting_for_completion() {
    exercise_native_voiceprint(VoiceprintCase::Completed).await;
}

#[tokio::test]
async fn asynchronous_voiceprint_failure_preserves_microphone_and_later_turns() {
    exercise_native_voiceprint(VoiceprintCase::Failed).await;
    exercise_native_voiceprint(VoiceprintCase::FailedBeforeReady).await;
}

async fn exercise_native_voiceprint(case: VoiceprintCase) {
    const AUDIO_URL: &str = "https://audio.example/speaker.wav?expires=123&signature=fixture";
    const OTHER_AUDIO_URL: &str = "https://audio.example/other-speaker.wav";
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let endpoint = format!("ws://{}/api-ws/v1/realtime", listener.local_addr().unwrap());
    let server = tokio::spawn(async move {
        let mut socket = accept_session(&listener).await;
        let update = receive(&mut socket).await;
        assert_eq!(update["type"], "session.update");
        assert_eq!(update["session"]["turn_detection"]["type"], "smart_turn_v2");
        assert_eq!(
            update["session"]["turn_detection"]["voiceprint_audio_urls"],
            json!([AUDIO_URL, OTHER_AUDIO_URL])
        );
        send(
            &mut socket,
            json!({"type":"voiceprint_audio_list.in_progress", "item_id":"voiceprint-one"}),
        )
        .await;
        let registered = match case {
            VoiceprintCase::Completed => {
                json!({"type":"voiceprint_audio_list.completed", "item_id":"voiceprint-one"})
            }
            VoiceprintCase::Failed | VoiceprintCase::FailedBeforeReady => json!({
                "type":"voiceprint_audio_list.failed", "item_id":"voiceprint-one", "reason":"Audio URL download timed out",
            }),
        };
        if matches!(case, VoiceprintCase::FailedBeforeReady) {
            send(&mut socket, registered.clone()).await;
        }
        acknowledge_update(&mut socket, &update).await;
        let live = tokio::time::timeout(Duration::from_millis(750), receive(&mut socket))
            .await
            .expect("asynchronous registration cannot stall microphone input");
        assert_eq!(live["type"], "input_audio_buffer.append");
        assert_eq!(
            STANDARD.decode(live["audio"].as_str().unwrap()).unwrap(),
            [11, 0, 12, 0]
        );
        if !matches!(case, VoiceprintCase::FailedBeforeReady) {
            send(&mut socket, registered).await;
        }
        send_input(&mut socket, "voiceprint-live-one").await;
        send_audio_reply(
            &mut socket,
            "voiceprint-reply-one",
            "voiceprint-output-one",
            "收到。",
            &[3, 0],
            None,
        )
        .await;
        let update = receive_context_update(&mut socket).await;
        assert!(update["session"]["turn_detection"]
            .get("voiceprint_audio_urls")
            .is_none());
        acknowledge_update(&mut socket, &update).await;
        let live = receive(&mut socket).await;
        assert_eq!(live["type"], "input_audio_buffer.append");
        assert_eq!(
            STANDARD.decode(live["audio"].as_str().unwrap()).unwrap(),
            [21, 0, 22, 0]
        );
        send_input(&mut socket, "voiceprint-live-two").await;
        send_audio_reply(
            &mut socket,
            "voiceprint-reply-two",
            "voiceprint-output-two",
            "继续。",
            &[4, 0],
            None,
        )
        .await;
        await_session_close(&mut socket).await;
    });
    let reference =
        QwenRealtimeVoiceprintAudioUrl::new(url::Url::parse(AUDIO_URL).unwrap()).unwrap();
    let other_reference =
        QwenRealtimeVoiceprintAudioUrl::new(url::Url::parse(OTHER_AUDIO_URL).unwrap()).unwrap();
    let provider = QwenRealtimeProvider::new(
        &endpoint,
        CREDENTIAL,
        ModelSpec::new(MODEL, 262_144).unwrap(),
    )
    .unwrap()
    .with_voiceprint_audio_urls([reference, other_reference]);
    let (mut app, input, mut events) =
        QwenRealtimeVoiceApplication::mount(|| view! {}, provider).unwrap();
    let mut raw = events.subscribe_server_events();
    input.append_pcm16(&[11, 0, 12, 0]).await.unwrap();
    let operation = async {
        let mut transcripts = Vec::new();
        let mut ended = 0;
        while ended < 2 {
            match events.next_event().await.unwrap() {
                QwenRealtimeAudioEvent::InputTranscriptDone { item_id, .. } => {
                    transcripts.push(item_id)
                }
                QwenRealtimeAudioEvent::ResponseEnded { status, .. } => {
                    assert_eq!(status, QwenRealtimeResponseStatus::Completed);
                    ended += 1;
                    if ended == 1 {
                        input.append_pcm16(&[21, 0, 22, 0]).await.unwrap();
                    }
                }
                _ => {}
            }
        }
        assert_eq!(transcripts, ["voiceprint-live-one", "voiceprint-live-two"]);
        let expected = match case {
            VoiceprintCase::Completed => "voiceprint_audio_list.completed",
            VoiceprintCase::Failed | VoiceprintCase::FailedBeforeReady => {
                "voiceprint_audio_list.failed"
            }
        };
        let mut registrations = Vec::new();
        while registrations.len() < 2 {
            let event = raw.next_event().await.unwrap();
            if event["type"]
                .as_str()
                .is_some_and(|kind| kind.starts_with("voiceprint_audio_list."))
            {
                assert_eq!(event["item_id"], "voiceprint-one");
                registrations.push(event["type"].as_str().unwrap().to_owned());
            }
        }
        assert_eq!(
            registrations,
            ["voiceprint_audio_list.in_progress", expected]
        );
        input.finish().await.unwrap();
    };
    let (outcome, ()) =
        tokio::time::timeout(DEADLINE, async { tokio::join!(app.run(), operation) })
            .await
            .unwrap();
    assert_eq!(outcome.unwrap(), ReactionOutcome::Completed);
    app.shutdown().await.unwrap();
    server.await.unwrap();
}

#[derive(Clone, Copy)]
enum ContextReplyCase {
    Complete,
    UserWins,
    UserWinsCleanupRefused,
    UserWinsCleanupRefusedTwice,
    ProviderRejects,
}

#[derive(Clone, Copy)]
enum ReadySpeechBoundary {
    BeforeCue,
    CueAck,
}

#[tokio::test]
async fn ready_user_speech_before_context_cue_prevents_optional_generation() {
    exercise_ready_speech_during_context_reply(ReadySpeechBoundary::BeforeCue).await;
}

#[tokio::test]
async fn ready_user_speech_after_context_cue_ack_prevents_optional_generation() {
    exercise_ready_speech_during_context_reply(ReadySpeechBoundary::CueAck).await;
}

async fn exercise_ready_speech_during_context_reply(boundary: ReadySpeechBoundary) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let endpoint = format!("ws://{}/api-ws/v1/realtime", listener.local_addr().unwrap());
    let (initialized_tx, initialized_rx) = oneshot::channel();
    let server = tokio::spawn(async move {
        let mut socket = accept_session(&listener).await;
        let initial = receive(&mut socket).await;
        acknowledge_update(&mut socket, &initial).await;
        receive_repeated_instruction(&mut socket).await;
        assert_eq!(receive_audio(&mut socket).await, [11, 0, 12, 0]);
        initialized_tx.send(()).unwrap();

        let refresh = receive_context_update(&mut socket).await;
        acknowledge_update(&mut socket, &refresh).await;
        let repeated = receive(&mut socket).await;
        assert_eq!(repeated["type"], "conversation.item.create");
        assert_eq!(repeated["item"]["role"], "system");
        let ack = match boundary {
            ReadySpeechBoundary::BeforeCue => {
                let mut item = repeated["item"].clone();
                item["id"] = json!("context-before-ready-speech");
                json!({"type":"conversation.item.created", "item":item})
            }
            ReadySpeechBoundary::CueAck => {
                acknowledge_item(&mut socket, &repeated).await;
                let cue = receive(&mut socket).await;
                assert_eq!(cue["type"], "conversation.item.create");
                assert_eq!(cue["item"]["role"], "user");
                let mut item = cue["item"].clone();
                item["id"] = json!("cue-before-ready-speech");
                json!({"type":"conversation.item.created", "item":item})
            }
        };

        // Forwarded PCM can already be committed remotely while the client is
        // waiting for a context ACK. Put that ACK and the real user turn in one
        // flush so the user events are ready before optional generation checks.
        for event in [
            ack,
            json!({"type":"input_audio_buffer.speech_started",
                "item_id":"ready-user-input", "audio_start_ms":0}),
            json!({"type":"input_audio_buffer.speech_stopped",
                "item_id":"ready-user-input", "audio_end_ms":100}),
            json!({"type":"input_audio_buffer.committed", "item_id":"ready-user-input"}),
            json!({"type":"conversation.item.created", "item":{
                "id":"ready-user-input", "type":"message", "role":"user", "status":"completed",
                "content":[{"type":"input_audio"}],
            }}),
            json!({"type":"conversation.item.input_audio_transcription.completed",
                "item_id":"ready-user-input", "content_index":0, "transcript":"先处理我的请求。"}),
            json!({"type":"response.created", "response":{
                "id":"ready-user-response", "status":"in_progress", "output":[],
            }}),
        ] {
            socket
                .feed(Message::Text(event.to_string().into()))
                .await
                .unwrap();
        }
        socket.flush().await.unwrap();

        if matches!(boundary, ReadySpeechBoundary::CueAck) {
            let delete = receive(&mut socket).await;
            assert_eq!(
                delete["type"], "conversation.item.delete",
                "ready user speech must retire the cue before any optional response.create"
            );
            assert_eq!(delete["item_id"], "cue-before-ready-speech");
            send(
                &mut socket,
                json!({"type":"conversation.item.deleted", "item_id":delete["item_id"]}),
            )
            .await;
        }
        assert!(
            tokio::time::timeout(Duration::from_millis(50), socket.next())
                .await
                .is_err(),
            "ready user speech must prevent optional cue insertion and response.create"
        );
        send(
            &mut socket,
            json!({"type":"response.done", "response":{
                "id":"ready-user-response", "status":"completed", "output":[],
            }}),
        )
        .await;
        await_session_close(&mut socket).await;
    });
    let probe = RefreshProbe::default();
    let root_probe = probe.clone();
    let (mut app, input, mut events) = QwenRealtimeVoiceApplication::mount(
        move || refreshable_assistant(root_probe.clone()),
        text_voice_provider(&endpoint),
    )
    .unwrap();
    let mut raw = events.subscribe_server_events();
    let operation = async {
        input.append_pcm16(&[11, 0, 12, 0]).await.unwrap();
        initialized_rx.await.unwrap();
        probe
            .state
            .lock()
            .unwrap()
            .as_ref()
            .unwrap()
            .set(1)
            .unwrap();
        input
            .refresh_context_and_respond_with_instruction("简短播报后台任务结果。")
            .await
            .unwrap();
        let outcome = next_context_response_outcome(&mut raw).await;
        assert_eq!(outcome["type"], "agentview.context_response_skipped");
        assert_eq!(outcome["reason"], "user_turn");
        let mut responses = Vec::new();
        loop {
            match events.next_event().await.unwrap() {
                QwenRealtimeAudioEvent::ResponseStarted { response_id } => {
                    responses.push(response_id);
                }
                QwenRealtimeAudioEvent::ResponseEnded {
                    response_id,
                    status,
                    ..
                } if response_id == "ready-user-response" => {
                    assert_eq!(status, QwenRealtimeResponseStatus::Completed);
                    break;
                }
                _ => {}
            }
        }
        assert_eq!(responses, ["ready-user-response"]);
        input.finish().await.unwrap();
    };
    let (outcome, ()) =
        tokio::time::timeout(DEADLINE, async { tokio::join!(app.run(), operation) })
            .await
            .unwrap();
    assert_eq!(outcome.unwrap(), ReactionOutcome::Completed);
    app.shutdown().await.unwrap();
    server.await.unwrap();
}

#[tokio::test]
async fn optional_create_refusal_after_user_response_starts_preserves_voice() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let endpoint = format!("ws://{}/api-ws/v1/realtime", listener.local_addr().unwrap());
    let (initialized_tx, initialized_rx) = oneshot::channel();
    let server = tokio::spawn(async move {
        let mut socket = accept_session(&listener).await;
        let initial = receive(&mut socket).await;
        acknowledge_update(&mut socket, &initial).await;
        assert_eq!(receive_audio(&mut socket).await, [11, 0, 12, 0]);
        initialized_tx.send(()).unwrap();

        let refresh = receive_context_update(&mut socket).await;
        acknowledge_update(&mut socket, &refresh).await;
        let cue = receive(&mut socket).await;
        assert_eq!(cue["type"], "conversation.item.create");
        assert_eq!(cue["item"]["role"], "user");
        let mut cue_item = cue["item"].clone();
        cue_item["id"] = json!("refused-create-cue");
        send(
            &mut socket,
            json!({"type":"conversation.item.created", "item":cue_item}),
        )
        .await;
        let generate = receive(&mut socket).await;
        assert_eq!(generate["type"], "response.create");
        assert!(generate["event_id"].as_str().is_some());

        // The optional create is already on the wire when Qwen commits the
        // previously forwarded speech. Its parameter-only refusal must stay
        // owned by that create after the user's automatic response has opened.
        send_input(&mut socket, "speech-before-create-refusal").await;
        send(
            &mut socket,
            json!({"type":"response.created", "response":{
                "id":"voice-during-create-refusal", "status":"in_progress", "output":[],
            }}),
        )
        .await;
        send(
            &mut socket,
            json!({"type":"error", "error":{
                "type":"invalid_request_error", "code":"invalid_state",
                "param":"response.create", "message":"Conversation already has an active response",
            }}),
        )
        .await;
        let delete = receive(&mut socket).await;
        assert_eq!(delete["type"], "conversation.item.delete");
        assert_eq!(delete["item_id"], "refused-create-cue");
        send(
            &mut socket,
            json!({"type":"conversation.item.deleted", "item_id":delete["item_id"]}),
        )
        .await;
        assert!(
            tokio::time::timeout(Duration::from_millis(50), socket.next())
                .await
                .is_err(),
            "an optional create refusal must not cancel or replace the user's active response"
        );
        send(
            &mut socket,
            json!({"type":"response.done", "response":{
                "id":"voice-during-create-refusal", "status":"completed", "output":[],
            }}),
        )
        .await;

        let next = receive_context_update(&mut socket).await;
        acknowledge_update(&mut socket, &next).await;
        assert_eq!(receive_audio(&mut socket).await, [21, 0, 22, 0]);
        send_input(&mut socket, "speech-after-create-refusal").await;
        send_audio_reply(
            &mut socket,
            "voice-after-create-refusal",
            "voice-after-create-refusal-item",
            "继续回答用户。",
            &[3, 0],
            None,
        )
        .await;
        await_session_close(&mut socket).await;
    });
    let (mut app, input, mut events) =
        QwenRealtimeVoiceApplication::mount(|| view! {}, text_voice_provider(&endpoint)).unwrap();
    let mut raw = events.subscribe_server_events();
    let operation = async {
        input.append_pcm16(&[11, 0, 12, 0]).await.unwrap();
        initialized_rx.await.unwrap();
        input
            .refresh_context_and_respond_with_instruction("播报一次后台任务结果。")
            .await
            .unwrap();
        assert_eq!(
            next_context_response_outcome(&mut raw).await["type"],
            "agentview.context_response_requested"
        );
        let skipped = next_context_response_outcome(&mut raw).await;
        assert_eq!(skipped["type"], "agentview.context_response_skipped");
        assert_eq!(skipped["reason"], "provider_rejected");
        let mut completed = Vec::new();
        let mut audio_received = false;
        loop {
            match events.next_event().await.unwrap() {
                QwenRealtimeAudioEvent::AudioDelta {
                    response_id, pcm16, ..
                } if response_id == "voice-after-create-refusal" => {
                    assert_eq!(pcm16, [3, 0]);
                    audio_received = true;
                }
                QwenRealtimeAudioEvent::ResponseEnded {
                    response_id,
                    status,
                    error,
                } => {
                    assert_eq!(status, QwenRealtimeResponseStatus::Completed);
                    assert!(error.is_none());
                    completed.push(response_id);
                    if completed.len() == 2 {
                        break;
                    }
                    input.append_pcm16(&[21, 0, 22, 0]).await.unwrap();
                }
                _ => {}
            }
        }
        assert_eq!(
            completed,
            ["voice-during-create-refusal", "voice-after-create-refusal"]
        );
        assert!(audio_received);
        input.finish().await.unwrap();
    };
    let (outcome, ()) =
        tokio::time::timeout(DEADLINE, async { tokio::join!(app.run(), operation) })
            .await
            .unwrap();
    assert_eq!(outcome.unwrap(), ReactionOutcome::Completed);
    app.shutdown().await.unwrap();
    server.await.unwrap();
}

#[tokio::test]
async fn explicit_context_reply_waits_for_its_scoped_cue_ack_and_preserves_future_turns() {
    exercise_context_reply(ContextReplyCase::Complete).await;
}

#[tokio::test]
async fn user_speech_and_provider_refusal_skip_only_the_optional_context_reply() {
    exercise_context_reply(ContextReplyCase::UserWins).await;
    exercise_context_reply(ContextReplyCase::ProviderRejects).await;
}

#[tokio::test]
async fn proactive_cleanup_keeps_a_refused_cue_owned_until_the_existing_response_end() {
    exercise_context_reply(ContextReplyCase::UserWinsCleanupRefused).await;
    exercise_context_reply(ContextReplyCase::UserWinsCleanupRefusedTwice).await;
}

async fn exercise_context_reply(case: ContextReplyCase) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let endpoint = format!("ws://{}/api-ws/v1/realtime", listener.local_addr().unwrap());
    let (initialized_tx, initialized_rx) = oneshot::channel();
    let (cue_seen_tx, cue_seen_rx) = oneshot::channel();
    let (release_cue_tx, release_cue_rx) = oneshot::channel();
    let (user_ready_tx, user_ready_rx) = oneshot::channel();
    let server = tokio::spawn(async move {
        let mut socket = accept_session(&listener).await;
        let initial = receive(&mut socket).await;
        acknowledge_update(&mut socket, &initial).await;
        receive_repeated_instruction(&mut socket).await;
        initialized_tx.send(()).unwrap();
        let refresh = receive_context_update(&mut socket).await;
        assert!(
            tokio::time::timeout(Duration::from_millis(30), socket.next())
                .await
                .is_err()
        );
        acknowledge_update(&mut socket, &refresh).await;
        receive_repeated_instruction(&mut socket).await;
        let cue = receive(&mut socket).await;
        assert_eq!(cue["type"], "conversation.item.create");
        assert_eq!(cue["item"]["role"], "user");
        assert_eq!(cue["item"]["content"][0]["type"], "input_text");
        cue_seen_tx.send(()).unwrap();
        assert!(
            tokio::time::timeout(Duration::from_millis(50), socket.next())
                .await
                .is_err(),
            "generation must wait for the cue's own ACK"
        );
        if matches!(
            case,
            ContextReplyCase::UserWins
                | ContextReplyCase::UserWinsCleanupRefused
                | ContextReplyCase::UserWinsCleanupRefusedTwice
        ) {
            send_input(&mut socket, "new-user-race").await;
            send_audio_reply(
                &mut socket,
                "user-won",
                "user-won-item",
                "先回应用户。",
                &[2, 0],
                None,
            )
            .await;
        }
        release_cue_rx.await.unwrap();
        let mut acknowledged_cue = cue["item"].clone();
        acknowledged_cue["id"] = json!("context-cue-once");
        send(
            &mut socket,
            json!({"type":"conversation.item.created", "item":acknowledged_cue}),
        )
        .await;

        let mut removed = Vec::new();
        match case {
            ContextReplyCase::UserWins
            | ContextReplyCase::UserWinsCleanupRefused
            | ContextReplyCase::UserWinsCleanupRefusedTwice => {}
            ContextReplyCase::Complete | ContextReplyCase::ProviderRejects => {
                let generate = receive(&mut socket).await;
                assert_eq!(generate["type"], "response.create");
                assert!(generate["event_id"].is_string());
                if matches!(case, ContextReplyCase::Complete) {
                    send_audio_reply(
                        &mut socket,
                        "proactive-result",
                        "proactive-result-item",
                        "任务结果已返回。",
                        &[1, 0],
                        None,
                    )
                    .await;
                } else {
                    send(&mut socket, json!({"type":"error", "error":{
                        "type":"invalid_request_error", "code":"invalid_state", "param":"response.create",
                        "event_id":generate["event_id"], "message":"Optional generation refused"
                    }})).await;
                    let delete = receive(&mut socket).await;
                    assert_eq!(delete["type"], "conversation.item.delete");
                    assert_eq!(delete["item_id"], "context-cue-once");
                    removed.push("context-cue-once".to_owned());
                    send(
                        &mut socket,
                        json!({"type":"conversation.item.deleted", "item_id":delete["item_id"]}),
                    )
                    .await;
                }
            }
        }
        if !matches!(case, ContextReplyCase::ProviderRejects) {
            let mut refused_cue_deletes = 0;
            let refusals = if matches!(case, ContextReplyCase::UserWinsCleanupRefusedTwice) {
                2
            } else {
                1
            };
            let next = loop {
                let event = receive(&mut socket).await;
                match event["type"].as_str().unwrap() {
                    "conversation.item.delete" => {
                        if matches!(
                            case,
                            ContextReplyCase::UserWinsCleanupRefused
                                | ContextReplyCase::UserWinsCleanupRefusedTwice
                        ) && event["item_id"] == "context-cue-once"
                            && refused_cue_deletes < refusals
                        {
                            refused_cue_deletes += 1;
                            send(&mut socket, json!({"type":"error", "error":{
                                "type":"invalid_request_error", "code":"invalid_state",
                                "param":"conversation.item.delete", "message":"Cue cleanup refused once"
                            }})).await;
                            continue;
                        }
                        removed.push(event["item_id"].as_str().unwrap().to_owned());
                        send(
                            &mut socket,
                            json!({"type":"conversation.item.deleted", "item_id":event["item_id"]}),
                        )
                        .await;
                    }
                    "session.update" => break event,
                    other => panic!(
                        "one explicit context intent must not request a second reply: {other}"
                    ),
                }
            };
            acknowledge_update(&mut socket, &next).await;
            receive_repeated_instruction(&mut socket).await;
        }
        assert_eq!(
            removed
                .iter()
                .filter(|id| id.as_str() == "context-cue-once")
                .count(),
            if matches!(case, ContextReplyCase::UserWinsCleanupRefusedTwice) {
                0
            } else {
                1
            }
        );
        assert!(
            tokio::time::timeout(Duration::from_millis(50), socket.next())
                .await
                .is_err(),
            "the one-reply instruction must not be repeated on the following user Frame"
        );
        user_ready_tx.send(()).unwrap();
        assert_eq!(receive_audio(&mut socket).await, [41, 0, 42, 0]);
        send_input(&mut socket, "following-user").await;
        send_audio_reply(
            &mut socket,
            "following-user-answer",
            "following-user-item",
            "继续回答用户。",
            &[3, 0],
            None,
        )
        .await;
        await_session_close(&mut socket).await;
    });
    let provider = QwenRealtimeProvider::new(
        &endpoint,
        CREDENTIAL,
        ModelSpec::new(MODEL, 262_144).unwrap(),
    )
    .unwrap();
    let probe = RefreshProbe::default();
    let root_probe = probe.clone();
    let (mut app, input, mut events) = QwenRealtimeVoiceApplication::mount(
        move || refreshable_assistant(root_probe.clone()),
        provider,
    )
    .unwrap();
    let mut raw = events.subscribe_server_events();
    let operation = async {
        initialized_rx.await.unwrap();
        probe
            .state
            .lock()
            .unwrap()
            .as_ref()
            .unwrap()
            .set(1)
            .unwrap();
        input
            .refresh_context_and_respond_with_instruction(
                "本次服务端主动回复只简短播报当前完整结果；若有新用户请求则优先处理用户。",
            )
            .await
            .unwrap();
        cue_seen_rx.await.unwrap();
        assert_eq!(
            next_context_refresh_outcome(&mut raw).await["type"],
            "agentview.context_refresh_applied"
        );
        assert!(tokio::time::timeout(
            Duration::from_millis(50),
            next_context_response_outcome(&mut raw)
        )
        .await
        .is_err());
        release_cue_tx.send(()).unwrap();
        let outcome = next_context_response_outcome(&mut raw).await;
        assert_eq!(outcome["provider_session_id"], SESSION);
        assert_eq!(outcome.as_object().unwrap().len(), 4);
        if matches!(
            case,
            ContextReplyCase::UserWins
                | ContextReplyCase::UserWinsCleanupRefused
                | ContextReplyCase::UserWinsCleanupRefusedTwice
        ) {
            assert_eq!(outcome["type"], "agentview.context_response_skipped");
            assert_eq!(outcome["reason"], "user_turn");
        } else {
            assert_eq!(outcome["type"], "agentview.context_response_requested");
            assert_eq!(outcome["source"], "explicit_context");
            if matches!(case, ContextReplyCase::ProviderRejects) {
                let skipped = next_context_response_outcome(&mut raw).await;
                assert_eq!(skipped["type"], "agentview.context_response_skipped");
                assert_eq!(skipped["reason"], "provider_rejected");
            }
        }
        user_ready_rx.await.unwrap();
        assert_eq!(
            probe.completions.lock().unwrap().len(),
            if matches!(case, ContextReplyCase::ProviderRejects) {
                0
            } else {
                1
            }
        );
        input.append_pcm16(&[41, 0, 42, 0]).await.unwrap();
        loop {
            if matches!(events.next_event().await.unwrap(), QwenRealtimeAudioEvent::ResponseEnded { response_id, .. } if response_id == "following-user-answer")
            {
                break;
            }
        }
        input.finish().await.unwrap();
    };
    let (outcome, ()) =
        tokio::time::timeout(DEADLINE, async { tokio::join!(app.run(), operation) })
            .await
            .unwrap();
    assert_eq!(outcome.unwrap(), ReactionOutcome::Completed);
    app.shutdown().await.unwrap();
    server.await.unwrap();
}

async fn send_input(socket: &mut WebSocketStream<TcpStream>, input_id: &str) {
    send(
        socket,
        json!({
            "type": "input_audio_buffer.speech_started", "item_id": input_id,
            "audio_start_ms": 0,
        }),
    )
    .await;
    send_committed_input(socket, input_id, 100).await;
}

async fn send_committed_input(
    socket: &mut WebSocketStream<TcpStream>,
    input_id: &str,
    audio_end_ms: u64,
) {
    for event in [
        json!({
            "type": "input_audio_buffer.speech_stopped", "item_id": input_id,
            "audio_end_ms": audio_end_ms,
        }),
        json!({"type": "input_audio_buffer.committed", "item_id": input_id}),
        json!({
            "type": "conversation.item.created",
            "item": {
                "id": input_id, "type": "message", "role": "user", "status": "completed",
                "content": [{"type": "input_audio"}],
            },
        }),
        json!({
            "type": "conversation.item.input_audio_transcription.completed",
            "item_id": input_id, "content_index": 0, "transcript": "请回答。",
        }),
    ] {
        send(socket, event).await;
    }
}

async fn accept_session(listener: &TcpListener) -> WebSocketStream<TcpStream> {
    let (stream, _) = tokio::time::timeout(DEADLINE, listener.accept())
        .await
        .unwrap()
        .unwrap();
    let mut socket = accept_hdr_async(stream, |request: &Request, response: Response| {
        assert_eq!(request.uri().path(), "/api-ws/v1/realtime");
        assert_eq!(
            request.uri().query(),
            Some(format!("model={MODEL}").as_str())
        );
        assert_eq!(
            request.headers()["authorization"],
            format!("Bearer {CREDENTIAL}")
        );
        Ok(response)
    })
    .await
    .unwrap();
    send(
        &mut socket,
        json!({
            "type": "session.created",
            "session": {"id": SESSION, "model": MODEL, "modalities": ["text", "audio"]},
        }),
    )
    .await;
    socket
}

async fn await_session_close(socket: &mut WebSocketStream<TcpStream>) {
    loop {
        let message = tokio::time::timeout(DEADLINE, socket.next())
            .await
            .expect("finishing the application should close the provider socket");
        match message {
            Some(Ok(Message::Text(text))) => {
                let event: Value = serde_json::from_str(text.as_str()).unwrap();
                match event["type"].as_str().unwrap() {
                    "session.update" => acknowledge_update(socket, &event).await,
                    "conversation.item.create" => acknowledge_item(socket, &event).await,
                    "conversation.item.delete" => {
                        assert_ne!(
                            event["item_id"], "context-cue-once",
                            "a second refused cue cleanup must not create later retry work"
                        );
                        send(
                            socket,
                            json!({"type":"conversation.item.deleted", "item_id":event["item_id"]}),
                        )
                        .await
                    }
                    other => panic!("unexpected client turn command after speech, got {other}"),
                }
            }
            Some(Ok(Message::Ping(payload))) => socket.send(Message::Pong(payload)).await.unwrap(),
            Some(Ok(Message::Close(_))) | None => break,
            other => panic!("unexpected shutdown message {other:?}"),
        }
    }
}

async fn send_audio_reply(
    socket: &mut WebSocketStream<TcpStream>,
    response_id: &str,
    item_id: &str,
    transcript: &str,
    pcm16: &[u8],
    mut local_render: Option<oneshot::Receiver<()>>,
) {
    let item = json!({
        "id": item_id, "object": "realtime.item", "type": "message",
        "status": "completed", "role": "assistant",
        "content": [{"type": "audio", "transcript": transcript}],
    });
    for event in [
        json!({
            "type": "response.created",
            "response": {"id": response_id, "status": "in_progress", "output": []},
        }),
        json!({
            "type": "response.output_item.added", "response_id": response_id, "output_index": 0,
            "item": {
                "id": item_id, "object": "realtime.item", "type": "message",
                "status": "in_progress", "role": "assistant", "content": [],
            },
        }),
        json!({
            "type": "response.content_part.added", "response_id": response_id,
            "item_id": item_id, "output_index": 0, "content_index": 0,
            "part": {"type": "audio", "text": ""},
        }),
        json!({
            "type": "response.audio_transcript.delta", "response_id": response_id,
            "item_id": item_id, "output_index": 0, "content_index": 0, "delta": transcript,
        }),
        json!({
            "type": "response.audio.delta", "response_id": response_id,
            "item_id": item_id, "output_index": 0, "content_index": 0,
            "delta": STANDARD.encode(pcm16),
        }),
        json!({
            "type": "response.audio_transcript.done", "response_id": response_id,
            "item_id": item_id, "output_index": 0, "content_index": 0, "transcript": transcript,
        }),
        json!({
            "type": "response.audio.done", "response_id": response_id,
            "item_id": item_id, "output_index": 0, "content_index": 0,
        }),
        json!({
            "type": "response.content_part.done", "response_id": response_id,
            "item_id": item_id, "output_index": 0, "content_index": 0,
            "part": {"type": "audio", "text": transcript},
        }),
        json!({
            "type": "response.output_item.done", "response_id": response_id,
            "output_index": 0, "item": item,
        }),
        json!({
            "type": "response.done",
            "response": {
                "id": response_id, "object": "realtime.response", "status": "completed",
                "modalities": ["text", "audio"], "output": [item],
            },
        }),
    ] {
        if event["type"] == "response.done" {
            assert!(
                tokio::time::timeout(Duration::from_millis(50), socket.next())
                    .await
                    .is_err(),
                "rendering changed Components must wait for response.done before handing off a Frame"
            );
        }
        let started = event["type"] == "response.created";
        send(socket, event).await;
        if started {
            if let Some(rendered) = local_render.take() {
                tokio::time::timeout(DEADLINE, rendered)
                    .await
                    .expect("Signal writes should render while the response is active")
                    .unwrap();
                assert!(
                    tokio::time::timeout(Duration::from_millis(50), socket.next())
                        .await
                        .is_err(),
                    "a local render must preserve the response.done Frame boundary"
                );
            }
        }
    }
}

async fn send_tool_reply(socket: &mut WebSocketStream<TcpStream>) {
    send(
        socket,
        json!({
            "type": "response.created",
            "response": {"id": "response_status", "status": "in_progress", "output": []},
        }),
    )
    .await;
    finish_tool_reply(socket).await;
}

#[tokio::test]
async fn context_only_native_receipts_keep_microphone_live_without_creating_speech() {
    for formal_text in [false, true] {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let endpoint = format!("ws://{}/api-ws/v1/realtime", listener.local_addr().unwrap());
        let (ready_tx, ready_rx) = oneshot::channel();
        let (receipt_tx, receipt_rx) = oneshot::channel();
        let (pcm_tx, pcm_rx) = oneshot::channel();
        let peer = tokio::spawn(async move {
            let mut socket = accept_session(&listener).await;
            let initial = receive(&mut socket).await;
            acknowledge_update(&mut socket, &initial).await;
            receive_repeated_instruction(&mut socket).await;
            ready_tx.send(()).unwrap();
            if formal_text {
                let input = receive_user_text(&mut socket).await;
                acknowledge_item(&mut socket, &input).await;
                assert_eq!(receive(&mut socket).await["type"], "response.create");
            } else {
                send_input(&mut socket, "document-request").await;
            }
            send_tool_reply(&mut socket).await;
            let next = receive_context_update(&mut socket).await;
            acknowledge_update(&mut socket, &next).await;
            let receipt = receive(&mut socket).await;
            assert_eq!(receipt["item"]["type"], "function_call_output");
            assert_eq!(receipt["item"]["call_id"], "call_status");
            assert_eq!(
                serde_json::from_str::<Value>(receipt["item"]["output"].as_str().unwrap()).unwrap(),
                json!({"generation":0})
            );
            assert!(
                tokio::time::timeout(Duration::from_millis(25), socket.next())
                    .await
                    .is_err()
            );
            acknowledge_item(&mut socket, &receipt).await;
            receive_repeated_instruction(&mut socket).await;
            assert!(
                tokio::time::timeout(Duration::from_millis(40), socket.next())
                    .await
                    .is_err(),
                "context-only receipt must not create or cancel a response"
            );
            receipt_tx.send(()).unwrap();
            // The same admitted microphone remains available after the silent
            // receipt; the following actual user turn still answers normally.
            assert_eq!(receive_audio(&mut socket).await, [11, 0, 12, 0]);
            pcm_tx.send(()).unwrap();
            send_input(&mut socket, "next-user-input").await;
            send_audio_reply(
                &mut socket,
                "after-document",
                "after-document-answer",
                "继续回答新问题。",
                &[1, 0],
                None,
            )
            .await;
            await_session_close(&mut socket).await;
        });
        let probe = RefreshProbe::default();
        let root = probe.clone();
        let provider = text_voice_provider(&endpoint).with_context_only_tools(["report_status"]);
        let (mut application, input, mut events) = QwenRealtimeVoiceApplication::mount(
            move || refreshable_assistant(root.clone()),
            provider,
        )
        .unwrap();
        let operation = async {
            ready_rx.await.unwrap();
            let turn = if formal_text {
                Some(
                    input
                        .submit_text_with_correlation("document", "把文稿交付微信")
                        .await
                        .unwrap(),
                )
            } else {
                None
            };
            receipt_rx.await.unwrap();
            if let Some(turn) = turn {
                let completed = tokio::time::timeout(DEADLINE, turn.completed())
                    .await
                    .unwrap()
                    .unwrap();
                assert_eq!(completed.response_id, "response_status");
                assert!(completed.text.is_empty());
                assert_eq!(completed.status, QwenRealtimeResponseStatus::Completed);
            }
            input.append_pcm16(&[11, 0, 12, 0]).await.unwrap();
            pcm_rx.await.unwrap();
            loop {
                if matches!(events.next_event().await.unwrap(),QwenRealtimeAudioEvent::ResponseEnded{response_id,..} if response_id=="after-document")
                {
                    break;
                }
            }
            input.finish().await.unwrap();
        };
        let (outcome, ()) = tokio::time::timeout(DEADLINE, async {
            tokio::join!(application.run(), operation)
        })
        .await
        .unwrap();
        assert_eq!(outcome.unwrap(), ReactionOutcome::Completed);
        assert_eq!(probe.calls.lock().unwrap().len(), 1);
        application.shutdown().await.unwrap();
        peer.await.unwrap();
    }
}

async fn finish_tool_reply(socket: &mut WebSocketStream<TcpStream>) {
    let item = json!({
        "id": "item_status", "object": "realtime.item", "type": "function_call",
        "status": "completed", "call_id": "call_status", "name": "report_status", "arguments": "{}",
    });
    let mut added = item.clone();
    added["status"] = json!("in_progress");
    added["arguments"] = json!("");
    for event in [
        json!({
            "type": "response.output_item.added", "response_id": "response_status",
            "output_index": 0, "item": added,
        }),
        json!({
            "type": "response.function_call_arguments.done", "response_id": "response_status",
            "item_id": "item_status", "output_index": 0, "call_id": "call_status",
            "name": "report_status", "arguments": "{}",
        }),
        json!({
            "type": "response.output_item.done", "response_id": "response_status",
            "output_index": 0, "item": item,
        }),
        json!({
            "type": "response.done",
            "response": {
                "id": "response_status", "object": "realtime.response", "status": "completed",
                "modalities": ["text", "audio"], "output": [item],
            },
        }),
    ] {
        send(socket, event).await;
    }
}

#[tokio::test]
async fn proactive_cleanup_buffers_barged_in_native_calls_with_the_original_frame() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let endpoint = format!("ws://{}/api-ws/v1/realtime", listener.local_addr().unwrap());
    let (initialized_tx, initialized_rx) = oneshot::channel();
    let (cleanup_tx, cleanup_rx) = oneshot::channel();
    let (state_changed_tx, state_changed_rx) = oneshot::channel();
    let server = tokio::spawn(async move {
        let mut socket = accept_session(&listener).await;
        let initial = receive(&mut socket).await;
        acknowledge_update(&mut socket, &initial).await;
        receive_repeated_instruction(&mut socket).await;
        initialized_tx.send(()).unwrap();
        let refresh = receive_context_update(&mut socket).await;
        acknowledge_update(&mut socket, &refresh).await;
        receive_repeated_instruction(&mut socket).await;
        let cue = receive(&mut socket).await;
        assert_eq!(cue["item"]["role"], "user");
        let mut cue_item = cue["item"].clone();
        cue_item["id"] = json!("cue-proactive-interrupted");
        send(
            &mut socket,
            json!({"type":"conversation.item.created", "item":cue_item}),
        )
        .await;
        assert_eq!(receive(&mut socket).await["type"], "response.create");
        send(
            &mut socket,
            json!({"type":"response.created", "response":{
                "id":"proactive-interrupted", "status":"in_progress", "output":[]
            }}),
        )
        .await;
        assert_eq!(receive_audio(&mut socket).await, [31, 0, 32, 0]);
        send(&mut socket, json!({"type":"input_audio_buffer.speech_started", "item_id":"barge-input", "audio_start_ms":100})).await;
        send(
            &mut socket,
            json!({"type":"response.done", "response":{
                "id":"proactive-interrupted", "status":"cancelled", "output":[],
                "status_details":{"type":"cancelled", "reason":"turn_detected"}
            }}),
        )
        .await;
        let first_delete = receive(&mut socket).await;
        assert_eq!(first_delete["type"], "conversation.item.delete");
        cleanup_tx.send(()).unwrap();
        state_changed_rx.await.unwrap();
        // The already forwarded microphone input can finish an automatic reply
        // while the preceding reply's context delete is still awaiting ACK.
        // Its native call belongs to generation 1, even after a render sees 2.
        send_committed_input(&mut socket, "barge-input", 200).await;
        send_tool_reply(&mut socket).await;
        send(
            &mut socket,
            json!({"type":"conversation.item.deleted", "item_id":first_delete["item_id"]}),
        )
        .await;
        let next = receive_context_update(&mut socket).await;
        acknowledge_update(&mut socket, &next).await;
        receive_repeated_instruction(&mut socket).await;

        let continuation = receive_context_update(&mut socket).await;
        acknowledge_update(&mut socket, &continuation).await;
        let result = receive(&mut socket).await;
        assert_eq!(result["item"]["type"], "function_call_output");
        assert_eq!(result["item"]["call_id"], "call_status");
        let output: Value =
            serde_json::from_str(result["item"]["output"].as_str().unwrap()).unwrap();
        assert_eq!(
            output,
            json!({"generation":1}),
            "a barged-in call must not execute the newer Frame's closure"
        );
        acknowledge_item(&mut socket, &result).await;
        receive_repeated_instruction(&mut socket).await;
        assert_eq!(receive(&mut socket).await["type"], "response.create");
        send_audio_reply(
            &mut socket,
            "barge-answer",
            "barge-answer-item",
            "已回应用户请求。",
            &[5, 0],
            None,
        )
        .await;
        await_session_close(&mut socket).await;
    });
    let provider = QwenRealtimeProvider::new(
        &endpoint,
        CREDENTIAL,
        ModelSpec::new(MODEL, 262_144).unwrap(),
    )
    .unwrap();
    let probe = RefreshProbe::default();
    let root_probe = probe.clone();
    let (mut app, input, mut events) = QwenRealtimeVoiceApplication::mount(
        move || refreshable_assistant(root_probe.clone()),
        provider,
    )
    .unwrap();
    let operation = async {
        initialized_rx.await.unwrap();
        let state = probe.state.lock().unwrap().clone().unwrap();
        state.set(1).unwrap();
        input.refresh_context_and_respond().await.unwrap();
        loop {
            if matches!(events.next_event().await.unwrap(), QwenRealtimeAudioEvent::ResponseStarted { response_id } if response_id == "proactive-interrupted")
            {
                break;
            }
        }
        input.append_pcm16(&[31, 0, 32, 0]).await.unwrap();
        cleanup_rx.await.unwrap();
        state.set(2).unwrap();
        state_changed_tx.send(()).unwrap();
        loop {
            if matches!(events.next_event().await.unwrap(), QwenRealtimeAudioEvent::ResponseEnded { response_id, .. } if response_id == "barge-answer")
            {
                break;
            }
        }
        input.finish().await.unwrap();
    };
    let (outcome, ()) =
        tokio::time::timeout(DEADLINE, async { tokio::join!(app.run(), operation) })
            .await
            .unwrap();
    assert_eq!(outcome.unwrap(), ReactionOutcome::Completed);
    app.shutdown().await.unwrap();
    server.await.unwrap();
    let calls = probe.calls.lock().unwrap();
    assert_eq!(calls.len(), 1);
    assert_eq!(calls[0].0, 1);
    assert_eq!(
        calls[0].1.frame_revision(),
        probe.completions.lock().unwrap()[0].frame_revision()
    );
}

#[tokio::test]
async fn explicit_context_refresh_is_silent_and_keeps_a_newer_signal_write_during_ack() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let endpoint = format!("ws://{}/api-ws/v1/realtime", listener.local_addr().unwrap());
    let (initialized_tx, initialized_rx) = oneshot::channel();
    let (refresh_started_tx, refresh_started_rx) = oneshot::channel();
    let (newer_queued_tx, newer_queued_rx) = oneshot::channel();
    let (context_ready_tx, context_ready_rx) = oneshot::channel();
    let server = tokio::spawn(async move {
        let mut socket = accept_session(&listener).await;
        let initial = receive(&mut socket).await;
        acknowledge_update(&mut socket, &initial).await;
        receive_repeated_instruction(&mut socket).await;
        initialized_tx.send(()).unwrap();
        assert_eq!(receive_audio(&mut socket).await, [11, 0, 12, 0]);

        let first_refresh = receive_context_update(&mut socket).await;
        assert!(first_refresh["session"].get("turn_detection").is_none());
        refresh_started_tx.send(()).unwrap();
        newer_queued_rx.await.unwrap();
        acknowledge_update(&mut socket, &first_refresh).await;
        receive_repeated_instruction(&mut socket).await;

        let second_refresh = receive_context_update(&mut socket).await;
        acknowledge_update(&mut socket, &second_refresh).await;
        receive_repeated_instruction(&mut socket).await;
        assert!(
            tokio::time::timeout(Duration::from_millis(50), socket.next())
                .await
                .is_err(),
            "context-only Frames must leave Smart Turn waiting for real input"
        );
        context_ready_tx.send(()).unwrap();
        assert_eq!(receive_audio(&mut socket).await, [21, 0, 22, 0]);
        send_input(&mut socket, "input-refresh").await;
        send_tool_reply(&mut socket).await;

        let continuation = receive_context_update(&mut socket).await;
        acknowledge_update(&mut socket, &continuation).await;
        let result = receive(&mut socket).await;
        assert_eq!(result["item"]["type"], "function_call_output");
        assert_eq!(result["item"]["call_id"], "call_status");
        let output: Value =
            serde_json::from_str(result["item"]["output"].as_str().unwrap()).unwrap();
        assert_eq!(output, json!({"generation":2}));
        acknowledge_item(&mut socket, &result).await;
        receive_repeated_instruction(&mut socket).await;
        assert_eq!(receive(&mut socket).await["type"], "response.create");
        send_audio_reply(
            &mut socket,
            "refresh-answer",
            "refresh-answer-item",
            "结果已更新。",
            &[1, 0],
            None,
        )
        .await;
        await_session_close(&mut socket).await;
    });
    let provider = QwenRealtimeProvider::new(
        &endpoint,
        CREDENTIAL,
        ModelSpec::new(MODEL, 262_144).unwrap(),
    )
    .unwrap();
    let probe = RefreshProbe::default();
    let root_probe = probe.clone();
    let (mut app, input, mut events) = QwenRealtimeVoiceApplication::mount(
        move || refreshable_assistant(root_probe.clone()),
        provider,
    )
    .unwrap();
    let mut raw = events.subscribe_server_events();
    let operation = async {
        initialized_rx.await.unwrap();
        let state = probe.state.lock().unwrap().clone().unwrap();
        input.append_pcm16(&[11, 0, 12, 0]).await.unwrap();
        state.set(1).unwrap();
        input.refresh_context().await.unwrap();
        refresh_started_rx.await.unwrap();
        state.set(2).unwrap();
        input.refresh_context().await.unwrap();
        assert!(
            tokio::time::timeout(
                Duration::from_millis(50),
                next_context_refresh_outcome(&mut raw)
            )
            .await
            .is_err(),
            "a queued update must not claim remote application before its ACKs"
        );
        newer_queued_tx.send(()).unwrap();
        context_ready_rx.await.unwrap();
        for _ in 0..2 {
            let applied = next_context_refresh_outcome(&mut raw).await;
            assert_eq!(applied["type"], "agentview.context_refresh_applied");
            assert_eq!(applied["provider_session_id"], SESSION);
            assert!(applied["frame_revision"]
                .as_str()
                .is_some_and(|revision| !revision.is_empty()));
            let fields = applied.as_object().unwrap();
            assert_eq!(fields.len(), 3);
            assert!(
                fields.keys().all(|field| matches!(
                    field.as_str(),
                    "type" | "provider_session_id" | "frame_revision"
                )),
                "delivery observations must not expose authored context or task results"
            );
        }
        assert!(
            probe.completions.lock().unwrap().is_empty(),
            "silent refresh is not a reaction completion"
        );
        input.append_pcm16(&[21, 0, 22, 0]).await.unwrap();
        loop {
            if matches!(events.next_event().await.unwrap(), QwenRealtimeAudioEvent::ResponseEnded { response_id, .. } if response_id == "refresh-answer")
            {
                break;
            }
        }
        input.finish().await.unwrap();
    };
    let (outcome, ()) =
        tokio::time::timeout(DEADLINE, async { tokio::join!(app.run(), operation) })
            .await
            .unwrap();
    assert_eq!(outcome.unwrap(), ReactionOutcome::Completed);
    app.shutdown().await.unwrap();
    server.await.unwrap();
    let calls = probe.calls.lock().unwrap();
    assert_eq!(calls.len(), 1);
    assert_eq!(calls[0].0, 2);
    let completions = probe.completions.lock().unwrap();
    assert!(completions
        .iter()
        .all(|context| context.reaction_id() == calls[0].1.reaction_id()));
    assert_eq!(completions[0].frame_revision(), calls[0].1.frame_revision());
}

#[tokio::test]
async fn response_racing_a_context_update_keeps_the_prior_frames_native_bindings() {
    exercise_context_update_race(true).await;
    exercise_context_update_race(false).await;
}

async fn exercise_context_update_race(before_update_ack: bool) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let endpoint = format!("ws://{}/api-ws/v1/realtime", listener.local_addr().unwrap());
    let (initialized_tx, initialized_rx) = oneshot::channel();
    let server = tokio::spawn(async move {
        let mut socket = accept_session(&listener).await;
        let initial = receive(&mut socket).await;
        acknowledge_update(&mut socket, &initial).await;
        receive_repeated_instruction(&mut socket).await;
        initialized_tx.send(()).unwrap();
        assert_eq!(receive_audio(&mut socket).await, [11, 0, 12, 0]);

        let refresh = receive_context_update(&mut socket).await;
        // Previously forwarded audio starts a response before the update ACK.
        // Its function call must execute the old closure, even though the new
        // Signal value has already been rendered and handed off locally.
        if before_update_ack {
            send_input(&mut socket, "input-race").await;
            send_tool_reply(&mut socket).await;
            acknowledge_update(&mut socket, &refresh).await;
            receive_repeated_instruction(&mut socket).await;
        } else {
            acknowledge_update(&mut socket, &refresh).await;
            let context = receive(&mut socket).await;
            assert_eq!(context["item"]["role"], "system");
            send_input(&mut socket, "input-race").await;
            send_tool_reply(&mut socket).await;
            acknowledge_item(&mut socket, &context).await;
        }

        let continuation = receive_context_update(&mut socket).await;
        acknowledge_update(&mut socket, &continuation).await;
        let result = receive(&mut socket).await;
        assert_eq!(result["item"]["type"], "function_call_output");
        assert_eq!(result["item"]["call_id"], "call_status");
        let output: Value =
            serde_json::from_str(result["item"]["output"].as_str().unwrap()).unwrap();
        assert_eq!(output, json!({"generation":0}));
        acknowledge_item(&mut socket, &result).await;
        receive_repeated_instruction(&mut socket).await;
        assert_eq!(receive(&mut socket).await["type"], "response.create");
        send_audio_reply(
            &mut socket,
            "race-answer",
            "race-answer-item",
            "已取得结果。",
            &[1, 0],
            None,
        )
        .await;
        await_session_close(&mut socket).await;
    });
    let provider = QwenRealtimeProvider::new(
        &endpoint,
        CREDENTIAL,
        ModelSpec::new(MODEL, 262_144).unwrap(),
    )
    .unwrap();
    let probe = RefreshProbe::default();
    let root_probe = probe.clone();
    let (mut app, input, mut events) = QwenRealtimeVoiceApplication::mount(
        move || refreshable_assistant(root_probe.clone()),
        provider,
    )
    .unwrap();
    let operation = async {
        initialized_rx.await.unwrap();
        input.append_pcm16(&[11, 0, 12, 0]).await.unwrap();
        probe
            .state
            .lock()
            .unwrap()
            .as_ref()
            .unwrap()
            .set(1)
            .unwrap();
        input.refresh_context().await.unwrap();
        loop {
            if matches!(events.next_event().await.unwrap(), QwenRealtimeAudioEvent::ResponseEnded { response_id, .. } if response_id == "race-answer")
            {
                break;
            }
        }
        input.finish().await.unwrap();
    };
    let (outcome, ()) =
        tokio::time::timeout(DEADLINE, async { tokio::join!(app.run(), operation) })
            .await
            .unwrap();
    assert_eq!(outcome.unwrap(), ReactionOutcome::Completed);
    app.shutdown().await.unwrap();
    server.await.unwrap();
    let calls = probe.calls.lock().unwrap();
    assert_eq!(calls.len(), 1);
    assert_eq!(calls[0].0, 0);
    let completions = probe.completions.lock().unwrap();
    assert_eq!(completions[0].frame_revision(), calls[0].1.frame_revision());
    assert_ne!(completions[1].frame_revision(), calls[0].1.frame_revision());
    assert!(completions
        .iter()
        .all(|context| context.reaction_id() == calls[0].1.reaction_id()));
}

#[tokio::test]
async fn refused_optional_context_commands_keep_voice_and_native_tool_results_alive() {
    exercise_refused_context(true).await;
    exercise_refused_context(false).await;
}

async fn exercise_refused_context(reject_update: bool) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let endpoint = format!("ws://{}/api-ws/v1/realtime", listener.local_addr().unwrap());
    let (initialized_tx, initialized_rx) = oneshot::channel();
    let (refused_tx, refused_rx) = oneshot::channel();
    let expected_generation = if reject_update { 0 } else { 1 };
    let server = tokio::spawn(async move {
        let mut socket = accept_session(&listener).await;
        let initial = receive(&mut socket).await;
        acknowledge_update(&mut socket, &initial).await;
        receive_repeated_instruction(&mut socket).await;
        initialized_tx.send(()).unwrap();
        let refresh = receive_context_update(&mut socket).await;
        let command = if reject_update {
            "session.update"
        } else {
            acknowledge_update(&mut socket, &refresh).await;
            let context = receive(&mut socket).await;
            assert_eq!(context["item"]["role"], "system");
            "conversation.item.create"
        };
        send(
            &mut socket,
            json!({"type":"error", "error": {
                "type":"invalid_request_error", "code":"invalid_value", "param":command,
                "message":"Optional context refused by test provider"
            }}),
        )
        .await;
        let unexpected = tokio::time::timeout(Duration::from_millis(50), socket.next()).await;
        assert!(unexpected.is_err(),
            "a refused optional context command must not generate, retry, or replace the voice session: {unexpected:?}");
        refused_tx.send(()).unwrap();
        assert_eq!(receive_audio(&mut socket).await, [31, 0, 32, 0]);
        send_input(&mut socket, "input-after-refusal").await;
        send_tool_reply(&mut socket).await;
        let continuation = receive_context_update(&mut socket).await;
        acknowledge_update(&mut socket, &continuation).await;
        let result = receive(&mut socket).await;
        assert_eq!(result["item"]["type"], "function_call_output");
        let output: Value =
            serde_json::from_str(result["item"]["output"].as_str().unwrap()).unwrap();
        assert_eq!(output, json!({"generation":expected_generation}));
        acknowledge_item(&mut socket, &result).await;
        receive_repeated_instruction(&mut socket).await;
        assert_eq!(receive(&mut socket).await["type"], "response.create");
        send_audio_reply(
            &mut socket,
            "refusal-answer",
            "refusal-answer-item",
            "语音仍可继续。",
            &[1, 0],
            None,
        )
        .await;
        await_session_close(&mut socket).await;
    });
    let provider = QwenRealtimeProvider::new(
        &endpoint,
        CREDENTIAL,
        ModelSpec::new(MODEL, 262_144).unwrap(),
    )
    .unwrap();
    let probe = RefreshProbe::default();
    let root_probe = probe.clone();
    let (mut app, input, mut events) = QwenRealtimeVoiceApplication::mount(
        move || refreshable_assistant(root_probe.clone()),
        provider,
    )
    .unwrap();
    let mut raw = events.subscribe_server_events();
    let operation = async {
        initialized_rx.await.unwrap();
        probe
            .state
            .lock()
            .unwrap()
            .as_ref()
            .unwrap()
            .set(1)
            .unwrap();
        input.refresh_context().await.unwrap();
        refused_rx.await.unwrap();
        let rejected = next_context_refresh_outcome(&mut raw).await;
        assert_eq!(rejected["type"], "agentview.context_refresh_rejected");
        assert_eq!(rejected["provider_session_id"], SESSION);
        assert_eq!(rejected["reason"], "invalid_request");
        assert_eq!(
            rejected["ack"],
            if reject_update {
                "session.updated"
            } else {
                "conversation.item.created"
            }
        );
        assert_eq!(rejected.as_object().unwrap().len(), 4);
        if !reject_update {
            let incomplete = next_context_refresh_outcome(&mut raw).await;
            assert_eq!(incomplete["type"], "agentview.context_refresh_incomplete");
            assert_eq!(incomplete["rejected_items"], 1);
            assert_eq!(incomplete.as_object().unwrap().len(), 4);
        }
        assert!(probe.completions.lock().unwrap().is_empty());
        input.append_pcm16(&[31, 0, 32, 0]).await.unwrap();
        loop {
            if matches!(events.next_event().await.unwrap(), QwenRealtimeAudioEvent::ResponseEnded { response_id, .. } if response_id == "refusal-answer")
            {
                break;
            }
        }
        input.finish().await.unwrap();
    };
    let (outcome, ()) =
        tokio::time::timeout(DEADLINE, async { tokio::join!(app.run(), operation) })
            .await
            .unwrap();
    assert_eq!(outcome.unwrap(), ReactionOutcome::Completed);
    app.shutdown().await.unwrap();
    server.await.unwrap();
    assert_eq!(probe.calls.lock().unwrap()[0].0, expected_generation);
}

#[tokio::test]
async fn smart_turn_voice_streams_two_rounds_and_refreshes_the_frame_after_response_done() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let endpoint = format!("ws://{}/api-ws/v1/realtime", listener.local_addr().unwrap());
    let (audio_queued_tx, audio_queued_rx) = oneshot::channel();
    let (local_render_tx, local_render_rx) = oneshot::channel();
    let server = tokio::spawn(async move {
        let mut socket = accept_session(&listener).await;

        let initial = receive(&mut socket).await;
        assert_eq!(initial["type"], "session.update");
        assert_eq!(
            initial["session"]["turn_detection"]["type"],
            "smart_turn_v2"
        );
        assert_ne!(
            initial["session"]["turn_detection"]["create_response"],
            false
        );
        assert_eq!(initial["session"]["tools"], json!([]));
        acknowledge_update(&mut socket, &initial).await;
        let first_instruction = receive_repeated_instruction(&mut socket).await;
        assert_eq!(receive_audio(&mut socket).await, [11, 0, 12, 0]);
        send_input(&mut socket, "input_1").await;
        send_audio_reply(
            &mut socket,
            "response_1",
            "answer_1",
            "第一句。",
            &[1, 0, 2, 0],
            Some(local_render_rx),
        )
        .await;

        let next = receive(&mut socket).await;
        assert_eq!(next["type"], "session.update");
        assert_eq!(
            next["session"]["tools"][0]["function"]["name"],
            "report_status"
        );
        audio_queued_rx.await.unwrap();
        assert!(
            tokio::time::timeout(Duration::from_millis(50), socket.next())
                .await
                .is_err()
        );
        acknowledge_update(&mut socket, &next).await;
        let second_instruction = receive_repeated_instruction(&mut socket).await;
        assert_eq!(receive_audio(&mut socket).await, [21, 0, 22, 0]);
        send_input(&mut socket, "input_2").await;
        send_tool_reply(&mut socket).await;
        let feedback_frame = receive(&mut socket).await;
        assert_eq!(feedback_frame["type"], "session.update");
        assert_eq!(feedback_frame["session"]["tools"], json!([]));
        acknowledge_update(&mut socket, &feedback_frame).await;
        let result = receive(&mut socket).await;
        assert_eq!(result["type"], "conversation.item.create");
        assert_eq!(result["item"]["type"], "function_call_output");
        assert_eq!(result["item"]["call_id"], "call_status");
        let status: Value =
            serde_json::from_str(result["item"]["output"].as_str().unwrap()).unwrap();
        assert_eq!(status, json!({"status": "ready"}));
        acknowledge_item(&mut socket, &result).await;
        let third_instruction = receive_repeated_instruction(&mut socket).await;
        assert_eq!(first_instruction, second_instruction);
        assert_eq!(second_instruction, third_instruction);
        let continuation = receive(&mut socket).await;
        assert_eq!(continuation["type"], "response.create");
        send_audio_reply(
            &mut socket,
            "response_2",
            "answer_2",
            "第二句。",
            &[3, 0, 4, 0],
            None,
        )
        .await;

        await_session_close(&mut socket).await;
    });

    let provider = QwenRealtimeProvider::new(
        &endpoint,
        CREDENTIAL,
        ModelSpec::new(MODEL, 262_144).unwrap(),
    )
    .unwrap();
    let probe = VoiceProbe::default();
    let root_probe = probe.clone();
    let (mut app, input, mut events) =
        QwenRealtimeVoiceApplication::mount(move || voice_assistant(root_probe.clone()), provider)
            .unwrap();
    let mut raw = events.subscribe_server_events();
    let operation = async {
        let mut audio_queued_tx = Some(audio_queued_tx);
        let mut local_render_tx = Some(local_render_tx);
        input.append_pcm16(&[11, 0, 12, 0]).await.unwrap();
        let mut received = Vec::new();
        for response_id in ["response_1", "response_2"] {
            loop {
                let event = tokio::time::timeout(DEADLINE, events.next_event())
                    .await
                    .expect("autonomous speech response should arrive")
                    .unwrap();
                let done = matches!(&event, QwenRealtimeAudioEvent::ResponseEnded {
                    response_id: id, status: QwenRealtimeResponseStatus::Completed, ..
                } if id == response_id);
                if matches!(&event, QwenRealtimeAudioEvent::ResponseStarted { response_id }
                    if response_id == "response_1")
                {
                    let state = probe.external_state.lock().unwrap().clone().unwrap();
                    state.set(1).unwrap();
                    input.refresh_context().await.unwrap();
                    tokio::time::timeout(DEADLINE, async {
                        loop {
                            let rendered = probe.rendered.notified();
                            tokio::pin!(rendered);
                            rendered.as_mut().enable();
                            if probe.rendered_values.lock().unwrap().contains(&1) {
                                break;
                            }
                            rendered.await;
                        }
                    })
                    .await
                    .expect("external Signal change should trigger a local render");
                    local_render_tx.take().unwrap().send(()).unwrap();
                }
                received.push(event);
                if done {
                    break;
                }
            }
            if response_id == "response_1" {
                input.append_pcm16(&[21, 0, 22, 0]).await.unwrap();
                audio_queued_tx.take().unwrap().send(()).unwrap();
                let applied = next_context_refresh_outcome(&mut raw).await;
                assert_eq!(applied["type"], "agentview.context_refresh_applied");
                assert_eq!(applied["provider_session_id"], SESSION);
                assert_eq!(applied.as_object().unwrap().len(), 3,
                    "an explicit refresh covered by the normal post-response Frame is observed without another generation request");
            }
        }
        input.finish().await.unwrap();
        received
    };
    let (outcome, received) =
        tokio::time::timeout(DEADLINE, async { tokio::join!(app.run(), operation) })
            .await
            .expect("the voice application should finish after its input closes");
    assert_eq!(outcome.unwrap(), ReactionOutcome::Completed);
    app.shutdown().await.unwrap();
    tokio::time::timeout(DEADLINE, server)
        .await
        .unwrap()
        .unwrap();
    for (response_id, expected_pcm) in [
        ("response_1", vec![1, 0, 2, 0]),
        ("response_2", vec![3, 0, 4, 0]),
    ] {
        assert!(received.iter().any(|event| matches!(event,
            QwenRealtimeAudioEvent::AudioDelta { response_id: id, pcm16, .. }
                if id == response_id && pcm16 == &expected_pcm
        )));
    }
    let texts = probe.text_frames.lock().unwrap();
    let tools = probe.tool_frames.lock().unwrap();
    let completed = probe.completed_frames.lock().unwrap();
    assert_eq!(texts.len(), 2);
    assert_eq!(tools.len(), 1);
    assert_eq!(texts[0].0, "第一句。");
    assert_eq!(texts[1].0, "第二句。");
    assert_ne!(texts[0].1, tools[0]);
    assert_ne!(tools[0], texts[1].1);
    assert_ne!(texts[0].1, texts[1].1);
    assert!(completed.len() >= 3);
    assert_eq!(texts[0].1, completed[0]);
    assert_eq!(tools[0], completed[1]);
    assert_eq!(texts[1].1, completed[2]);
    assert!(probe.rendered_values.lock().unwrap().contains(&1));
}

#[tokio::test]
async fn smart_turn_accepts_speech_after_more_than_eight_mebibytes_of_response_audio() {
    const CHUNK_BYTES: usize = 32 * 1024;
    const CHUNKS: usize = 257;
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let endpoint = format!("ws://{}/api-ws/v1/realtime", listener.local_addr().unwrap());
    let pcm = vec![3u8; CHUNK_BYTES];
    let encoded = STANDARD.encode(&pcm);
    let server = tokio::spawn(async move {
        let mut socket = accept_session(&listener).await;
        let initial = receive(&mut socket).await;
        assert_eq!(
            initial["session"]["turn_detection"]["type"],
            "smart_turn_v2"
        );
        acknowledge_update(&mut socket, &initial).await;
        assert_eq!(receive_audio(&mut socket).await, [11, 0, 12, 0]);
        send_input(&mut socket, "input_before_long_reply").await;
        for event in [
            json!({
                "type": "response.created",
                "response": {"id": "long_reply", "status": "in_progress", "output": []},
            }),
            json!({
                "type": "response.output_item.added", "response_id": "long_reply",
                "output_index": 0,
                "item": {
                    "id": "long_answer", "type": "message", "status": "in_progress",
                    "role": "assistant", "content": [],
                },
            }),
            json!({
                "type": "response.content_part.added", "response_id": "long_reply",
                "item_id": "long_answer", "output_index": 0, "content_index": 0,
                "part": {"type": "audio", "text": ""},
            }),
        ] {
            send(&mut socket, event).await;
        }
        for _ in 0..CHUNKS {
            send(
                &mut socket,
                json!({
                    "type": "response.audio.delta", "response_id": "long_reply",
                    "item_id": "long_answer", "output_index": 0, "content_index": 0,
                    "delta": encoded,
                }),
            )
            .await;
        }
        // The response stays active until the consumer receives every chunk.
        // This append proves speech still reaches the same provider socket
        // after both the PCM and Base64 wire totals have exceeded 8 MiB.
        assert_eq!(receive_audio(&mut socket).await, [31, 0, 32, 0]);
        send(
            &mut socket,
            json!({
                "type": "input_audio_buffer.speech_started", "item_id": "input_after_long_reply",
                "audio_start_ms": 200,
            }),
        )
        .await;
        send(
            &mut socket,
            json!({
                "type": "response.done",
                "response": {
                    "id": "long_reply", "status": "cancelled",
                    "status_details": {"type": "cancelled", "reason": "turn_detected"},
                    "modalities": ["text", "audio"],
                    "output": [{
                        "id": "long_answer", "type": "message", "status": "incomplete",
                        "role": "assistant", "content": [{"type": "audio", "transcript": ""}],
                    }],
                },
            }),
        )
        .await;
        let refreshed = receive_context_update(&mut socket).await;
        acknowledge_update(&mut socket, &refreshed).await;
        send_committed_input(&mut socket, "input_after_long_reply", 300).await;
        send_audio_reply(
            &mut socket,
            "reply_after_long_audio",
            "answer_after_long_audio",
            "收到，请继续。",
            &[7, 0, 8, 0],
            None,
        )
        .await;
        await_session_close(&mut socket).await;
    });

    let (mut application, input, mut events) =
        QwenRealtimeVoiceApplication::mount(|| view! {}, text_voice_provider(&endpoint)).unwrap();
    let operation = async {
        input.append_pcm16(&[11, 0, 12, 0]).await.unwrap();
        let mut received_bytes = 0;
        let mut interrupted = false;
        let mut input_committed = false;
        let mut next_reply_audio = Vec::new();
        loop {
            let event = events.next_event().await.unwrap_or_else(|fault| {
                panic!("voice stream failed after {received_bytes} PCM bytes: {fault:?}")
            });
            match event {
                QwenRealtimeAudioEvent::AudioDelta {
                    response_id, pcm16, ..
                } if response_id == "long_reply" => {
                    assert_eq!(pcm16, pcm);
                    received_bytes += pcm16.len();
                    if received_bytes == CHUNK_BYTES * CHUNKS {
                        assert!(received_bytes > 8 * 1024 * 1024);
                        input.append_pcm16(&[31, 0, 32, 0]).await.unwrap();
                    }
                }
                QwenRealtimeAudioEvent::ResponseEnded {
                    response_id,
                    status: QwenRealtimeResponseStatus::Cancelled,
                    error: None,
                } if response_id == "long_reply" => interrupted = true,
                QwenRealtimeAudioEvent::InputCommitted { item_id }
                    if item_id == "input_after_long_reply" =>
                {
                    input_committed = true
                }
                QwenRealtimeAudioEvent::AudioDelta {
                    response_id, pcm16, ..
                } if response_id == "reply_after_long_audio" => next_reply_audio.extend(pcm16),
                QwenRealtimeAudioEvent::ResponseEnded {
                    response_id,
                    status: QwenRealtimeResponseStatus::Completed,
                    error: None,
                } if response_id == "reply_after_long_audio" => break,
                _ => {}
            }
        }
        assert_eq!(received_bytes, CHUNK_BYTES * CHUNKS);
        assert!(interrupted);
        assert!(input_committed);
        assert_eq!(next_reply_audio, [7, 0, 8, 0]);
        input.finish().await.unwrap();
    };
    let (outcome, ()) = tokio::time::timeout(DEADLINE, async {
        tokio::join!(application.run(), operation)
    })
    .await
    .expect("long audio must preserve the voice application and subsequent speech");
    assert_eq!(outcome.unwrap(), ReactionOutcome::Completed);
    application.shutdown().await.unwrap();
    server.await.unwrap();
}

#[tokio::test]
async fn spoken_interruption_keeps_streaming_audio_and_continues_on_the_same_session() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let endpoint = format!("ws://{}/api-ws/v1/realtime", listener.local_addr().unwrap());
    let server = tokio::spawn(async move {
        let mut socket = accept_session(&listener).await;
        let initial = receive(&mut socket).await;
        assert_eq!(initial["type"], "session.update");
        assert_eq!(
            initial["session"]["turn_detection"]["type"],
            "smart_turn_v2"
        );
        acknowledge_update(&mut socket, &initial).await;
        assert_eq!(receive_audio(&mut socket).await, [11, 0, 12, 0]);
        send_input(&mut socket, "input_before_interrupt").await;
        for event in [
            json!({
                "type": "response.created",
                "response": {"id": "response_interrupted", "status": "in_progress", "output": []},
            }),
            json!({
                "type": "response.output_item.added", "response_id": "response_interrupted",
                "output_index": 0,
                "item": {
                    "id": "answer_interrupted", "object": "realtime.item", "type": "message",
                    "status": "in_progress", "role": "assistant", "content": [],
                },
            }),
            json!({
                "type": "response.content_part.added", "response_id": "response_interrupted",
                "item_id": "answer_interrupted", "output_index": 0, "content_index": 0,
                "part": {"type": "audio", "text": ""},
            }),
            json!({
                "type": "response.audio_transcript.delta", "response_id": "response_interrupted",
                "item_id": "answer_interrupted", "output_index": 0, "content_index": 0,
                "delta": "被打断",
            }),
            json!({
                "type": "response.audio.delta", "response_id": "response_interrupted",
                "item_id": "answer_interrupted", "output_index": 0, "content_index": 0,
                "delta": STANDARD.encode([5, 0, 6, 0]),
            }),
        ] {
            send(&mut socket, event).await;
        }

        let cancel = receive(&mut socket).await;
        assert_eq!(cancel["type"], "response.cancel");
        send(
            &mut socket,
            json!({
                "type": "error",
                "error": {
                    "type": "invalid_request_error", "code": "invalid_parameter",
                    "param": "response.cancel", "message": "Cannot cancel this automatic response.",
                },
            }),
        )
        .await;

        // The mock has not ended the response. Receiving this append proves
        // microphone audio reaches Qwen while its previous reply is active.
        assert_eq!(receive_audio(&mut socket).await, [31, 0, 32, 0]);
        send(
            &mut socket,
            json!({
                "type": "input_audio_buffer.speech_started", "item_id": "input_interrupt",
                "audio_start_ms": 200,
            }),
        )
        .await;
        send(
            &mut socket,
            json!({
                "type": "response.done",
                "response": {
                    "id": "response_interrupted", "object": "realtime.response", "status": "cancelled",
                    "status_details": {"type": "cancelled", "reason": "turn_detected"},
                    "modalities": ["text", "audio"],
                    "output": [{
                        "id": "answer_interrupted", "object": "realtime.item", "type": "message",
                        "status": "incomplete", "role": "assistant",
                        "content": [{"type": "audio", "transcript": "被打断"}],
                    }],
                },
            }),
        )
        .await;

        let refreshed = receive(&mut socket).await;
        assert_eq!(refreshed["type"], "session.update");
        acknowledge_update(&mut socket, &refreshed).await;
        send_committed_input(&mut socket, "input_interrupt", 300).await;
        send_audio_reply(
            &mut socket,
            "response_after_interrupt",
            "answer_after_interrupt",
            "收到，请继续。",
            &[7, 0, 8, 0],
            None,
        )
        .await;
        await_session_close(&mut socket).await;
    });

    let provider = QwenRealtimeProvider::new(
        &endpoint,
        CREDENTIAL,
        ModelSpec::new(MODEL, 262_144).unwrap(),
    )
    .unwrap();
    let probe = VoiceProbe::default();
    let root_probe = probe.clone();
    let (mut app, input, mut events) = QwenRealtimeVoiceApplication::mount(
        move || interruptible_voice_assistant(root_probe.clone()),
        provider,
    )
    .unwrap();
    let operation = async {
        input.append_pcm16(&[11, 0, 12, 0]).await.unwrap();
        let mut received = Vec::new();
        let mut interruption_sent = false;
        loop {
            let event = tokio::time::timeout(DEADLINE, events.next_event())
                .await
                .expect("spoken interruption should preserve the voice event stream")
                .unwrap();
            if !interruption_sent
                && matches!(&event, QwenRealtimeAudioEvent::AudioDelta { response_id, .. }
                    if response_id == "response_interrupted")
            {
                input
                    .interrupt("response_interrupted".to_owned())
                    .await
                    .unwrap_err();
                input.append_pcm16(&[31, 0, 32, 0]).await.unwrap();
                interruption_sent = true;
            }
            let done = matches!(&event, QwenRealtimeAudioEvent::ResponseEnded {
                response_id, status: QwenRealtimeResponseStatus::Completed, ..
            } if response_id == "response_after_interrupt");
            received.push(event);
            if done {
                break;
            }
        }
        assert!(interruption_sent);
        input.finish().await.unwrap();
        received
    };
    let (outcome, received) =
        tokio::time::timeout(DEADLINE, async { tokio::join!(app.run(), operation) })
            .await
            .expect("interrupted voice session should settle after input closes");
    assert_eq!(outcome.unwrap(), ReactionOutcome::Completed);
    app.shutdown().await.unwrap();
    tokio::time::timeout(DEADLINE, server)
        .await
        .unwrap()
        .unwrap();
    assert!(received.iter().any(|event| matches!(event,
        QwenRealtimeAudioEvent::ResponseEnded {
            response_id, status: QwenRealtimeResponseStatus::Cancelled, error: None,
        } if response_id == "response_interrupted"
    )));
    assert!(received.iter().any(|event| matches!(event,
        QwenRealtimeAudioEvent::AudioDelta { response_id, pcm16, .. }
            if response_id == "response_after_interrupt" && pcm16 == &[7, 0, 8, 0]
    )));
    let texts = probe.text_frames.lock().unwrap();
    let completed = probe.completed_frames.lock().unwrap();
    assert_eq!(texts.len(), 1);
    assert_eq!(texts[0].0, "收到，请继续。");
    assert!(completed.len() >= 2);
    assert_ne!(completed[0], completed[1]);
    assert_eq!(texts[0].1, completed[1]);
}

#[tokio::test]
async fn proactive_notifications_wait_for_the_next_frame_and_keep_streaming_microphone_audio() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let endpoint = format!("ws://{}/api-ws/v1/realtime", listener.local_addr().unwrap());
    let server = tokio::spawn(async move {
        let mut socket = accept_session(&listener).await;
        let update = receive(&mut socket).await;
        assert_eq!(update["type"], "session.update");
        acknowledge_update(&mut socket, &update).await;
        let first_notice = receive(&mut socket).await;
        assert_eq!(first_notice["type"], "conversation.item.create");
        assert_eq!(first_notice["item"]["role"], "user");
        let first_item = first_notice["item"]["id"].as_str().unwrap().to_owned();
        assert_eq!(receive_audio(&mut socket).await, [21, 0, 22, 0]);
        send(
            &mut socket,
            json!({"type":"conversation.item.created",
            "item":{"id":"unrelated-item", "type":"message", "role":"user", "content":[]}}),
        )
        .await;
        assert!(
            tokio::time::timeout(Duration::from_millis(50), socket.next())
                .await
                .is_err(),
            "the microphone remains active, but generation waits for this notice's matching ACK"
        );
        send(
            &mut socket,
            json!({"type":"conversation.item.created", "item":first_notice["item"]}),
        )
        .await;
        assert_eq!(receive(&mut socket).await["type"], "response.create");
        let answer = json!({
            "id":"greeting-item", "object":"realtime.item", "type":"message",
            "status":"completed", "role":"assistant",
            "content":[{"type":"audio", "transcript":"你好，我已经准备好了。"}],
        });
        for event in [
            json!({"type":"response.created", "response":{"id":"greeting-response", "status":"in_progress", "output":[]}}),
            json!({
                "type":"response.output_item.added", "response_id":"greeting-response", "output_index":0,
                "item":{"id":"greeting-item", "object":"realtime.item", "type":"message", "status":"in_progress", "role":"assistant", "content":[]},
            }),
            json!({
                "type":"response.content_part.added", "response_id":"greeting-response", "item_id":"greeting-item",
                "output_index":0, "content_index":0, "part":{"type":"audio", "text":""},
            }),
            json!({
                "type":"response.audio.delta", "response_id":"greeting-response", "item_id":"greeting-item",
                "output_index":0, "content_index":0, "delta":STANDARD.encode([1, 0, 2, 0]),
            }),
        ] {
            send(&mut socket, event).await;
        }
        assert_eq!(receive_audio(&mut socket).await, [31, 0, 32, 0]);
        assert!(
            tokio::time::timeout(Duration::from_millis(50), socket.next())
                .await
                .is_err(),
            "a queued notification must not cancel or overlap the current reply"
        );
        for event in [
            json!({
                "type":"response.audio_transcript.done", "response_id":"greeting-response", "item_id":"greeting-item",
                "output_index":0, "content_index":0, "transcript":"你好，我已经准备好了。",
            }),
            json!({
                "type":"response.audio.done", "response_id":"greeting-response", "item_id":"greeting-item",
                "output_index":0, "content_index":0,
            }),
            json!({
                "type":"response.content_part.done", "response_id":"greeting-response", "item_id":"greeting-item",
                "output_index":0, "content_index":0, "part":{"type":"audio", "text":"你好，我已经准备好了。"},
            }),
            json!({"type":"response.output_item.done", "response_id":"greeting-response", "output_index":0, "item":answer}),
            json!({
                "type":"response.done", "response":{"id":"greeting-response", "object":"realtime.response", "status":"completed",
                    "modalities":["text","audio"], "output":[answer]},
            }),
        ] {
            send(&mut socket, event).await;
        }
        let delete = receive(&mut socket).await;
        assert_eq!(delete["type"], "conversation.item.delete");
        assert_eq!(delete["item_id"], first_item);
        send(
            &mut socket,
            json!({"type":"conversation.item.deleted", "item_id":first_item}),
        )
        .await;
        let update = receive(&mut socket).await;
        assert_eq!(update["type"], "session.update");
        assert!(
            tokio::time::timeout(Duration::from_millis(50), socket.next())
                .await
                .is_err(),
            "the next notification must wait until the new Frame is configured"
        );
        acknowledge_update(&mut socket, &update).await;
        let notice = receive(&mut socket).await;
        assert_eq!(notice["type"], "conversation.item.create");
        assert_eq!(notice["item"]["role"], "user");
        let item_id = notice["item"]["id"].as_str().unwrap().to_owned();
        send(
            &mut socket,
            json!({"type":"conversation.item.created", "item":notice["item"]}),
        )
        .await;
        assert_eq!(receive(&mut socket).await["type"], "response.create");
        send_audio_reply(
            &mut socket,
            "notification-response",
            "notification-item",
            "你的任务已经完成。",
            &[3, 0, 4, 0],
            None,
        )
        .await;
        let delete = receive(&mut socket).await;
        assert_eq!(delete["type"], "conversation.item.delete");
        assert_eq!(delete["item_id"], item_id);
        send(
            &mut socket,
            json!({"type":"conversation.item.deleted", "item_id":item_id}),
        )
        .await;
        let update = receive(&mut socket).await;
        assert_eq!(update["type"], "session.update");
        acknowledge_update(&mut socket, &update).await;
        await_session_close(&mut socket).await;
    });
    let provider = QwenRealtimeProvider::new(
        &endpoint,
        CREDENTIAL,
        ModelSpec::new(MODEL, 262_144).unwrap(),
    )
    .unwrap();
    let probe = VoiceProbe::default();
    let root_probe = probe.clone();
    let (mut app, input, mut events) = QwenRealtimeVoiceApplication::mount(
        move || interruptible_voice_assistant(root_probe.clone()),
        provider,
    )
    .unwrap();
    input.speak_text("你好，我已经准备好了。").await.unwrap();
    input.append_pcm16(&[21, 0, 22, 0]).await.unwrap();
    let operation = async {
        let mut ended = 0;
        while ended < 2 {
            match events.next_event().await.unwrap() {
                QwenRealtimeAudioEvent::ResponseStarted { response_id }
                    if response_id == "greeting-response" =>
                {
                    input.speak_text("你的任务已经完成。").await.unwrap();
                    input.append_pcm16(&[31, 0, 32, 0]).await.unwrap();
                }
                QwenRealtimeAudioEvent::ResponseEnded { status, .. } => {
                    assert_eq!(status, QwenRealtimeResponseStatus::Completed);
                    ended += 1;
                }
                _ => {}
            }
        }
        input.finish().await.unwrap();
    };
    let (outcome, ()) =
        tokio::time::timeout(DEADLINE, async { tokio::join!(app.run(), operation) })
            .await
            .unwrap();
    assert_eq!(outcome.unwrap(), ReactionOutcome::Completed);
    app.shutdown().await.unwrap();
    tokio::time::timeout(DEADLINE, server)
        .await
        .unwrap()
        .unwrap();
    let texts = probe.text_frames.lock().unwrap();
    assert_eq!(texts.len(), 2);
    assert_ne!(texts[0].1, texts[1].1);
}

#[tokio::test]
async fn proactive_context_response_retains_user_cue_across_native_tool_continuation() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let endpoint = format!("ws://{}/api-ws/v1/realtime", listener.local_addr().unwrap());
    let server = tokio::spawn(async move {
        let mut socket = accept_session(&listener).await;
        let initial = receive(&mut socket).await;
        acknowledge_update(&mut socket, &initial).await;
        receive_repeated_instruction(&mut socket).await;

        let cue = receive_user_text(&mut socket).await;
        let mut cue_item = cue["item"].clone();
        cue_item["id"] = json!("item_proactive_user_cue");
        send(
            &mut socket,
            json!({"type":"conversation.item.created", "item":cue_item}),
        )
        .await;
        let generate = receive(&mut socket).await;
        assert_eq!(generate["type"], "response.create");
        assert!(generate["event_id"]
            .as_str()
            .unwrap()
            .starts_with("context_response_"));

        // First proactive reply calls a native tool that requires continuation.
        send(
            &mut socket,
            json!({"type":"response.created", "response":{
                "id":"response_status", "status":"in_progress", "output":[],
            }}),
        )
        .await;
        finish_tool_reply(&mut socket).await;

        let mut user_cue_alive = true;
        let mut receipt_delivered = false;
        loop {
            let event = receive(&mut socket).await;
            match event["type"].as_str().unwrap() {
                "session.update" => acknowledge_update(&mut socket, &event).await,
                "conversation.item.delete" => {
                    assert_ne!(
                        event["item_id"], "item_proactive_user_cue",
                        "user context_cue must remain in Qwen conversation until tool continuation completes"
                    );
                    send(
                        &mut socket,
                        json!({"type":"conversation.item.deleted", "item_id":event["item_id"]}),
                    )
                    .await;
                }
                "conversation.item.create" => {
                    if event["item"]["type"] == "function_call_output" {
                        assert_eq!(event["item"]["call_id"], "call_status");
                        receipt_delivered = true;
                    }
                    acknowledge_item(&mut socket, &event).await;
                }
                "response.create" => {
                    assert!(receipt_delivered);
                    assert!(
                        user_cue_alive,
                        "Qwen rejects response.create when no user message remains in conversation"
                    );
                    break;
                }
                other => panic!("unexpected tool continuation command {other}"),
            }
        }

        // Tool continuation finishes with a plain spoken summary (no more tool calls).
        send_audio_reply(
            &mut socket,
            "response_proactive_tool_summary",
            "item_proactive_tool_summary",
            "详细清单已经整理好了。",
            &[1, 0, 2, 0],
            None,
        )
        .await;

        // Once continuation finishes without further tool calls, the deferred user cue MUST be deleted.
        let mut deleted_ids = Vec::new();
        loop {
            let event = receive(&mut socket).await;
            match event["type"].as_str().unwrap() {
                "conversation.item.delete" => {
                    let id = event["item_id"].as_str().unwrap().to_owned();
                    if id == "item_proactive_user_cue" {
                        user_cue_alive = false;
                    }
                    deleted_ids.push(id.clone());
                    send(
                        &mut socket,
                        json!({"type":"conversation.item.deleted", "item_id":id}),
                    )
                    .await;
                    if !user_cue_alive {
                        break;
                    }
                }
                other => panic!("expected cleanup delete after continuation, got {other}"),
            }
        }
        assert!(
            deleted_ids.iter().any(|id| id == "item_proactive_user_cue"),
            "deferred user context_cue must be cleaned up after continuation completes: {deleted_ids:?}"
        );
        await_session_close(&mut socket).await;
    });

    let probe = RefreshProbe::default();
    let root_probe = probe.clone();
    let (mut app, input, mut events) = QwenRealtimeVoiceApplication::mount(
        move || refreshable_assistant(root_probe.clone()),
        text_voice_provider(&endpoint),
    )
    .unwrap();
    let operation = async {
        input
            .queue_context_response("offline-shrimp-result", "汇报后台检索结果并提交结构化文稿。")
            .await
            .unwrap();
        let mut ended = 0;
        while ended < 2 {
            if let QwenRealtimeAudioEvent::ResponseEnded { status, .. } =
                events.next_event().await.unwrap()
            {
                assert_eq!(status, QwenRealtimeResponseStatus::Completed);
                ended += 1;
            }
        }
        input.finish().await.unwrap();
    };
    let (outcome, ()) =
        tokio::time::timeout(DEADLINE, async { tokio::join!(app.run(), operation) })
            .await
            .unwrap();
    assert_eq!(outcome.unwrap(), ReactionOutcome::Completed);
    app.shutdown().await.unwrap();
    tokio::time::timeout(DEADLINE, server)
        .await
        .unwrap()
        .unwrap();
}

#[tokio::test]
async fn expired_notice_acks_do_not_replace_frame_item_acks_or_interrupt_user_replies() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let endpoint = format!("ws://{}/api-ws/v1/realtime", listener.local_addr().unwrap());
    let server = tokio::spawn(async move {
        let mut socket = accept_session(&listener).await;
        let update = receive(&mut socket).await;
        acknowledge_update(&mut socket, &update).await;
        receive_repeated_instruction(&mut socket).await;
        let notice = receive(&mut socket).await;
        assert_eq!(notice["type"], "conversation.item.create");
        assert_eq!(notice["item"]["role"], "user");
        let notice_id = notice["item"]["id"].as_str().unwrap().to_owned();
        assert_eq!(receive_audio(&mut socket).await, [21, 0, 22, 0]);
        assert!(
            tokio::time::timeout(Duration::from_millis(5_100), socket.next())
                .await
                .is_err(),
            "an unacknowledged optional notice expires without generating or retrying"
        );
        send_input(&mut socket, "user_after_notice_timeout").await;
        send_audio_reply(
            &mut socket,
            "user_reply_1",
            "user_answer_1",
            "先回答用户。",
            &[1, 0, 2, 0],
            None,
        )
        .await;
        let first_delete = receive(&mut socket).await;
        assert_eq!(first_delete["type"], "conversation.item.delete");
        assert_eq!(first_delete["item_id"], "item_application_context");
        send(
            &mut socket,
            json!({"type":"conversation.item.deleted", "item_id":first_delete["item_id"]}),
        )
        .await;
        let update = receive(&mut socket).await;
        acknowledge_update(&mut socket, &update).await;
        let context = receive(&mut socket).await;
        assert_eq!(context["type"], "conversation.item.create");
        assert_eq!(context["item"]["role"], "system");
        // This expired notice ACK arrives inside the next Frame's context ACK
        // wait. It must trigger only notice cleanup, never stand in for context.
        send(
            &mut socket,
            json!({"type":"conversation.item.created", "item":notice["item"]}),
        )
        .await;
        assert!(
            tokio::time::timeout(Duration::from_millis(50), socket.next())
                .await
                .is_err()
        );
        let mut context_item = context["item"].clone();
        context_item["id"] = json!("frame_context_2");
        send(
            &mut socket,
            json!({"type":"conversation.item.created", "item":context_item}),
        )
        .await;
        let optional_delete = receive(&mut socket).await;
        assert_eq!(optional_delete["type"], "conversation.item.delete");
        assert_eq!(optional_delete["item_id"], notice_id);
        assert_eq!(receive_audio(&mut socket).await, [31, 0, 32, 0]);
        send_input(&mut socket, "second_user_input").await;
        send_audio_reply(
            &mut socket,
            "user_reply_2",
            "user_answer_2",
            "继续回答用户。",
            &[3, 0, 4, 0],
            None,
        )
        .await;
        let context_delete = receive(&mut socket).await;
        assert_eq!(context_delete["type"], "conversation.item.delete");
        assert_eq!(context_delete["item_id"], "frame_context_2");
        // The optional delete ACK is also independent of this Frame's cleanup.
        send(
            &mut socket,
            json!({"type":"conversation.item.deleted", "item_id":notice_id}),
        )
        .await;
        send(
            &mut socket,
            json!({"type":"conversation.item.deleted", "item_id":"frame_context_2"}),
        )
        .await;
        await_session_close(&mut socket).await;
    });
    let provider = QwenRealtimeProvider::new(
        &endpoint,
        CREDENTIAL,
        ModelSpec::new(MODEL, 262_144).unwrap(),
    )
    .unwrap();
    let probe = VoiceProbe::default();
    let root_probe = probe.clone();
    let (mut app, input, mut events) = QwenRealtimeVoiceApplication::mount(
        move || {
            view! {
                #[developer(ephemeral, repeat)]
                "Use the current application state when answering."
                { interruptible_voice_assistant(root_probe.clone()) }
            }
        },
        provider,
    )
    .unwrap();
    input.speak_text("这条可选通知会超时。").await.unwrap();
    input.append_pcm16(&[21, 0, 22, 0]).await.unwrap();
    let operation = async {
        let mut ended = 0;
        while ended < 2 {
            if let QwenRealtimeAudioEvent::ResponseEnded { status, .. } =
                events.next_event().await.unwrap()
            {
                assert_eq!(status, QwenRealtimeResponseStatus::Completed);
                ended += 1;
                if ended == 1 {
                    input.append_pcm16(&[31, 0, 32, 0]).await.unwrap();
                }
            }
        }
        input.finish().await.unwrap();
    };
    let (outcome, ()) =
        tokio::time::timeout(DEADLINE, async { tokio::join!(app.run(), operation) })
            .await
            .unwrap();
    assert_eq!(outcome.unwrap(), ReactionOutcome::Completed);
    app.shutdown().await.unwrap();
    tokio::time::timeout(DEADLINE, server)
        .await
        .unwrap()
        .unwrap();
    let texts = probe.text_frames.lock().unwrap();
    assert_eq!(texts.len(), 2);
    assert_ne!(texts[0].1, texts[1].1);
}

#[tokio::test]
async fn smart_turn_cancel_rejected_replacement_preempts_without_done_ignores_late_deltas_and_continues_voice(
) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let endpoint = format!("ws://{}/api-ws/v1/realtime", listener.local_addr().unwrap());
    let server = tokio::spawn(async move {
        let mut socket = accept_session(&listener).await;
        let initial = receive(&mut socket).await;
        acknowledge_update(&mut socket, &initial).await;
        receive_repeated_instruction(&mut socket).await;

        // Round 1: Smart Turn v2 voice auto-reply `resp-auto-1` starts.
        send_input(&mut socket, "auto-voice-1").await;
        for event in [
            json!({"type":"response.created", "response":{
                "id":"resp-auto-1", "status":"in_progress", "output":[],
            }}),
            json!({"type":"response.output_item.added", "response_id":"resp-auto-1", "output_index":0,
                "item":{"id":"item-auto-1", "type":"message", "status":"in_progress", "role":"assistant", "content":[]}}),
            json!({"type":"response.audio.delta", "response_id":"resp-auto-1", "item_id":"item-auto-1",
                "output_index":0, "content_index":0, "delta":STANDARD.encode([9, 0])}),
        ] {
            send(&mut socket, event).await;
        }

        // Client probes `response.cancel`, which real Qwen Smart Turn v2 rejects
        // on voice-auto-triggered replies while continuing to stream `resp-auto-1`.
        let cancel = receive(&mut socket).await;
        assert_eq!(cancel["type"], "response.cancel");
        assert!(cancel["event_id"].is_string());
        send(
            &mut socket,
            json!({"type":"error", "error":{
                "type":"invalid_request_error", "code":"invalid_value",
                "param":"response.cancel", "event_id":cancel["event_id"],
                "message":"Conversation has no active response.",
            }}),
        )
        .await;
        // Trailing old delta arrives while preemption Frame setup is in transit.
        send(
            &mut socket,
            json!({"type":"response.audio.delta", "response_id":"resp-auto-1", "item_id":"item-auto-1",
                "output_index":0, "content_index":0, "delta":STANDARD.encode([9, 1])}),
        )
        .await;

        // Client immediately enters direct preemption: Frame refresh + cue + response.create.
        let refresh = receive_context_update(&mut socket).await;
        acknowledge_update(&mut socket, &refresh).await;
        let updated_instruction = receive_repeated_instruction(&mut socket).await;
        assert!(
            updated_instruction
                .to_string()
                .contains("Current task generation: 1"),
            "preempting Frame must carry updated Component Signal: {updated_instruction}"
        );
        let cue = receive(&mut socket).await;
        assert_eq!(cue["type"], "conversation.item.create");
        assert_eq!(cue["item"]["role"], "user");
        assert_eq!(
            cue["item"]["content"][0]["text"],
            "结合刚刚检索到的记忆直接抢占重答。"
        );
        let mut cue_item = cue["item"].clone();
        cue_item["id"] = json!("preempt-cue-1");
        send(
            &mut socket,
            json!({"type":"conversation.item.created", "item":cue_item}),
        )
        .await;
        assert_eq!(receive(&mut socket).await["type"], "response.create");

        // Real Qwen protocol fact: preempting `resp-auto-1` does NOT emit
        // `resp-auto-1`'s `response.done`; it directly emits `resp-preempt-2`'s `response.created`.
        send(
            &mut socket,
            json!({"type":"response.created", "response":{
                "id":"resp-preempt-2", "status":"in_progress", "output":[],
            }}),
        )
        .await;
        // Late residual events from preempted `resp-auto-1` must be observed and ignored.
        for residual in [
            json!({"type":"response.audio.delta", "response_id":"resp-auto-1", "item_id":"item-auto-1",
                "output_index":0, "content_index":0, "delta":STANDARD.encode([99, 99])}),
            json!({"type":"response.audio_transcript.done", "response_id":"resp-auto-1", "item_id":"item-auto-1",
                "output_index":0, "content_index":0, "transcript":"泄漏的旧回答"}),
            json!({"type":"response.output_item.done", "response_id":"resp-auto-1", "output_index":0,
                "item":{"id":"item-auto-1", "type":"message", "status":"completed", "role":"assistant",
                    "content":[{"type":"audio", "transcript":"泄漏的旧回答"}]}}),
            json!({"type":"response.done", "response":{
                "id":"resp-auto-1", "status":"completed", "output":[],
            }}),
        ] {
            send(&mut socket, residual).await;
        }

        let answer_item = json!({
            "id":"item-preempt-2", "object":"realtime.item", "type":"message",
            "status":"completed", "role":"assistant",
            "content":[{"type":"audio", "transcript":"老虎在杭州西湖动物园。"}],
        });
        for event in [
            json!({"type":"response.output_item.added", "response_id":"resp-preempt-2", "output_index":0,
                "item":{"id":"item-preempt-2", "object":"realtime.item", "type":"message",
                    "status":"in_progress", "role":"assistant", "content":[]}}),
            json!({"type":"response.content_part.added", "response_id":"resp-preempt-2",
                "item_id":"item-preempt-2", "output_index":0, "content_index":0,
                "part":{"type":"audio", "text":""}}),
            json!({"type":"response.audio_transcript.delta", "response_id":"resp-preempt-2",
                "item_id":"item-preempt-2", "output_index":0, "content_index":0,
                "delta":"老虎在杭州西湖动物园。"}),
            json!({"type":"response.audio.delta", "response_id":"resp-preempt-2",
                "item_id":"item-preempt-2", "output_index":0, "content_index":0,
                "delta":STANDARD.encode([2, 0, 3, 0])}),
            json!({"type":"response.audio_transcript.done", "response_id":"resp-preempt-2",
                "item_id":"item-preempt-2", "output_index":0, "content_index":0,
                "transcript":"老虎在杭州西湖动物园。"}),
            json!({"type":"response.audio.done", "response_id":"resp-preempt-2",
                "item_id":"item-preempt-2", "output_index":0, "content_index":0}),
            json!({"type":"response.content_part.done", "response_id":"resp-preempt-2",
                "item_id":"item-preempt-2", "output_index":0, "content_index":0,
                "part":{"type":"audio", "text":"老虎在杭州西湖动物园。"}}),
            json!({"type":"response.output_item.done", "response_id":"resp-preempt-2",
                "output_index":0, "item":answer_item}),
            json!({"type":"response.done", "response":{
                "id":"resp-preempt-2", "object":"realtime.response", "status":"completed",
                "modalities":["text", "audio"], "output":[answer_item],
            }}),
        ] {
            send(&mut socket, event).await;
        }
        let post_preempt = receive_context_update(&mut socket).await;
        acknowledge_update(&mut socket, &post_preempt).await;
        receive_repeated_instruction(&mut socket).await;

        // Round 2: Subsequent ordinary voice turn on the exact same connection.
        assert_eq!(receive_audio(&mut socket).await, [51, 0, 52, 0]);
        send_input(&mut socket, "follow-up-voice").await;
        send_audio_reply(
            &mut socket,
            "resp-followup-voice",
            "item-followup-voice",
            "后续语音一切正常。",
            &[5, 0],
            None,
        )
        .await;
        await_session_close(&mut socket).await;
    });

    let probe = RefreshProbe::default();
    let root_probe = probe.clone();
    let (mut application, input, mut events) = QwenRealtimeVoiceApplication::mount(
        move || refreshable_assistant(root_probe.clone()),
        text_voice_provider(&endpoint),
    )
    .unwrap();
    let mut raw = events.subscribe_server_events();
    let operation = async {
        loop {
            if matches!(
                events.next_event().await.unwrap(),
                QwenRealtimeAudioEvent::ResponseStarted { response_id } if response_id == "resp-auto-1"
            ) {
                break;
            }
        }
        probe
            .state
            .lock()
            .unwrap()
            .as_ref()
            .unwrap()
            .set(1)
            .unwrap();
        input
            .replace_context_response(
                "resp-auto-1".into(),
                "结合刚刚检索到的记忆直接抢占重答。".into(),
            )
            .await
            .unwrap();

        let mut saw_ended_old = false;
        let mut saw_started_new = false;
        let mut new_pcm = Vec::new();
        loop {
            match events.next_event().await.unwrap() {
                QwenRealtimeAudioEvent::ResponseEnded {
                    response_id,
                    status,
                    ..
                } if response_id == "resp-auto-1" => {
                    assert_eq!(status, QwenRealtimeResponseStatus::Cancelled);
                    assert!(
                        !saw_started_new,
                        "ResponseEnded(resp-auto-1, Cancelled) must precede ResponseStarted(resp-preempt-2)"
                    );
                    saw_ended_old = true;
                }
                QwenRealtimeAudioEvent::ResponseStarted { response_id }
                    if response_id == "resp-preempt-2" =>
                {
                    assert!(saw_ended_old);
                    saw_started_new = true;
                }
                QwenRealtimeAudioEvent::AudioDelta {
                    response_id, pcm16, ..
                } => {
                    if saw_ended_old {
                        assert_ne!(
                            response_id, "resp-auto-1",
                            "late residual audio deltas for preempted resp-auto-1 must never leak after ResponseEnded"
                        );
                    }
                    if response_id == "resp-preempt-2" {
                        new_pcm.extend(pcm16);
                    }
                }
                QwenRealtimeAudioEvent::ResponseEnded {
                    response_id,
                    status,
                    ..
                } if response_id == "resp-preempt-2" => {
                    assert_eq!(status, QwenRealtimeResponseStatus::Completed);
                    break;
                }
                _ => {}
            }
        }
        assert_eq!(new_pcm, [2, 0, 3, 0]);

        // Round 2: normal follow-up voice turn on the same connection.
        input.append_pcm16(&[51, 0, 52, 0]).await.unwrap();
        loop {
            if matches!(
                events.next_event().await.unwrap(),
                QwenRealtimeAudioEvent::ResponseEnded { response_id, status, .. }
                    if response_id == "resp-followup-voice"
                        && status == QwenRealtimeResponseStatus::Completed
            ) {
                break;
            }
        }

        // Verify structured local preemption & stale-ignore observations.
        let mut saw_preempt_obs = false;
        let mut saw_stale_obs = false;
        while let Ok(Ok(ev)) =
            tokio::time::timeout(Duration::from_millis(20), raw.next_event()).await
        {
            if ev["type"] == "agentview.response_preempted"
                && ev["preempted_response_id"] == "resp-auto-1"
                && ev["response_id"] == "resp-preempt-2"
            {
                saw_preempt_obs = true;
            }
            if ev["type"] == "agentview.stale_response_event_ignored"
                && ev["response_id"] == "resp-auto-1"
            {
                saw_stale_obs = true;
            }
        }
        assert!(saw_preempt_obs);
        assert!(saw_stale_obs);
        input.finish().await.unwrap();
    };
    let (outcome, ()) = tokio::time::timeout(DEADLINE, async {
        tokio::join!(application.run(), operation)
    })
    .await
    .unwrap();
    assert_eq!(outcome.unwrap(), ReactionOutcome::Completed);
    application.shutdown().await.unwrap();
    server.await.unwrap();
}

#[tokio::test]
async fn smart_turn_cancel_rejected_submit_text_preempts_voice_auto_reply_and_returns_new_response()
{
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let endpoint = format!("ws://{}/api-ws/v1/realtime", listener.local_addr().unwrap());
    let server = tokio::spawn(async move {
        let mut socket = accept_session(&listener).await;
        let initial = receive(&mut socket).await;
        acknowledge_update(&mut socket, &initial).await;

        // Voice auto-reply `voice-auto-old` begins streaming.
        send_input(&mut socket, "voice-auto-input").await;
        send(
            &mut socket,
            json!({"type":"response.created", "response":{
                "id":"voice-auto-old", "status":"in_progress", "output":[],
            }}),
        )
        .await;

        // `submit_text` probes `response.cancel`, which Qwen rejects on Smart Turn v2 voice reply.
        assert_eq!(
            receive(&mut socket).await,
            json!({"type":"response.cancel"})
        );
        send(
            &mut socket,
            json!({"type":"error", "error":{
                "type":"invalid_request_error", "code":"invalid_value",
                "param":"response.cancel",
                "message":"Conversation has no active response.",
            }}),
        )
        .await;

        // Client immediately preempts with user text `item.create` + `response.create`.
        let user = receive_user_text(&mut socket).await;
        assert_eq!(user["item"]["content"][0]["text"], "用文字直接抢占旧语音");
        acknowledge_item(&mut socket, &user).await;
        assert_eq!(receive(&mut socket).await["type"], "response.create");

        // Server omits `voice-auto-old` `response.done` and directly emits `text-preempt-new`.
        send(
            &mut socket,
            json!({"type":"response.created", "response":{
                "id":"text-preempt-new", "status":"in_progress", "output":[],
            }}),
        )
        .await;
        send(
            &mut socket,
            json!({"type":"response.audio.delta", "response_id":"voice-auto-old",
                "item_id":"old-item", "output_index":0, "content_index":0,
                "delta":STANDARD.encode([88, 88])}),
        )
        .await;
        let item = json!({
            "id":"text-preempt-item", "object":"realtime.item", "type":"message",
            "status":"completed", "role":"assistant",
            "content":[{"type":"audio", "transcript":"已抢占并回答文字。"}],
        });
        for event in [
            json!({"type":"response.output_item.added", "response_id":"text-preempt-new", "output_index":0,
                "item":{"id":"text-preempt-item", "object":"realtime.item", "type":"message",
                    "status":"in_progress", "role":"assistant", "content":[]}}),
            json!({"type":"response.audio_transcript.done", "response_id":"text-preempt-new",
                "item_id":"text-preempt-item", "output_index":0, "content_index":0,
                "transcript":"已抢占并回答文字。"}),
            json!({"type":"response.output_item.done", "response_id":"text-preempt-new",
                "output_index":0, "item":item}),
            json!({"type":"response.done", "response":{
                "id":"text-preempt-new", "object":"realtime.response", "status":"completed",
                "modalities":["text", "audio"], "output":[item],
            }}),
        ] {
            send(&mut socket, event).await;
        }
        let post_text = receive_context_update(&mut socket).await;
        acknowledge_update(&mut socket, &post_text).await;

        assert_eq!(receive_audio(&mut socket).await, [61, 0, 62, 0]);
        send_input(&mut socket, "voice-after-text-preempt").await;
        send_audio_reply(
            &mut socket,
            "voice-after-preempt-reply",
            "voice-after-preempt-item",
            "同一连接后续语音正常。",
            &[6, 0],
            None,
        )
        .await;
        await_session_close(&mut socket).await;
    });

    let (mut application, input, mut events) =
        QwenRealtimeVoiceApplication::mount(|| view! {}, text_voice_provider(&endpoint)).unwrap();
    let mut raw = events.subscribe_server_events();
    let operation = async {
        loop {
            if matches!(
                events.next_event().await.unwrap(),
                QwenRealtimeAudioEvent::ResponseStarted { response_id } if response_id == "voice-auto-old"
            ) {
                break;
            }
        }
        let turn = input
            .submit_text_with_correlation("wechat-preempt", "用文字直接抢占旧语音")
            .await
            .unwrap();
        assert_eq!(turn.response_id, "text-preempt-new");
        let reply = turn.completed().await.unwrap();
        assert_eq!(reply.response_id, "text-preempt-new");
        assert_eq!(reply.status, QwenRealtimeResponseStatus::Completed);
        assert_eq!(reply.text, "已抢占并回答文字。");
        assert_eq!(
            input.text_correlation_for_response("text-preempt-new"),
            Some("wechat-preempt".into())
        );

        let mut saw_cancelled_old = false;
        while let Ok(Ok(ev)) =
            tokio::time::timeout(Duration::from_millis(20), events.next_event()).await
        {
            if matches!(
                ev,
                QwenRealtimeAudioEvent::ResponseEnded {
                    ref response_id,
                    status: QwenRealtimeResponseStatus::Cancelled,
                    ..
                } if response_id == "voice-auto-old"
            ) {
                saw_cancelled_old = true;
            }
        }
        assert!(saw_cancelled_old);

        let mut saw_text_preempting = false;
        while let Ok(Ok(ev)) =
            tokio::time::timeout(Duration::from_millis(20), raw.next_event()).await
        {
            if ev["type"] == "agentview.text_response_preempting"
                && ev["response_id"] == "voice-auto-old"
            {
                saw_text_preempting = true;
            }
        }
        assert!(saw_text_preempting);

        input.append_pcm16(&[61, 0, 62, 0]).await.unwrap();
        loop {
            if matches!(
                events.next_event().await.unwrap(),
                QwenRealtimeAudioEvent::ResponseEnded { response_id, status, .. }
                    if response_id == "voice-after-preempt-reply"
                        && status == QwenRealtimeResponseStatus::Completed
            ) {
                break;
            }
        }
        input.finish().await.unwrap();
    };
    let (outcome, ()) = tokio::time::timeout(DEADLINE, async {
        tokio::join!(application.run(), operation)
    })
    .await
    .unwrap();
    assert_eq!(outcome.unwrap(), ReactionOutcome::Completed);
    application.shutdown().await.unwrap();
    server.await.unwrap();
}
