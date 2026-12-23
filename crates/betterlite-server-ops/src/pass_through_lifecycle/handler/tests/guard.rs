#[tokio::test]
async fn guard_replaces_the_content_with_an_object_reply() {
    let (base, _server) = upstream().await;
    let harness = Harness::new();
    harness.hooks.set_success_reply(json(r#"{"id":"changed"}"#));
    let handler = harness.handler(settings());
    let mut pass_args = args(&endpoint(&base, "/json"));
    pass_args.guardrails_config = Some(json(r#"{"g1":{}}"#));
    let reply = handler
        .handle(
            &pass_args,
            &request(r#"{"model":"m","metadata":{"tenant":"t"}}"#),
            &auth(),
        )
        .await
        .expect("a reply");
    let body = collect(reply.body).await;
    assert_eq!(body_text(body), r#"{"id":"changed"}"#);
    let calls = harness.hooks.success_calls();
    assert_eq!(calls.len(), 1);
    assert_eq!(calls[0].response, json(r#"{"id":"resp-1","ok":true}"#));
    let data = object_json(&calls[0].data);
    let metadata = field(&data, "metadata");
    // LiteLLM strips metadata from the parsed body, so the hook data carries only the guardrails
    assert_eq!(metadata, &json(r#"{"guardrails":["g1"]}"#));
}

#[rstest]
#[case::int_reply("3", "int")]
#[case::float_reply("1.5", "float")]
#[tokio::test]
async fn guard_numeric_reply_logs_its_python_type(
    #[case] reply_body: &str,
    #[case] expected: &str,
) {
    let (base, _server) = upstream().await;
    let harness = Harness::new();
    harness.hooks.set_success_reply(json(reply_body));
    let mut pass_args = args(&endpoint(&base, "/json"));
    pass_args.guardrails_config = Some(json(r#"{"g1":{}}"#));
    let (logs, guard) = capture_logs(tracing::Level::DEBUG);
    let reply = harness
        .handler(settings())
        .handle(&pass_args, &request(r#"{"model":"m"}"#), &auth())
        .await
        .expect("a reply");
    drop(reply.body);
    drop(guard);
    assert!(
        logs.contents()
            .contains(&format!("returned {expected}, expected dict"))
    );
}

#[tokio::test]
async fn guard_non_object_reply_keeps_the_original_content() {
    let (base, _server) = upstream().await;
    let harness = Harness::new();
    harness
        .hooks
        .set_success_reply(json(r#"[{"id":"replaced"}]"#));
    let handler = harness.handler(settings());
    let mut pass_args = args(&endpoint(&base, "/json"));
    pass_args.guardrails_config = Some(json(r#"{"g1":{}}"#));
    let reply = handler
        .handle(&pass_args, &request(r#"{"model":"m"}"#), &auth())
        .await
        .expect("a reply");
    let body = collect(reply.body).await;
    assert_eq!(body_text(body), r#"{"id":"resp-1","ok":true}"#);
    assert_eq!(harness.hooks.success_calls().len(), 1);
    harness.queue.run_all().await;
    let records = harness.records();
    assert_eq!(records.len(), 1);
    let Some(PassThroughResponseBody::List(items)) = &records[0].response_body else {
        panic!("the success job should log the hook's list as the response body");
    };
    assert_eq!(items.len(), 1);
    assert_eq!(object_json(&items[0]), json(r#"{"id":"replaced"}"#));
    let details = harness.details();
    let payload = details.get(PAYLOAD_KEY).expect("the pass-through payload");
    assert_eq!(
        field(payload, "response_body"),
        &json(r#"[{"id":"replaced"}]"#)
    );
}

#[tokio::test]
async fn guard_hook_error_goes_to_the_failure_path() {
    let (base, _server) = upstream().await;
    let harness = Harness::new();
    harness.hooks.fail_success_hook();
    let handler = harness.handler(settings());
    let mut pass_args = args(&endpoint(&base, "/json"));
    pass_args.guardrails_config = Some(json(r#"{"g1":{}}"#));
    let Err(error) = handler
        .handle(
            &pass_args,
            &request(
                r#"{"model":"m","metadata":{"standard_logging_guardrail_information":[{"guardrail_name":"g1"}]}}"#,
            ),
            &auth(),
        )
        .await
    else {
        panic!("the hook error should fail the request");
    };
    assert_eq!(error.message, HOOK_MESSAGE);
    assert_eq!(error.error_type, "internal_server_error");
    assert_eq!(error.code, "500");
    assert_eq!(harness.hooks.failures().len(), 1);
}

#[tokio::test]
async fn guard_modify_response_error_answers_the_content_filter_reply() {
    let (base, _server) = upstream().await;
    let harness = Harness::new();
    let modified = ModifiedResponseError {
        message: "bad output".to_owned(),
        model: "m".to_owned(),
        guardrail_name: Some("g1".to_owned()),
        detection_info: BTreeMap::new(),
        original_response: None,
    };
    harness
        .hooks
        .fail_success_hook_with(ProxyHookError::ModifyResponse(Box::new(modified)));
    let handler = harness.handler(settings());
    let mut pass_args = args(&endpoint(&base, "/json"));
    pass_args.guardrails_config = Some(json(r#"{"g1":{}}"#));
    let reply = handler
        .handle(&pass_args, &request(r#"{"model":"m"}"#), &auth())
        .await
        .expect("a reply");
    assert_eq!(reply.status, 200);
    let body = collect(reply.body).await;
    let parsed = json(&body_text(body));
    let error = field(&parsed, "error");
    assert_eq!(field(error, "message"), &json("\"bad output\""));
    assert_eq!(field(error, "type"), &json("\"content_filter\""));
    assert_eq!(field(error, "guardrail_name"), &json("\"g1\""));
    assert_eq!(field(error, "model"), &json("\"m\""));
    let failures = harness.hooks.failures();
    assert_eq!(failures.len(), 1);
    match &failures[0].cause {
        FailureCause::ModifyResponse(cause) => {
            assert_eq!(cause.guardrail_name.as_deref(), Some("g1"));
        }
        other @ (FailureCause::Http(_) | FailureCause::Proxy(_) | FailureCause::Other(_)) => {
            panic!("the failure hook should see the ModifyResponse cause, got {other:?}");
        }
    }
}

#[tokio::test]
async fn guard_http_error_from_the_hook_answers_its_status() {
    let (base, _server) = upstream().await;
    let harness = Harness::new();
    harness.hooks.fail_success_hook_with(ProxyHookError::Http {
        status: 403,
        detail: "blocked by policy".to_owned(),
    });
    let handler = harness.handler(settings());
    let mut pass_args = args(&endpoint(&base, "/json"));
    pass_args.guardrails_config = Some(json(r#"{"g1":{}}"#));
    let (logs, guard) = capture_logs(tracing::Level::WARN);
    let Err(error) = handler
        .handle(&pass_args, &request(r#"{"model":"m"}"#), &auth())
        .await
    else {
        panic!("the hook's HTTP error should fail the request");
    };
    drop(guard);
    assert_eq!(error.message, "blocked by policy");
    assert_eq!(error.error_type, "permission_error");
    assert_eq!(error.code, "403");
    assert!(
        logs.contents()
            .contains("request blocked by guardrail - blocked by policy")
    );
    let failures = harness.hooks.failures();
    assert_eq!(failures.len(), 1);
    match &failures[0].cause {
        FailureCause::Http(cause) => assert_eq!(cause.status, 403),
        other @ (FailureCause::ModifyResponse(_)
        | FailureCause::Proxy(_)
        | FailureCause::Other(_)) => {
            panic!("the failure hook should see the Http cause, got {other:?}");
        }
    }
}

#[tokio::test]
async fn guard_proxy_error_from_the_hook_is_returned_as_is() {
    let (base, _server) = upstream().await;
    let harness = Harness::new();
    let exception = ProxyException {
        message: "blocked".to_owned(),
        error_type: "invalid_request_error".to_owned(),
        param: Some("model".to_owned()),
        code: "400".to_owned(),
        openai_code: Some("400".to_owned()),
        headers: BTreeMap::new(),
        provider_specific_fields: BTreeMap::new(),
    };
    harness
        .hooks
        .fail_success_hook_with(ProxyHookError::Proxy(Box::new(exception.clone())));
    let handler = harness.handler(settings());
    let mut pass_args = args(&endpoint(&base, "/json"));
    pass_args.guardrails_config = Some(json(r#"{"g1":{}}"#));
    let Err(error) = handler
        .handle(&pass_args, &request(r#"{"model":"m"}"#), &auth())
        .await
    else {
        panic!("the hook's ProxyException should fail the request");
    };
    assert_eq!(*error, exception);
    assert_eq!(harness.hooks.failures().len(), 1);
}

#[tokio::test]
async fn guard_guardrail_raised_from_the_hook_answers_its_status() {
    let (base, _server) = upstream().await;
    let harness = Harness::new();
    harness
        .hooks
        .fail_success_hook_with(ProxyHookError::GuardrailRaised {
            message: "blocked by g1".to_owned(),
            guardrail_name: Some("g1".to_owned()),
            status: 400,
            blocked_content: true,
        });
    let handler = harness.handler(settings());
    let mut pass_args = args(&endpoint(&base, "/json"));
    pass_args.guardrails_config = Some(json(r#"{"g1":{}}"#));
    let (logs, guard) = capture_logs(tracing::Level::WARN);
    let Err(error) = handler
        .handle(&pass_args, &request(r#"{"model":"m"}"#), &auth())
        .await
    else {
        panic!("the guardrail's exception should fail the request");
    };
    drop(guard);
    assert_eq!(error.message, "blocked by g1");
    assert_eq!(error.error_type, "invalid_request_error");
    assert_eq!(error.code, "400");
    assert!(
        logs.contents()
            .contains("request blocked by guardrail - blocked by g1")
    );
    let failures = harness.hooks.failures();
    assert_eq!(failures.len(), 1);
    match &failures[0].cause {
        FailureCause::Http(cause) => assert_eq!(cause.status, 400),
        other @ (FailureCause::ModifyResponse(_)
        | FailureCause::Proxy(_)
        | FailureCause::Other(_)) => {
            panic!("the failure hook should see the Http cause, got {other:?}");
        }
    }
}

#[tokio::test]
async fn guard_does_not_run_on_an_error_status() {
    let (base, _server) = upstream().await;
    let harness = Harness::new();
    let handler = harness.handler(settings());
    let mut pass_args = args(&endpoint(&base, "/error-json"));
    pass_args.guardrails_config = Some(json(r#"{"g1":{}}"#));
    let reply = handler
        .handle(&pass_args, &request(r#"{"model":"m"}"#), &auth())
        .await
        .expect("a reply");
    drop(reply.body);
    assert!(harness.hooks.success_calls().is_empty());
}

#[tokio::test]
async fn guard_does_not_run_without_a_parseable_body() {
    let (base, _server) = upstream().await;
    let harness = Harness::new();
    let handler = harness.handler(settings());
    let mut pass_args = args(&endpoint(&base, "/not-json"));
    pass_args.guardrails_config = Some(json(r#"{"g1":{}}"#));
    let reply = handler
        .handle(&pass_args, &request(r#"{"model":"m"}"#), &auth())
        .await
        .expect("a reply");
    drop(reply.body);
    assert!(harness.hooks.success_calls().is_empty());
}

#[tokio::test]
async fn guard_does_not_run_without_configured_guardrails() {
    let (base, _server) = upstream().await;
    let harness = Harness::new();
    let handler = harness.handler(settings());
    let reply = handler
        .handle(
            &args(&endpoint(&base, "/json")),
            &request(r#"{"model":"m"}"#),
            &auth(),
        )
        .await
        .expect("a reply");
    drop(reply.body);
    assert!(harness.hooks.success_calls().is_empty());
}

#[tokio::test]
async fn guard_hook_data_creates_the_metadata_bucket() {
    let (base, _server) = upstream().await;
    let harness = Harness::new();
    let handler = harness.handler(settings());
    let mut pass_args = args(&endpoint(&base, "/json"));
    pass_args.guardrails_config = Some(json(r#"{"g1":{}}"#));
    let reply = handler
        .handle(&pass_args, &request(r#"{"model":"m"}"#), &auth())
        .await
        .expect("a reply");
    drop(reply.body);
    let calls = harness.hooks.success_calls();
    assert_eq!(calls.len(), 1);
    let data = object_json(&calls[0].data);
    assert_eq!(field(&data, "metadata"), &json(r#"{"guardrails":["g1"]}"#));
}
