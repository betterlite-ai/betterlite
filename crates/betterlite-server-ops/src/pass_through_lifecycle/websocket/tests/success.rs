#[tokio::test]
async fn success_enqueues_one_completion_with_the_stand_in_exchange() {
    let harness = Harness::new();
    harness.upstream.push_close(None);
    harness.run(&args()).await.unwrap();
    assert_eq!(harness.queue.job_count(), 1);
    assert_eq!(harness.queue.kinds(), vec![StreamJobKind::Success]);
    assert_eq!(harness.queue.run().await, 1);
    let capture = harness.normalizer.capture();
    assert_eq!(capture.status_code, 200);
    assert_eq!(
        capture.body,
        UpstreamBodyText::Read("WebSocket connection successful".to_owned())
    );
    assert_eq!(capture.request_method, "WEBSOCKET");
    assert_eq!(capture.request_url.as_str(), TARGET);
    assert!(capture.response_headers.is_empty());
    assert!(capture.request_headers.is_empty());
    assert!(capture.request_body.is_empty());
    assert_eq!(capture.url_route, "/v1/realtime");
    assert_eq!(capture.result, "websocket_connection_successful");
    assert!(!capture.cache_hit);
    assert_eq!(capture.custom_llm_provider, None);
}

#[tokio::test]
async fn success_carries_the_relay_start_time_and_a_later_end_time() {
    let harness = Harness::new();
    harness.upstream.push_close(None);
    harness.run(&args()).await.unwrap();
    harness.queue.run().await;
    let spec = harness.spec();
    let capture = harness.normalizer.capture();
    assert_eq!(capture.start_time, spec.start_time);
    assert!(capture.end_time >= capture.start_time);
}

#[tokio::test]
async fn success_carries_the_collected_messages_and_the_payload() {
    let harness = Harness::new();
    harness.client.push_text("hello");
    harness.upstream.push_text(r#"{"a":1}"#);
    harness.upstream.push_close(None);
    harness.run(&args()).await.unwrap();
    harness.queue.run().await;
    let capture = harness.normalizer.capture();
    assert_eq!(as_json(&capture.response_body), json(r#"[{"a":1}]"#));
    let recorded = capture
        .payload
        .as_ref()
        .expect("the payload is recorded onto the object");
    let payload = object(recorded);
    assert_eq!(payload.get("response_body"), Some(&json(r#"[{"a":1}]"#)));
    assert_eq!(payload.get("url"), Some(&Json::Text(TARGET.to_owned())));
    assert_eq!(
        payload.get("request_method"),
        Some(&Json::Text("WEBSOCKET".to_owned()))
    );
}

#[tokio::test]
async fn success_call_log_is_the_websocket_call() {
    let harness = Harness::new();
    harness.upstream.push_close(None);
    harness.run(&args()).await.unwrap();
    harness.queue.run().await;
    let spec = harness.spec();
    let capture = harness.normalizer.capture();
    assert_eq!(capture.call_log_model, "unknown");
    assert_eq!(capture.call_log_stream, Some(true));
    assert_eq!(capture.call_log_id, spec.call_id);
    assert_eq!(capture.call_log_user.as_deref(), Some("unknown"));
    assert_eq!(
        capture.call_details.get("litellm_call_id"),
        Some(&Json::Text(spec.call_id))
    );
    assert_eq!(
        capture.call_details.get("log_event_type"),
        Some(&Json::Text("pre_api_call".to_owned()))
    );
    let params = object(capture.call_details.get("litellm_params").unwrap());
    assert_eq!(params.get("api_base"), Some(&Json::Text(TARGET.to_owned())));
    assert!(capture.call_log_params.contains_key("metadata"));
    assert!(capture.call_log_params.contains_key("proxy_server_request"));
    assert_eq!(
        capture.call_details.get("input"),
        Some(&json(
            r#"[{"role":"user","content":"WebSocket connection"}]"#
        ))
    );
}

#[tokio::test]
async fn success_binds_the_reservation_after_the_enqueue() {
    let harness = Harness::new();
    harness.upstream.push_close(None);
    harness.run(&args()).await.unwrap();
    assert_eq!(harness.binder.binds().len(), 1);
    assert!(harness.binder.binds()[0].contains_key("metadata"));
    let events = harness.events();
    let submitted = events.iter().position(|event| event == "submit").unwrap();
    let bound_at = events.iter().position(|event| event == "bind").unwrap();
    let hooked = events.iter().position(|event| event == "success").unwrap();
    assert!(submitted < bound_at);
    assert!(bound_at < hooked);
}

#[tokio::test]
async fn success_rejected_enqueue_binds_nothing() {
    let harness = Harness::new();
    harness.queue.reject(Rejection::QueueFull);
    harness.upstream.push_close(None);
    harness.run(&args()).await.unwrap();
    assert_eq!(harness.queue.job_count(), 0);
    assert!(harness.binder.binds().is_empty());
    assert!(harness.normalizer.captures().is_empty());
    assert!(harness.events().contains(&"success".to_owned()));
}

#[tokio::test]
async fn success_hook_gets_the_websocket_status() {
    let harness = Harness::new();
    harness.upstream.push_close(None);
    harness.run(&args()).await.unwrap();
    let call = harness.hooks.success();
    assert!(call.data.is_empty());
    assert_eq!(
        call.response,
        json(r#"{"status":"websocket_connection_successful"}"#)
    );
}

#[tokio::test]
async fn success_without_an_endpoint_uses_an_empty_route() {
    let harness = Harness::new();
    harness.upstream.push_close(None);
    let mut request = args();
    request.endpoint = None;
    harness.run(&request).await.unwrap();
    harness.queue.run().await;
    assert_eq!(harness.normalizer.capture().url_route, "");
}

#[tokio::test]
async fn success_cost_per_request_reaches_the_payload() {
    let harness = Harness::new();
    harness.upstream.push_close(None);
    let mut request = args();
    request.cost_per_request = Some(Decimal::new(15, 1));
    harness.run(&request).await.unwrap();
    harness.queue.run().await;
    let capture = harness.normalizer.capture();
    let recorded = capture
        .payload
        .as_ref()
        .expect("the payload is recorded onto the object");
    let payload = object(recorded);
    assert_eq!(payload.get("cost_per_request"), Some(&json("1.5")));
}

#[tokio::test]
async fn success_vertex_kwargs_carry_the_model_and_provider() {
    let harness = Harness::new();
    harness.client.push_text(CLIENT_SETUP);
    harness.client.push_disconnect();
    harness.run(&vertex_args()).await.unwrap();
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
    assert_eq!(capture.custom_llm_provider, None);
}
