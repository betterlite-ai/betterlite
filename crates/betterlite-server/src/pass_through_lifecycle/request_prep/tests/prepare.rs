#[tokio::test]
async fn prep_builds_the_prepared_request_from_the_request_and_args() {
    let harness = Harness::new();
    let mut args = support::args();
    args.custom_headers = support::headers(&[("x-custom", "custom")]);
    args.forward_headers = Some(true);
    let mut req = support::request(r#"{"model":"claude-3"}"#);
    req.headers = support::headers(&[("x-request", "request")]);
    let prepared = harness.ok(&args, &req);
    Uuid::parse_str(&prepared.call_id).unwrap();
    assert_eq!(prepared.url, Url::parse(&args.target).unwrap());
    assert_eq!(prepared.logging_url, args.target);
    assert_eq!(
        support::header_text(&prepared.upstream_headers, "x-request").as_deref(),
        Some("request")
    );
    assert_eq!(
        support::header_text(&prepared.upstream_headers, "x-custom").as_deref(),
        Some("custom")
    );
    assert_eq!(prepared.endpoint_type, EndpointType::Anthropic);
    assert!(!prepared.is_multipart);
    assert_eq!(prepared.signed_raw_body, None);
    assert_eq!(prepared.stream, None);
    assert_eq!(prepared.body, support::json_map(r#"{"model":"claude-3"}"#));
    assert_eq!(prepared.requested_query, None);
    assert_eq!(prepared.timeout, Duration::from_secs(600));
    assert_eq!(prepared.kwargs.call_type, "pass_through_endpoint");
}

#[tokio::test]
async fn prep_carries_the_call_id_cost_auth_and_payload() {
    let harness = Harness::new();
    let mut args = support::args();
    args.cost_per_request = Some("0.5".parse().unwrap());
    let req = support::request(r#"{"model":"claude-3"}"#);
    let prepared = harness.ok(&args, &req);
    assert_eq!(
        prepared.kwargs.litellm_call_id.as_deref(),
        Some(prepared.call_id.as_str())
    );
    assert_eq!(prepared.state.payload.url, args.target);
    assert_eq!(
        prepared.state.payload.request_method.as_deref(),
        Some("POST")
    );
    assert_eq!(
        prepared.state.payload.cost_per_request,
        Some("0.5".parse().unwrap())
    );
    assert!(prepared.guardrails_to_run.is_empty());
    assert_eq!(prepared.custom_llm_provider, None);
    let auth = serde_json::to_value(&prepared.auth).unwrap();
    assert_eq!(
        auth.get("user_id").and_then(|value| value.as_str()),
        Some("user-1")
    );
}

#[tokio::test]
async fn prep_a_hook_sees_the_logging_object_guardrails_body_and_endpoint_type() {
    let harness = Harness::new();
    let mut args = support::args();
    args.guardrails_config = Some(support::json(
        r#"{"pass-guard":{"request_fields":["prompt"]}}"#,
    ));
    let req = support::request(r#"{"model":"m","metadata":{"existing":true}}"#);
    let prepared = harness
        .prepare_auth(&args, &req, &support::auth_with_guardrails("key-guard"))
        .unwrap();
    let view = harness.view();
    assert_eq!(
        view.body,
        support::json_map(
            r#"{"model":"m","metadata":{"existing":true,"guardrails":{"key-guard":true,"pass-guard":true}}}"#
        )
    );
    assert_eq!(view.call_type, "pass_through_endpoint");
    assert_eq!(view.endpoint_type, EndpointType::Anthropic);
    assert_eq!(view.user_id.as_deref(), Some("user-1"));
    assert_eq!(view.logging_model.as_deref(), Some("m"));
    assert_eq!(
        view.guardrails_config,
        Some(support::json(
            r#"{"pass-guard":{"request_fields":["prompt"]}}"#
        ))
    );
    assert_eq!(prepared.body, support::json_map(r#"{"model":"m"}"#));
    assert_eq!(
        prepared.guardrails_to_run,
        vec!["key-guard".to_owned(), "pass-guard".to_owned()]
    );
}

#[tokio::test]
async fn prep_team_guardrails_reach_the_hook_body() {
    let harness = Harness::new();
    let mut args = support::args();
    args.guardrails_config = Some(support::json(r#"{"pass-guard":{}}"#));
    let auth = support::auth_from(
        r#"{"api_key":"sk-test","user_id":"user-1","team_metadata":{"guardrails":["team-guard"]}}"#,
    );
    let prepared = harness
        .prepare_auth(&args, &support::request(r#"{"model":"m"}"#), &auth)
        .unwrap();
    assert_eq!(
        harness.view().body,
        support::json_map(
            r#"{"model":"m","metadata":{"guardrails":{"pass-guard":true,"team-guard":true}}}"#
        )
    );
    assert_eq!(
        prepared.guardrails_to_run,
        vec!["pass-guard".to_owned(), "team-guard".to_owned()]
    );
}

#[tokio::test]
async fn prep_a_hook_never_sees_the_signed_raw_body() {
    let harness = Harness::new();
    let args = support::args();
    let mut req = support::request(r#"{"model":"m"}"#);
    req.signed_raw_body = Some(Bytes::from_static(b"plain-signed-bytes"));
    let prepared = harness.ok(&args, &req);
    assert_eq!(harness.view().body, support::json_map(r#"{"model":"m"}"#));
    assert_eq!(
        prepared.signed_raw_body.as_deref(),
        Some(&b"plain-signed-bytes"[..])
    );
    assert_eq!(prepared.body, support::json_map(r#"{"model":"m"}"#));
}

#[tokio::test]
async fn prep_a_hook_can_replace_the_whole_body() {
    let harness = Harness::new();
    let replacement = support::json_map(r#"{"replaced":true,"stream":true}"#);
    harness.hooks.set_replacement(replacement.clone());
    let prepared = harness.ok(&support::args(), &support::request(r#"{"model":"m"}"#));
    assert_eq!(prepared.body, replacement);
    assert_eq!(prepared.stream, Some(true));
    assert_eq!(harness.view().body, support::json_map(r#"{"model":"m"}"#));
    assert_eq!(
        prepared.state.payload.request_body,
        Some(serde_json::to_value(&prepared.body).unwrap())
    );
    let details = support::details(&prepared.logging_obj);
    let additional = object(details.get("additional_args").unwrap());
    assert_eq!(
        additional.get("complete_input_dict"),
        Some(&support::json(r#"{"replaced":true,"stream":true}"#))
    );
}

#[tokio::test]
async fn prep_steps_run_logging_then_hook_then_pool() {
    let harness = Harness::new();
    let _prepared = harness.ok(&support::args(), &support::request(r#"{"model":"m"}"#));
    assert_eq!(
        harness.events(),
        vec!["logging".to_owned(), "hook".to_owned(), "pool".to_owned()]
    );
    assert_eq!(harness.pool.timeouts(), vec![Duration::from_secs(600)]);
}

#[tokio::test]
async fn prep_the_route_timeout_is_resolved_and_used_for_the_client() {
    let harness = Harness::new();
    let mut args = support::args();
    args.timeout = Some(30.0_f64);
    let prepared = harness.ok(&args, &support::request(r#"{"model":"m"}"#));
    assert_eq!(harness.pool.timeouts(), vec![Duration::from_secs(30)]);
    assert_eq!(prepared.timeout, Duration::from_secs(30));
}

#[tokio::test]
async fn prep_stream_marking_is_left_to_the_caller() {
    let harness = Harness::new();
    let prepared = harness.ok(
        &support::args(),
        &support::request(r#"{"model":"m","stream":true}"#),
    );
    assert_eq!(prepared.stream, Some(true));
    assert_eq!(support::state(&prepared.logging_obj).stream, Some(false));
    assert_eq!(
        support::details(&prepared.logging_obj).get("stream"),
        Some(&Json::Bool(false))
    );
}

#[tokio::test]
async fn prep_upstream_headers_forward_the_request_when_asked_and_let_custom_headers_win() {
    let harness = Harness::new();
    let mut args = support::args();
    args.forward_headers = Some(true);
    args.custom_headers = support::headers(&[("x-shared", "custom"), ("x-custom", "custom")]);
    let mut req = support::request("{}");
    let mut request_headers = support::headers(&[
        ("host", "caller.example"),
        ("x-shared", "request"),
        ("x-request", "request"),
    ]);
    support::push_header(&mut request_headers, "x-repeat", "a");
    support::push_header(&mut request_headers, "x-repeat", "b");
    req.headers = request_headers;
    let prepared = harness.ok(&args, &req);
    assert_eq!(
        support::header_text(&prepared.upstream_headers, "x-shared").as_deref(),
        Some("custom")
    );
    assert_eq!(
        support::header_text(&prepared.upstream_headers, "x-request").as_deref(),
        Some("request")
    );
    assert_eq!(
        support::header_text(&prepared.upstream_headers, "x-custom").as_deref(),
        Some("custom")
    );
    assert_eq!(
        support::header_text(&prepared.upstream_headers, "x-repeat").as_deref(),
        Some("a, b")
    );
    assert_eq!(
        support::header_text(&prepared.upstream_headers, "host"),
        None
    );
}

#[tokio::test]
async fn prep_request_headers_are_dropped_without_the_forward_flag() {
    let harness = Harness::new();
    let mut args = support::args();
    args.custom_headers = support::headers(&[("x-custom", "custom")]);
    let mut req = support::request("{}");
    req.headers = support::headers(&[("x-request", "request"), ("x-pass-x-extra", "yes")]);
    let prepared = harness.ok(&args, &req);
    assert_eq!(
        support::header_text(&prepared.upstream_headers, "x-request"),
        None
    );
    assert_eq!(
        support::header_text(&prepared.upstream_headers, "x-custom").as_deref(),
        Some("custom")
    );
    assert_eq!(
        support::header_text(&prepared.upstream_headers, "x-extra").as_deref(),
        Some("yes")
    );
}

#[tokio::test]
async fn prep_a_non_utf8_request_header_is_forwarded_byte_for_byte() {
    let harness = Harness::new();
    let mut args = support::args();
    args.forward_headers = Some(true);
    let mut req = support::request("{}");
    let mut request_headers = HeaderMap::new();
    request_headers.insert(
        HeaderName::from_static("x-binary"),
        HeaderValue::from_bytes(b"caf\xe9").unwrap(),
    );
    req.headers = request_headers;
    let prepared = harness.ok(&args, &req);
    assert_eq!(
        prepared
            .upstream_headers
            .get("x-binary")
            .unwrap()
            .as_bytes(),
        b"caf\xe9"
    );
}

#[tokio::test]
async fn prep_a_non_utf8_x_pass_header_is_forwarded_without_the_flag() {
    let harness = Harness::new();
    let mut req = support::request("{}");
    let mut request_headers = HeaderMap::new();
    request_headers.insert(
        HeaderName::from_static("x-pass-x-extra"),
        HeaderValue::from_bytes(b"extra\xff").unwrap(),
    );
    req.headers = request_headers;
    let prepared = harness.ok(&support::args(), &req);
    assert_eq!(
        prepared.upstream_headers.get("x-extra").unwrap().as_bytes(),
        b"extra\xff"
    );
}

#[tokio::test]
async fn prep_the_key_parent_span_becomes_the_upstream_trace_parent() {
    let harness = Harness::new();
    let prepared = harness
        .prepare_auth(
            &support::args(),
            &support::request("{}"),
            &support::auth_with_parent_span(),
        )
        .unwrap();
    assert_eq!(
        support::header_text(&prepared.upstream_headers, "traceparent").as_deref(),
        Some(support::TRACEPARENT)
    );
}

#[tokio::test]
async fn prep_the_recording_hooks_answer_the_post_call_hooks() {
    let hooks = RecordingHooks::new(Arc::new(Mutex::new(Vec::new())));
    let response_headers = IndexMap::from([("x-hook".to_owned(), "1".to_owned())]);
    hooks.set_response_headers(response_headers.clone());
    let auth = support::auth();
    assert_eq!(
        hooks
            .post_call_headers_hook(
                &support::json_map(r#"{"a":1}"#),
                &auth,
                &empty_response(200),
                &HeaderMap::new(),
            )
            .unwrap(),
        Some(response_headers)
    );
    assert_eq!(
        hooks
            .post_call_success_hook(support::json_map(r#"{"a":1}"#), &auth, support::json("42"))
            .unwrap(),
        support::json("42")
    );
    let failure = hooks.post_call_failure_hook(
        &auth,
        &FailureCause::Other("blocked".to_owned()),
        support::json_map(r#"{"b":2}"#),
        None,
    );
    failure.unwrap();
    assert_eq!(
        hooks.calls(),
        vec![
            "headers".to_owned(),
            "success".to_owned(),
            "failure".to_owned()
        ]
    );
}
