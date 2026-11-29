#[tokio::test]
async fn setup_logs_then_hooks_then_connects() {
    let harness = Harness::new();
    harness.upstream.push_close(None);
    harness.run(&args()).await.unwrap();
    assert_eq!(
        harness.events(),
        vec![
            "accept", "logging", "pre", "connect", "submit", "bind", "success"
        ]
    );
}

#[tokio::test]
async fn setup_logging_spec_is_the_websocket_one() {
    let harness = Harness::new();
    harness.upstream.push_close(None);
    harness.run(&args()).await.unwrap();
    let spec = harness.spec();
    assert_eq!(spec.model, "unknown");
    assert_eq!(spec.message, "WebSocket connection");
    assert!(spec.stream);
    assert_eq!(spec.call_type, "pass_through_endpoint");
    assert_eq!(spec.function_id, "websocket_passthrough");
    assert_eq!(Uuid::parse_str(&spec.call_id).unwrap().get_version_num(), 4);
}

#[tokio::test]
async fn setup_pre_call_hook_sees_the_logging_state() {
    let harness = Harness::new();
    harness.upstream.push_close(None);
    harness.run(&args()).await.unwrap();
    let spec = harness.spec();
    let view = harness.hooks.view();
    assert!(view.body.is_empty());
    assert_eq!(view.call_type, "pass_through_endpoint");
    assert_eq!(view.endpoint_type, EndpointType::Generic);
    assert_eq!(view.user_id.as_deref(), Some("user-1"));
    assert_eq!(view.logging_model.as_deref(), Some("unknown"));
    assert_eq!(view.logging_stream, Some(true));
    assert_eq!(
        view.details.get("log_event_type"),
        Some(&Json::Text("pre_api_call".to_owned()))
    );
    assert_eq!(
        view.details.get("litellm_call_id"),
        Some(&Json::Text(spec.call_id.clone()))
    );
    assert_eq!(
        view.details.get("input"),
        Some(&json(
            r#"[{"role":"user","content":"WebSocket connection"}]"#
        ))
    );
    let params = object(view.details.get("litellm_params").unwrap());
    assert_eq!(params.get("api_base"), Some(&Json::Text(TARGET.to_owned())));
    let additional = object(view.details.get("additional_args").unwrap());
    assert_eq!(
        additional.get("api_base"),
        Some(&Json::Text(TARGET.to_owned()))
    );
}

#[tokio::test]
async fn setup_pre_call_hook_error_returns_precall_hook() {
    let harness = Harness::new();
    harness.hooks.fail_pre_call();
    let outcome = harness.run(&args()).await;
    match outcome {
        Err(WebSocketRelayError::PreCallHook(error)) => {
            assert_eq!(format!("{error}"), "the pass-through hook failed");
        }
        other => panic!("expected PreCallHook, got {other:?}"),
    }
    assert!(harness.client.closes().is_empty());
    assert!(harness.connector.calls().is_empty());
    assert!(!harness.hooks.failure_seen());
    assert_eq!(harness.events(), vec!["accept", "logging", "pre"]);
}

#[tokio::test]
async fn setup_team_callbacks_come_from_the_key() {
    let harness = Harness::with_auth(auth_with_callbacks());
    harness.upstream.push_close(None);
    harness.run(&args()).await.unwrap();
    let spec = harness.spec();
    assert_eq!(
        spec.team_callbacks.success_callbacks,
        Some(vec!["langfuse".to_owned()])
    );
    assert_eq!(
        spec.team_callbacks.failure_callbacks,
        Some(vec!["langfuse".to_owned()])
    );
    let kwargs = spec.team_callbacks.logging_kwargs.unwrap();
    assert_eq!(
        kwargs.get("langfuse_host"),
        Some(&Json::Text("https://key".to_owned()))
    );
}

#[tokio::test]
async fn setup_logging_state_has_the_payload_and_the_user() {
    let harness = Harness::new();
    harness.upstream.push_close(None);
    let mut request = args();
    request.cost_per_request = Some(Decimal::from(3));
    harness.run(&request).await.unwrap();
    let state = harness.state();
    assert_eq!(state.model, "unknown");
    assert_eq!(state.user.as_deref(), Some("unknown"));
    assert_eq!(state.stream, Some(true));
    assert_eq!(
        state.litellm_params.get("api_base"),
        Some(&Json::Text(TARGET.to_owned()))
    );
    let details = harness.details();
    let payload = object(details.get("passthrough_logging_payload").unwrap());
    assert_eq!(payload.get("url"), Some(&Json::Text(TARGET.to_owned())));
    assert_eq!(
        payload.get("request_method"),
        Some(&Json::Text("WEBSOCKET".to_owned()))
    );
    assert_eq!(payload.get("request_body"), Some(&json("{}")));
    assert_eq!(payload.get("response_body"), Some(&Json::Null));
    assert_eq!(payload.get("cost_per_request"), Some(&json("3")));
}

#[tokio::test]
async fn setup_kwargs_stamp_the_budget_keys() {
    let harness = Harness::new();
    harness.upstream.push_close(None);
    harness.run(&args()).await.unwrap();
    harness.queue.run().await;
    let spec = harness.spec();
    let capture = harness.normalizer.capture();
    assert_eq!(
        capture.kwargs.entries.get("call_type"),
        Some(&Json::Text("pass_through_endpoint".to_owned()))
    );
    assert_eq!(
        capture.kwargs.entries.get("litellm_call_id"),
        Some(&Json::Text(spec.call_id))
    );
    let params = object(capture.kwargs.entries.get("litellm_params").unwrap());
    let request = object(params.get("proxy_server_request").unwrap());
    assert_eq!(request.get("url"), Some(&Json::Text(TARGET.to_owned())));
    assert_eq!(
        request.get("method"),
        Some(&Json::Text("WEBSOCKET".to_owned()))
    );
    assert_eq!(request.get("body"), Some(&json("{}")));
    let metadata = object(params.get("metadata").unwrap());
    assert_eq!(
        metadata.get("user_api_key_model_max_budget"),
        Some(&Json::Null)
    );
    assert_eq!(
        metadata.get("user_api_key_team_model_max_budget"),
        Some(&Json::Null)
    );
    assert_eq!(
        metadata.get("user_api_key_user_model_max_budget"),
        Some(&Json::Null)
    );
    assert_eq!(
        metadata.get("user_api_key_end_user_model_max_budget"),
        Some(&Json::Null)
    );
}
