const CLIENT_SETUP: &str =
    r#"{"setup":{"model":"projects/p/locations/l/publishers/google/models/gemini-live"}}"#;
const SERVER_SETUP: &str =
    r#"{"setup":{"model":"projects/p/locations/l/publishers/google/models/gemini-server"}}"#;

fn server_frame(model_path: &str) -> String {
    format!(r#"{{"setup":{{"model":"{model_path}"}}}}"#)
}

#[tokio::test]
async fn vertex_client_setup_sets_the_hyphenated_provider() {
    let harness = Harness::new();
    harness.client.push_text(CLIENT_SETUP);
    harness.client.push_disconnect();
    harness.run(&vertex_args()).await.unwrap();
    let state = harness.state();
    assert_eq!(state.model, "gemini-live");
    let details = harness.details();
    assert_eq!(
        details.get("model"),
        Some(&Json::Text("gemini-live".to_owned()))
    );
    assert_eq!(
        details.get("custom_llm_provider"),
        Some(&Json::Text("vertex_ai".to_owned()))
    );
    assert_eq!(harness.upstream.sent_text(), vec![CLIENT_SETUP.to_owned()]);
    harness.queue.run().await;
    let capture = harness.normalizer.capture();
    assert_eq!(
        capture.kwargs.entries.get("model"),
        Some(&Json::Text("gemini-live".to_owned()))
    );
    assert_eq!(
        capture.kwargs.entries.get("custom_llm_provider"),
        Some(&Json::Text("vertex_ai-language-models".to_owned()))
    );
    assert_eq!(capture.call_log_model, "gemini-live");
    assert_eq!(
        capture.call_details.get("custom_llm_provider"),
        Some(&Json::Text("vertex_ai".to_owned()))
    );
}

#[tokio::test]
async fn vertex_rewriter_changes_the_forwarded_frame_and_the_read_model() {
    let harness = Harness::new();
    harness.client.push_text(CLIENT_SETUP);
    harness.client.push_disconnect();
    let mut request = vertex_args();
    let rewriter: Arc<dyn Fn(&str) -> String + Send + Sync> =
        Arc::new(|model: &str| model.replace("gemini-live", "gemini-rewritten"));
    request.setup_model_rewriter = Some(rewriter);
    harness.run(&request).await.unwrap();
    assert_eq!(harness.state().model, "gemini-rewritten");
    let forwarded = harness.upstream.sent_text();
    assert_eq!(
        serde_json::from_str::<Json>(&forwarded[0]).unwrap(),
        json(
            r#"{"setup":{"model":"projects/p/locations/l/publishers/google/models/gemini-rewritten"}}"#
        )
    );
}

#[tokio::test]
async fn vertex_setup_without_a_model_field_is_not_read() {
    let harness = Harness::new();
    harness.client.push_text(r#"{"setup":{"config":{}}}"#);
    harness.client.push_disconnect();
    harness.run(&vertex_args()).await.unwrap();
    assert_eq!(harness.state().model, "unknown");
}

#[tokio::test]
async fn vertex_client_message_without_setup_is_not_read() {
    let harness = Harness::new();
    harness.client.push_text(r#"{"realtimeInput":{}}"#);
    harness.client.push_disconnect();
    harness.run(&vertex_args()).await.unwrap();
    assert_eq!(harness.state().model, "unknown");
}

#[tokio::test]
async fn vertex_client_message_not_json_is_still_forwarded() {
    let harness = Harness::new();
    harness.client.push_text("not json");
    harness.client.push_disconnect();
    harness.run(&vertex_args()).await.unwrap();
    assert_eq!(harness.state().model, "unknown");
    assert_eq!(harness.upstream.sent_text(), vec!["not json".to_owned()]);
}

#[tokio::test]
async fn vertex_model_path_without_a_models_segment_is_not_read() {
    let harness = Harness::new();
    harness
        .client
        .push_text(r#"{"setup":{"model":"gemini-live"}}"#);
    harness.client.push_disconnect();
    harness.run(&vertex_args()).await.unwrap();
    assert_eq!(harness.state().model, "unknown");
}

#[tokio::test]
async fn vertex_server_setup_sets_the_underscore_provider() {
    let harness = Harness::new();
    harness.upstream.push_text(SERVER_SETUP);
    harness.upstream.push_text(r#"{"serverContent":{}}"#);
    harness.upstream.push_close(None);
    harness.run(&vertex_args()).await.unwrap();
    assert_eq!(harness.state().model, "gemini-server");
    let details = harness.details();
    assert_eq!(
        details.get("custom_llm_provider"),
        Some(&Json::Text("vertex_ai_language_models".to_owned()))
    );
    assert_eq!(harness.client.sent_text().len(), 2);
    harness.queue.run().await;
    let capture = harness.normalizer.capture();
    assert_eq!(
        capture.kwargs.entries.get("custom_llm_provider"),
        Some(&Json::Text("vertex_ai_language_models".to_owned()))
    );
    assert_eq!(
        as_json(&capture.response_body),
        json(r#"[{"serverContent":{}}]"#)
    );
}

#[tokio::test]
async fn vertex_server_first_frame_without_a_model_is_consumed() {
    let harness = Harness::new();
    harness.upstream.push_text(r#"{"setup":{"config":{}}}"#);
    harness.upstream.push_text(r#"{"serverContent":1}"#);
    harness.upstream.push_close(None);
    harness.run(&vertex_args()).await.unwrap();
    assert_eq!(harness.state().model, "unknown");
    harness.queue.run().await;
    let capture = harness.normalizer.capture();
    assert_eq!(
        as_json(&capture.response_body),
        json(r#"[{"serverContent":1}]"#)
    );
}

#[tokio::test]
async fn vertex_leading_non_json_frames_do_not_use_the_setup_slot() {
    let harness = Harness::new();
    harness.upstream.push_binary(b"\x00\x01");
    harness.upstream.push_text("not json");
    harness.upstream.push_text(&server_frame(
        "projects/p/locations/l/publishers/google/models/gemini-server",
    ));
    harness.upstream.push_text(r#"{"serverContent":{}}"#);
    harness.upstream.push_close(None);
    harness.run(&vertex_args()).await.unwrap();
    assert_eq!(harness.state().model, "gemini-server");
    harness.queue.run().await;
    let capture = harness.normalizer.capture();
    assert_eq!(
        as_json(&capture.response_body),
        json(r#"[{"serverContent":{}}]"#)
    );
}

#[tokio::test]
async fn vertex_plain_endpoint_keeps_the_setup_frame() {
    let harness = Harness::new();
    harness.upstream.push_text(SERVER_SETUP);
    harness.upstream.push_text(r#"{"second":2}"#);
    harness.upstream.push_close(None);
    harness.run(&args()).await.unwrap();
    assert_eq!(harness.state().model, "unknown");
    harness.queue.run().await;
    let capture = harness.normalizer.capture();
    assert_eq!(
        as_json(&capture.response_body),
        json(
            r#"[{"setup":{"model":"projects/p/locations/l/publishers/google/models/gemini-server"}},{"second":2}]"#
        )
    );
}

#[tokio::test]
async fn vertex_server_model_wins_over_the_client_model() {
    let harness = Harness::new();
    harness.client.push_text(CLIENT_SETUP);
    harness.upstream.push_text(SERVER_SETUP);
    harness.upstream.push_close(None);
    harness.run(&vertex_args()).await.unwrap();
    assert_eq!(harness.state().model, "gemini-server");
    let details = harness.details();
    assert_eq!(
        details.get("custom_llm_provider"),
        Some(&Json::Text("vertex_ai_language_models".to_owned()))
    );
}
