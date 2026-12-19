fn failure_context(url: Option<&str>) -> FailureContext {
    FailureContext {
        call_id: "call-x".to_owned(),
        url: url.map(|text| Url::parse(text).expect("a valid url")),
        body: None,
        kwargs: None,
        logging_obj: None,
    }
}

#[tokio::test]
async fn fail_proxy_exception_is_returned_as_is() {
    let harness = Harness::new();
    let handler = harness.handler(settings());
    let exception = ProxyException {
        message: "blocked".to_owned(),
        error_type: "invalid_request_error".to_owned(),
        param: Some("model".to_owned()),
        code: "400".to_owned(),
        openai_code: Some("400".to_owned()),
        headers: BTreeMap::new(),
        provider_specific_fields: BTreeMap::new(),
    };
    let failure = handler_failure(
        failure_context(None),
        FailureCause::Proxy(exception.clone()),
    );
    let Err(returned) = failure_reply(&handler, &failure, &auth()) else {
        panic!("a ProxyException should be returned");
    };
    assert_eq!(*returned, exception);
}

#[tokio::test]
async fn fail_routing_message_no_deployments_other() {
    let harness = Harness::new();
    let handler = harness.handler(settings());
    let failure = handler_failure(
        failure_context(None),
        FailureCause::Other("No deployments available for selected model".to_owned()),
    );
    let Err(error) = failure_reply(&handler, &failure, &auth()) else {
        panic!("an Other failure should be raised");
    };
    assert_eq!(error.code, "429");
}

#[tokio::test]
async fn fail_routing_message_no_healthy_deployment_http() {
    let harness = Harness::new();
    let handler = harness.handler(settings());
    let failure = handler_failure(
        failure_context(None),
        FailureCause::Http(HttpException {
            status: 503,
            detail: "No healthy deployment available".to_owned(),
        }),
    );
    let Err(error) = failure_reply(&handler, &failure, &auth()) else {
        panic!("an Http failure should be raised");
    };
    assert_eq!(error.code, "429");
}

#[tokio::test]
async fn fail_routing_message_tags_configuration() {
    let harness = Harness::new();
    let handler = harness.handler(settings());
    let failure = handler_failure(
        failure_context(None),
        FailureCause::Other("Not allowed to access model due to tags configuration".to_owned()),
    );
    let Err(error) = failure_reply(&handler, &failure, &auth()) else {
        panic!("an Other failure should be raised");
    };
    assert_eq!(error.code, "401");
}

#[tokio::test]
async fn fail_routing_message_unrelated_keeps_500() {
    let harness = Harness::new();
    let handler = harness.handler(settings());
    let failure = handler_failure(
        failure_context(None),
        FailureCause::Other("the upstream refused".to_owned()),
    );
    let Err(error) = failure_reply(&handler, &failure, &auth()) else {
        panic!("an Other failure should be raised");
    };
    assert_eq!(error.code, "500");
}

#[tokio::test]
async fn fail_http_error_maps_the_status() {
    let harness = Harness::new();
    harness.custom.set_headers(custom_map(&[("x-custom", "v")]));
    let handler = harness.handler(settings());
    let failure = handler_failure(
        failure_context(Some("https://api.example.test/v1/x?q=1")),
        FailureCause::Http(HttpException {
            status: 429,
            detail: "slow down".to_owned(),
        }),
    );
    let Err(error) = failure_reply(&handler, &failure, &auth()) else {
        panic!("an Http error should be raised");
    };
    assert_eq!(error.message, "slow down");
    assert_eq!(error.error_type, "rate_limit_error");
    assert_eq!(error.param, None);
    assert_eq!(error.code, "429");
    assert_eq!(error.headers.get("x-custom"), Some(&"v".to_owned()));
    let call_id = harness.custom.calls();
    assert_eq!(
        call_id,
        vec![(
            "call-x".to_owned(),
            Some("https://api.example.test/v1/x?q=1".to_owned())
        )]
    );
    let failures = harness.hooks.failures();
    assert_eq!(failures.len(), 1);
    match &failures[0].cause {
        FailureCause::Http(http_error) => assert_eq!(http_error.status, 429),
        other @ (FailureCause::ModifyResponse(_)
        | FailureCause::Proxy(_)
        | FailureCause::Other(_)) => {
            panic!("the failure should be an Http exception, got {other:?}");
        }
    }
}

#[tokio::test]
async fn fail_http_forbidden_maps_permission_error() {
    let harness = Harness::new();
    let handler = harness.handler(settings());
    let failure = handler_failure(
        failure_context(None),
        FailureCause::Http(HttpException {
            status: 403,
            detail: "denied".to_owned(),
        }),
    );
    let Err(error) = failure_reply(&handler, &failure, &auth()) else {
        panic!("an Http error should be raised");
    };
    assert_eq!(error.error_type, "permission_error");
    assert_eq!(error.code, "403");
}

#[tokio::test]
async fn fail_server_status_maps_internal_error() {
    let harness = Harness::new();
    let handler = harness.handler(settings());
    let failure = handler_failure(
        failure_context(None),
        FailureCause::Http(HttpException {
            status: 503,
            detail: "unavailable".to_owned(),
        }),
    );
    let Err(error) = failure_reply(&handler, &failure, &auth()) else {
        panic!("an Http error should be raised");
    };
    assert_eq!(error.error_type, "internal_server_error");
    assert_eq!(error.code, "503");
}

#[tokio::test]
async fn fail_other_error_maps_internal_error_500() {
    let harness = Harness::new();
    let handler = harness.handler(settings());
    let failure = handler_failure(
        failure_context(None),
        FailureCause::Other("boom".to_owned()),
    );
    let Err(error) = failure_reply(&handler, &failure, &auth()) else {
        panic!("the error should be raised");
    };
    assert_eq!(error.message, "boom");
    assert_eq!(error.error_type, "internal_server_error");
    assert_eq!(error.code, "500");
}

#[tokio::test]
async fn fail_hook_error_is_returned_in_place() {
    let harness = Harness::new();
    harness.hooks.fail_failure_hook();
    let handler = harness.handler(settings());
    let failure = handler_failure(
        failure_context(None),
        FailureCause::Other("boom".to_owned()),
    );
    let Err(error) = failure_reply(&handler, &failure, &auth()) else {
        panic!("the hook error should be raised");
    };
    assert_eq!(error.message, HOOK_MESSAGE);
    assert_eq!(error.code, "500");
}

#[tokio::test]
async fn fail_empty_context_still_reports() {
    let harness = Harness::new();
    let handler = harness.handler(settings());
    let failure = handler_failure(
        failure_context(None),
        FailureCause::Other("no context".to_owned()),
    );
    let Err(error) = failure_reply(&handler, &failure, &auth()) else {
        panic!("the error should be raised");
    };
    assert_eq!(error.message, "no context");
    assert_eq!(harness.custom.calls(), vec![("call-x".to_owned(), None)]);
    assert_eq!(harness.hooks.failures().len(), 1);
}

#[tokio::test]
async fn fail_prepare_error_carries_no_api_base() {
    let harness = Harness::new();
    let handler = harness.handler(settings());
    let Err(error) = handler
        .handle(&args("not a url"), &request("{}"), &auth())
        .await
    else {
        panic!("the target should not prepare");
    };
    assert_eq!(error.code, "500");
    assert!(!error.message.is_empty());
    let calls = harness.custom.calls();
    assert_eq!(calls.len(), 1);
    assert_eq!(calls[0].1, None);
    let failures = harness.hooks.failures();
    assert_eq!(failures.len(), 1);
    let traceback = failures[0]
        .traceback
        .as_deref()
        .expect("the failure should carry a traceback");
    assert!(traceback.contains(&error.message));
}

#[tokio::test]
async fn fail_http_unauthorized_maps_authentication_error() {
    let harness = Harness::new();
    let handler = harness.handler(settings());
    let failure = handler_failure(
        failure_context(None),
        FailureCause::Http(HttpException {
            status: 401,
            detail: "bad key".to_owned(),
        }),
    );
    let Err(error) = failure_reply(&handler, &failure, &auth()) else {
        panic!("an Http error should be raised");
    };
    assert_eq!(error.message, "bad key");
    assert_eq!(error.error_type, "authentication_error");
    assert_eq!(error.code, "401");
}

#[tokio::test]
async fn fail_http_not_found_maps_invalid_request_error() {
    let harness = Harness::new();
    let handler = harness.handler(settings());
    let failure = handler_failure(
        failure_context(None),
        FailureCause::Http(HttpException {
            status: 404,
            detail: "missing".to_owned(),
        }),
    );
    let Err(error) = failure_reply(&handler, &failure, &auth()) else {
        panic!("an Http error should be raised");
    };
    assert_eq!(error.message, "missing");
    assert_eq!(error.error_type, "invalid_request_error");
    assert_eq!(error.code, "404");
}

#[tokio::test]
async fn fail_guardrail_intervention_logs_a_warning() {
    let harness = Harness::new();
    let handler = harness.handler(settings());
    let failure = handler_failure(
        failure_context(None),
        FailureCause::Http(HttpException {
            status: 403,
            detail: "blocked by policy".to_owned(),
        }),
    );
    let (logs, guard) = capture_logs(tracing::Level::WARN);
    let Err(_error) = failure_reply(&handler, &failure, &auth()) else {
        panic!("an Http error should be raised");
    };
    drop(guard);
    let text = logs.contents();
    assert!(text.contains("request blocked by guardrail - blocked by policy"));
    assert!(!text.contains("Exception occured"));
}

#[tokio::test]
async fn fail_other_error_logs_the_exception() {
    let harness = Harness::new();
    let handler = harness.handler(settings());
    let failure = handler_failure(
        failure_context(None),
        FailureCause::Other("boom".to_owned()),
    );
    let (logs, guard) = capture_logs(tracing::Level::ERROR);
    let Err(error) = failure_reply(&handler, &failure, &auth()) else {
        panic!("the failure should be raised");
    };
    drop(guard);
    assert!(logs.contents().contains("Exception occured - boom"));
    assert_eq!(error.message, "boom");
}

#[tokio::test]
async fn fail_send_error_reports_the_body_and_provider() {
    let harness = Harness::new();
    let handler = harness.handler(settings());
    let dead = RefusedPort::bind().expect("a refused port");
    let target = format!("http://{}/gone", dead.address);
    let mut pass_args = args(&target);
    pass_args.custom_llm_provider = Some("my-provider".to_owned());
    let Err(error) = handler
        .handle(&pass_args, &request(r#"{"model":"body-model"}"#), &auth())
        .await
    else {
        panic!("the upstream should not answer");
    };
    assert_eq!(error.code, "500");
    let failures = harness.hooks.failures();
    assert_eq!(failures.len(), 1);
    let payload = object_json(&failures[0].request_data);
    assert_eq!(
        field(&payload, "model"),
        &Json::Text("body-model".to_owned())
    );
    assert_eq!(
        field(&payload, "custom_llm_provider"),
        &Json::Text("my-provider".to_owned())
    );
    let calls = harness.custom.calls();
    assert_eq!(calls[0].1, Some(target));
}

#[tokio::test]
async fn fail_modify_response_gives_a_content_filter_reply() {
    let harness = Harness::new();
    let handler = harness.handler(settings());
    let modified = ModifiedResponseError {
        message: "bad output".to_owned(),
        model: "m".to_owned(),
        guardrail_name: Some("g1".to_owned()),
        detection_info: BTreeMap::new(),
        original_response: None,
    };
    let failure = handler_failure(
        failure_context(None),
        FailureCause::ModifyResponse(modified),
    );
    let reply = failure_reply(&handler, &failure, &auth()).expect("a reply");
    assert_eq!(reply.status, 200);
    assert_eq!(
        reply.headers.get("content-type"),
        Some(&"application/json".to_owned())
    );
    let body = collect(reply.body).await;
    let parsed = json(&body_text(body));
    let error = field(&parsed, "error");
    assert_eq!(
        field(error, "message"),
        &Json::Text("bad output".to_owned())
    );
    assert_eq!(
        field(error, "type"),
        &Json::Text("content_filter".to_owned())
    );
    assert_eq!(field(error, "guardrail_name"), &Json::Text("g1".to_owned()));
    assert_eq!(field(error, "model"), &Json::Text("m".to_owned()));
    assert_eq!(harness.hooks.failures().len(), 1);
}

#[tokio::test]
async fn fail_modify_response_swallows_a_hook_error() {
    let harness = Harness::new();
    harness.hooks.fail_failure_hook();
    let handler = harness.handler(settings());
    let modified = ModifiedResponseError {
        message: "bad output".to_owned(),
        model: "m".to_owned(),
        guardrail_name: None,
        detection_info: BTreeMap::new(),
        original_response: None,
    };
    let failure = handler_failure(
        failure_context(None),
        FailureCause::ModifyResponse(modified),
    );
    let reply =
        failure_reply(&handler, &failure, &auth()).expect("the hook error should be swallowed");
    assert_eq!(reply.status, 200);
}

#[tokio::test]
async fn fail_pre_call_modify_response_answers_the_content_filter_reply() {
    let harness = Harness::new();
    let modified = ModifiedResponseError {
        message: "blocked before the call".to_owned(),
        model: "m".to_owned(),
        guardrail_name: Some("pre".to_owned()),
        detection_info: BTreeMap::new(),
        original_response: None,
    };
    harness
        .hooks
        .fail_pre_call(ProxyHookError::ModifyResponse(Box::new(modified)));
    let handler = harness.handler(settings());
    let reply = handler
        .handle(&args("http://127.0.0.1:1/json"), &request("{}"), &auth())
        .await
        .expect("a reply");
    assert_eq!(reply.status, 200);
    let body = collect(reply.body).await;
    let parsed = json(&body_text(body));
    let error = field(&parsed, "error");
    assert_eq!(
        field(error, "message"),
        &json("\"blocked before the call\"")
    );
    assert_eq!(field(error, "type"), &json("\"content_filter\""));
    assert_eq!(field(error, "guardrail_name"), &json("\"pre\""));
    assert_eq!(field(error, "model"), &json("\"m\""));
    let failures = harness.hooks.failures();
    assert_eq!(failures.len(), 1);
    match &failures[0].cause {
        FailureCause::ModifyResponse(cause) => {
            assert_eq!(cause.guardrail_name.as_deref(), Some("pre"));
        }
        other @ (FailureCause::Http(_) | FailureCause::Proxy(_) | FailureCause::Other(_)) => {
            panic!("the failure hook should see the ModifyResponse cause, got {other:?}");
        }
    }
}

#[tokio::test]
async fn fail_modify_response_fills_the_default_message() {
    let harness = Harness::new();
    let handler = harness.handler(settings());
    let modified = ModifiedResponseError {
        message: String::new(),
        model: "m".to_owned(),
        guardrail_name: None,
        detection_info: BTreeMap::new(),
        original_response: None,
    };
    let failure = handler_failure(
        failure_context(None),
        FailureCause::ModifyResponse(modified),
    );
    let reply = failure_reply(&handler, &failure, &auth()).expect("a reply");
    let body = collect(reply.body).await;
    let parsed = json(&body_text(body));
    let error = field(&parsed, "error");
    assert_eq!(
        field(error, "message"),
        &Json::Text("Response blocked by guardrail".to_owned())
    );
    assert_eq!(field(error, "guardrail_name"), &Json::Null);
}
