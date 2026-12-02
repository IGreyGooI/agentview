use super::*;

use axum::http::HeaderMap;
use tokio::sync::mpsc;

fn dashscope_provider(base: &str) -> AsyncOpenAiResponsesProvider {
    let mut provider = provider(base, None).without_parallel_compaction();
    provider.encoder = CodexHttpV1Encoder::new(
        CodexHttpV1Options::new(
            crate::provider::ModelSpec::new("qwen3.8-flash", 128_000).unwrap(),
            None,
            Some(CodexReasoning::none()),
            Some("test-session"),
        )
        .unwrap()
        .with_dashscope_caching(true),
    );
    provider
}

#[tokio::test]
async fn dashscope_session_caching_sends_its_header_and_continues_with_only_new_input() {
    async fn respond(
        State(requests): State<mpsc::UnboundedSender<(HeaderMap, Value)>>,
        headers: HeaderMap,
        body: axum::body::Bytes,
    ) -> impl IntoResponse {
        requests
            .send((headers, serde_json::from_slice(&body).unwrap()))
            .unwrap();
        (
            [(header::CONTENT_TYPE, "text/event-stream")],
            ark_compatible_text_sse(),
        )
    }

    let (requests, mut received) = mpsc::unbounded_channel();
    let app = Router::new()
        .route("/responses", post(respond))
        .with_state(requests);
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    let (shutdown, stopped) = oneshot::channel();
    let server = tokio::spawn(async move {
        axum::serve(listener, app)
            .with_graceful_shutdown(async move {
                let _ = stopped.await;
            })
            .await
            .unwrap();
    });
    let mut provider = dashscope_provider(&base);

    let system = crate::transcript::CanonicalInputItem::instruction(
        crate::transcript::InstructionAuthority::System,
        crate::pom_resolution::resolve_system_document(crate::pom::Document::from_raw_text(
            "Use the current state and available actions.",
        )),
    );
    let tools = ToolCatalog::new(vec!["lookup".into()]).unwrap();
    let frame = ark_frame(
        &provider.declare().unwrap(),
        1,
        Vec::new(),
        Vec::new(),
        vec![system, ark_user_input("Inspect the current state.")],
        tools.clone(),
    );
    let facts: Vec<_> = provider
        .submit(frame)
        .await
        .unwrap()
        .map(Result::unwrap)
        .collect()
        .await;
    let previous_output = facts
        .iter()
        .find_map(|fact| match fact {
            ProviderFact::TextSealed { text, phase, .. } => Some(
                crate::transcript::CanonicalInputItem::assistant_text(text.clone(), *phase),
            ),
            _ => None,
        })
        .unwrap();
    let next_input = ark_user_input("Inspect the next available action.");
    let expected_input = provider
        .encoder
        .lower_canonical_item(&next_input)
        .unwrap()
        .into_parts()
        .1;
    let next = ark_frame(
        &provider.declare().unwrap(),
        2,
        vec![previous_output],
        Vec::new(),
        vec![next_input],
        tools,
    );
    let facts: Vec<_> = provider.submit(next).await.unwrap().collect().await;
    assert!(matches!(
        facts.last(),
        Some(Ok(ProviderFact::ReactionCompleted { .. }))
    ));

    let (first_headers, first) = received.recv().await.unwrap();
    let (second_headers, second) = received.recv().await.unwrap();
    for headers in [first_headers, second_headers] {
        assert_eq!(headers["x-dashscope-session-cache"], "enable");
        assert_eq!(headers[header::AUTHORIZATION], "Bearer test-token");
    }
    for body in [&first, &second] {
        assert_eq!(body["store"], true);
        assert_eq!(body["reasoning"], json!({"effort":"none"}));
        assert!(body.get("caching").is_none());
        assert!(body.get("instructions").is_none());
    }
    assert!(first.get("previous_response_id").is_none());
    assert_eq!(first["input"][0]["role"], "system");
    assert_eq!(first["tools"][0]["name"], "lookup");
    assert_eq!(second["previous_response_id"], "resp_ark_1");
    assert_eq!(second["input"], Value::Array(expected_input));
    assert_eq!(second["tools"], first["tools"]);
    assert_eq!(second["tool_choice"], first["tool_choice"]);
    assert_eq!(second["parallel_tool_calls"], first["parallel_tool_calls"]);

    let temporary_tools = ToolCatalog::new(vec!["lookup".into()]).unwrap();
    let temporary: Value = serde_json::from_slice(
        &provider
            .encoder
            .encode_temporary_frame_request_bounded(
                &[],
                temporary_tools.definitions(),
                "resp_ark_1",
                usize::MAX,
            )
            .unwrap(),
    )
    .unwrap();
    assert_eq!(temporary["store"], false);
    assert_eq!(temporary["previous_response_id"], "resp_ark_1");
    assert_eq!(temporary["tools"], first["tools"]);
    assert_eq!(temporary["tool_choice"], first["tool_choice"]);
    assert_eq!(
        temporary["parallel_tool_calls"],
        first["parallel_tool_calls"]
    );
    provider.shutdown().await;
    let _ = shutdown.send(());
    server.await.unwrap();
}

#[tokio::test]
async fn dashscope_missing_parent_uses_existing_full_replay_recovery() {
    let error = "id:1\nevent:error\n:HTTP_STATUS/400\ndata:{\"code\":\"InvalidParameter\",\"message\":\"Not found previous_response_id: resp_ark_1.\"}\n\n";
    let (base, requests, shutdown, server) = spawn_ark_response_sequence_server(vec![
        (
            StatusCode::OK,
            "text/event-stream",
            ark_compatible_text_sse(),
        ),
        (
            StatusCode::BAD_REQUEST,
            "text/event-stream",
            error.to_owned(),
        ),
        (StatusCode::OK, "text/event-stream", completed_text_sse()),
    ])
    .await;
    let mut provider = dashscope_provider(&base);
    let initial_input = ark_user_input("Inspect the retained context.");
    let tools = ToolCatalog::new(vec!["lookup".into()]).unwrap();
    let frame = ark_frame(
        &provider.declare().unwrap(),
        1,
        Vec::new(),
        Vec::new(),
        vec![initial_input.clone()],
        tools.clone(),
    );
    let facts: Vec<_> = provider
        .submit(frame)
        .await
        .unwrap()
        .map(Result::unwrap)
        .collect()
        .await;
    let output = facts
        .iter()
        .find_map(|fact| match fact {
            ProviderFact::TextSealed { text, phase, .. } => Some(
                crate::transcript::CanonicalInputItem::assistant_text(text.clone(), *phase),
            ),
            _ => None,
        })
        .unwrap();
    let next_input = ark_user_input("Inspect the next action.");
    let accepted = provider.declare().unwrap();
    let frame = ark_frame(
        &accepted,
        2,
        vec![output.clone()],
        Vec::new(),
        vec![next_input.clone()],
        tools.clone(),
    );
    let failed: Vec<_> = provider.submit(frame).await.unwrap().collect().await;
    let [Err(fault)] = failed.as_slice() else {
        panic!("missing parent did not yield one fault: {failed:?}");
    };
    assert_eq!(fault.kind(), ReactionPortFaultKind::Retryable);
    assert_eq!(fault.reason(), ReactionPortFaultReason::UpstreamRejected);
    let recovery = provider.declare().unwrap();
    assert!(
        matches!(recovery.continuity(), TargetContinuity::FullRequired { epoch }
        if *epoch > accepted.continuity().epoch())
    );
    let frame = ark_frame(
        &recovery,
        3,
        vec![initial_input, output, next_input],
        Vec::new(),
        Vec::new(),
        tools,
    );
    let facts: Vec<_> = provider.submit(frame).await.unwrap().collect().await;
    assert!(matches!(
        facts.last(),
        Some(Ok(ProviderFact::ReactionCompleted { .. }))
    ));
    {
        let requests = requests.lock().unwrap();
        assert_eq!(requests.len(), 3);
        assert_eq!(requests[1]["previous_response_id"], "resp_ark_1");
        assert!(requests[2].get("previous_response_id").is_none());
        assert_eq!(requests[2]["input"].as_array().unwrap().len(), 3);
        assert!(requests[2].get("caching").is_none());
        assert_eq!(requests[2]["store"], true);
    }
    provider.shutdown().await;
    let _ = shutdown.send(());
    server.await.unwrap();
}

#[tokio::test]
async fn dashscope_missing_parent_classifier_matches_only_its_exact_cursor_error() {
    let error = |code: &str, message: &str| {
        format!(
            "event:error\ndata:{}\n\n",
            json!({"code":code,"message":message})
        )
    };
    let missing = error(
        "InvalidParameter",
        "Not found previous_response_id: resp_1.",
    );
    assert!(super::super::missing_cached_response(missing.as_bytes(), Some("resp_1")).await);
    for (body, parent) in [
        (missing.clone(), None),
        (missing.clone(), Some("resp_other")),
        (
            error("InvalidParameter", "Invalid previous_response_id format."),
            Some("resp_1"),
        ),
        (
            error("OtherError", "Not found previous_response_id: resp_1."),
            Some("resp_1"),
        ),
    ] {
        assert!(!super::super::missing_cached_response(body.as_bytes(), parent).await);
    }
}
