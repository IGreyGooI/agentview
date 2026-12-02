use super::*;

use axum::http::HeaderMap;
use tokio::sync::mpsc;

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
    let mut provider = provider(&base, None).without_parallel_compaction();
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
    assert!(second.get("tools").is_none());
    assert!(second.get("tool_choice").is_none());
    assert!(second.get("parallel_tool_calls").is_none());
    provider.shutdown().await;
    let _ = shutdown.send(());
    server.await.unwrap();
}
