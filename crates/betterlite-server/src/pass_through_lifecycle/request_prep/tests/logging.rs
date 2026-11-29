#[tokio::test]
async fn logobj_the_factory_spec_carries_the_function_id_and_message() {
    let harness = Harness::new();
    let prepared = harness.ok(
        &support::args(),
        &support::request(r#"{"model":"m","temperature":0}"#),
    );
    let spec = harness.spec();
    assert_eq!(PASS_THROUGH_FUNCTION_ID, "1245");
    assert_eq!(spec.function_id, PASS_THROUGH_FUNCTION_ID);
    assert_eq!(spec.call_type, "pass_through_endpoint");
    assert!(!spec.stream);
    assert_eq!(spec.call_id, prepared.call_id);
    assert_eq!(spec.model, "m");
    assert_eq!(spec.start_time, prepared.start_time);
    assert_eq!(
        serde_json::from_str::<JsonMap>(&spec.message).unwrap(),
        support::json_map(r#"{"model":"m","temperature":0}"#)
    );
}

#[tokio::test]
async fn logobj_the_factory_spec_carries_the_team_callbacks() {
    let harness = Harness::new();
    let _prepared = harness
        .prepare_auth(
            &support::args(),
            &support::request(r#"{"model":"m"}"#),
            &support::auth_with_callbacks(),
        )
        .unwrap();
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
async fn logobj_the_logging_object_carries_the_guardrails_config() {
    let harness = Harness::new();
    let config = support::json(r#"{"g":{"request_fields":["prompt"]}}"#);
    let mut args = support::args();
    args.guardrails_config = Some(config.clone());
    let prepared = harness.ok(&args, &support::request(r#"{"model":"m"}"#));
    assert_eq!(
        support::guardrails_config(&prepared.logging_obj),
        Some(config)
    );
}

#[tokio::test]
async fn logobj_the_environment_is_updated_with_the_model_and_user() {
    let harness = Harness::new();
    let prepared = harness.ok(&support::args(), &support::request(r#"{"model":"m"}"#));
    let state = support::state(&prepared.logging_obj);
    assert_eq!(state.model, "m");
    assert_eq!(state.user.as_deref(), Some("unknown"));
    assert_eq!(state.stream, Some(false));
    assert_eq!(
        state.litellm_params.get("api_base"),
        Some(&Json::Text(prepared.logging_url.clone()))
    );
    let details = support::details(&prepared.logging_obj);
    assert_eq!(details.get("model"), Some(&Json::Text("m".to_owned())));
    assert_eq!(details.get("user"), Some(&Json::Text("unknown".to_owned())));
    assert_eq!(
        details.get("call_type"),
        Some(&Json::Text("pass_through_endpoint".to_owned()))
    );
    assert_eq!(
        details.get("optional_params"),
        Some(&Json::Object(IndexMap::new()))
    );
    assert!(object(details.get("litellm_params").unwrap()).contains_key("metadata"));
}

#[tokio::test]
async fn logobj_the_provider_is_recorded_with_the_call_id() {
    let harness = Harness::new();
    let mut args = support::args();
    args.custom_llm_provider = Some("demo-provider".to_owned());
    let prepared = harness.ok(&args, &support::request(r#"{"model":"m"}"#));
    assert_eq!(
        prepared.custom_llm_provider.as_deref(),
        Some("demo-provider")
    );
    assert_eq!(
        support::state(&prepared.logging_obj)
            .custom_llm_provider
            .as_deref(),
        Some("demo-provider")
    );
    let details = support::details(&prepared.logging_obj);
    assert_eq!(
        details.get("custom_llm_provider"),
        Some(&Json::Text("demo-provider".to_owned()))
    );
    assert_eq!(
        details.get("litellm_call_id"),
        Some(&Json::Text(prepared.call_id.clone()))
    );
    assert_eq!(
        object(details.get("litellm_params").unwrap()).get("api_base"),
        Some(&Json::Text(prepared.logging_url))
    );
}

#[tokio::test]
async fn logobj_the_payload_is_recorded_in_the_call_details() {
    let harness = Harness::new();
    let prepared = harness.ok(&support::args(), &support::request(r#"{"model":"m"}"#));
    let payload = &prepared.state.payload;
    assert_eq!(
        payload.request_body,
        Some(serde_json::to_value(&prepared.body).unwrap())
    );
    assert_eq!(payload.request_method.as_deref(), Some("POST"));
    let details = support::details(&prepared.logging_obj);
    let recorded = details.get("passthrough_logging_payload").unwrap();
    assert_eq!(
        serde_json::to_value(recorded).unwrap(),
        serde_json::to_value(payload.to_json()).unwrap()
    );
}

#[tokio::test]
async fn logobj_pre_call_records_the_logging_url_and_headers() {
    let prepared = prepared_for_pre_call();
    let logging_url = "https://upstream.example/v1/chat?existing=1&page=2";
    assert_eq!(prepared.logging_url, logging_url);
    let details = support::details(&prepared.logging_obj);
    assert_eq!(
        details.get("log_event_type"),
        Some(&Json::Text("pre_api_call".to_owned()))
    );
    let additional = object(details.get("additional_args").unwrap());
    assert_eq!(
        additional.get("api_base"),
        Some(&Json::Text(logging_url.to_owned()))
    );
    let logged = object(additional.get("headers").unwrap());
    assert!(logged.contains_key("x-request"));
    assert!(logged.contains_key("x-custom"));
    assert_eq!(
        additional.get("complete_input_dict"),
        Some(&support::json(r#"{"model":"m"}"#))
    );
}

#[tokio::test]
async fn logobj_pre_call_logs_a_non_utf8_header_as_latin1_text() {
    let harness = Harness::new();
    let mut args = support::args();
    args.forward_headers = Some(true);
    let mut req = support::request(r#"{"model":"m"}"#);
    let mut request_headers = HeaderMap::new();
    request_headers.insert(
        HeaderName::from_static("x-binary"),
        HeaderValue::from_bytes(b"caf\xe9").unwrap(),
    );
    req.headers = request_headers;
    let prepared = harness.ok(&args, &req);
    let details = support::details(&prepared.logging_obj);
    let additional = object(details.get("additional_args").unwrap());
    let logged = object(additional.get("headers").unwrap());
    assert_eq!(
        logged.get("x-binary"),
        Some(&Json::Text("caf\u{e9}".to_owned()))
    );
}

#[tokio::test]
async fn logobj_pre_call_records_the_message_with_the_body() {
    let prepared = prepared_for_pre_call();
    let details = support::details(&prepared.logging_obj);
    let input = match details.get("input") {
        Some(Json::List(items)) => items.clone(),
        _ => panic!("pre_call input is not a list"),
    };
    assert_eq!(input.len(), 1);
    let message = object(&input[0]);
    assert_eq!(message.get("role"), Some(&Json::Text("user".to_owned())));
    let content = text(message.get("content").unwrap());
    assert_eq!(
        serde_json::from_str::<JsonMap>(&content).unwrap(),
        prepared.body
    );
}
