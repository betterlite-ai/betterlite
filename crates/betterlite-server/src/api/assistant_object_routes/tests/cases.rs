#[tokio::test]
async fn assistant_object_aliases() {
    assert_listing_aliases().await;
    assert_creating_aliases().await;
    assert_deleting_aliases().await;
}

async fn assert_listing_aliases() {
    let server = state_for(&load_config(ASSISTANT_CONFIG));
    let recorder = Arc::new(Recorder::default());
    recorder.queue(200, PAGE_BODY);
    recorder.queue(200, PAGE_BODY);
    let objects = dispatcher_objects(&server, &recorder);
    let hooks = Arc::new(RecordingHooks::default());
    let application = routes(object_state(objects, hooks));
    for uri in ["/v1/assistants", "/assistants"] {
        let reply = respond(&application, Exchange::get(uri), &Caller::direct(&server)).await;
        assert_eq!(reply.status, StatusCode::OK);
        assert_eq!(body_json(&reply.body), body_json(PAGE_BODY));
    }
    let seen = recorder.seen();
    assert_eq!(seen.len(), 2);
    for request in seen {
        assert_eq!(request.method, "GET");
        assert_eq!(
            request.url,
            format!("{MOCK_BASE}/assistants?limit=20&order=desc")
        );
        assert_eq!(
            request.authorization.as_deref(),
            Some("Bearer sk-assistant")
        );
    }
}

async fn assert_creating_aliases() {
    let server = state_for(&load_config(ASSISTANT_CONFIG));
    let recorder = Arc::new(Recorder::default());
    recorder.queue(200, ASSISTANT_BODY);
    recorder.queue(200, ASSISTANT_BODY);
    let objects = dispatcher_objects(&server, &recorder);
    let hooks = Arc::new(RecordingHooks::default());
    let application = routes(object_state(objects, hooks));
    for uri in ["/v1/assistants", "/assistants"] {
        let exchange = Exchange::post(uri, CREATE_BODY);
        let reply = respond(&application, exchange, &Caller::direct(&server)).await;
        assert_eq!(reply.status, StatusCode::OK);
        assert_eq!(body_json(&reply.body), body_json(ASSISTANT_BODY));
    }
    let seen = recorder.seen();
    assert_eq!(seen.len(), 2);
    for request in seen {
        assert_eq!(request.method, "POST");
        assert_eq!(request.url, format!("{MOCK_BASE}/assistants"));
        assert_eq!(
            request.authorization.as_deref(),
            Some("Bearer sk-assistant")
        );
        assert_eq!(request.body, body_json(CREATE_BODY));
    }
}

async fn assert_deleting_aliases() {
    let server = state_for(&load_config(ASSISTANT_CONFIG));
    let recorder = Arc::new(Recorder::default());
    recorder.queue(200, DELETED_BODY);
    recorder.queue(200, DELETED_BODY);
    recorder.queue(200, DELETED_BODY);
    let objects = dispatcher_objects(&server, &recorder);
    let hooks = Arc::new(RecordingHooks::default());
    let application = routes(object_state(objects, hooks));
    for uri in [
        "/v1/assistants/asst_a",
        "/assistants/asst_a",
        "/assistants/folder/asst_a",
    ] {
        let reply = respond(
            &application,
            Exchange::delete(uri),
            &Caller::direct(&server),
        )
        .await;
        assert_eq!(reply.status, StatusCode::OK);
        assert_eq!(body_json(&reply.body), body_json(DELETED_BODY));
    }
    let seen = recorder.seen();
    assert_eq!(seen.len(), 3);
    assert_eq!(seen[0].url, format!("{MOCK_BASE}/assistants/asst_a"));
    assert_eq!(seen[1].url, format!("{MOCK_BASE}/assistants/asst_a"));
    // the catch-all keeps the slash in the identifier, and the SDK quotes it into one segment
    assert_eq!(
        seen[2].url,
        format!("{MOCK_BASE}/assistants/folder%2Fasst_a")
    );
    for request in seen {
        assert_eq!(request.method, "DELETE");
        assert_eq!(request.body, Json::Null);
    }
}

#[tokio::test]
async fn assistant_list_ignores_pagination() {
    assert_list_ignores_query_and_body().await;
    assert_delete_ignores_body().await;
}

async fn assert_list_ignores_query_and_body() {
    let server = state_for(&load_config(ASSISTANT_CONFIG));
    let recorder = Arc::new(Recorder::default());
    recorder.queue(200, PAGE_BODY);
    let objects = dispatcher_objects(&server, &recorder);
    let hooks = Arc::new(RecordingHooks::default());
    let application = routes(object_state(objects, hooks));
    let exchange = Exchange {
        method: "GET",
        uri: "/assistants?limit=1&order=asc&after=asst_old&before=asst_new",
        body: Some(PAGINATION_BODY),
        authorization: None,
    };
    let reply = respond(&application, exchange, &Caller::direct(&server)).await;
    assert_eq!(reply.status, StatusCode::OK);
    assert_eq!(body_json(&reply.body), body_json(PAGE_BODY));
    let seen = recorder.seen();
    assert_eq!(seen.len(), 1);
    assert_eq!(
        seen[0].url,
        format!("{MOCK_BASE}/assistants?limit=20&order=desc")
    );
    assert_eq!(
        seen[0].authorization.as_deref(),
        Some("Bearer sk-assistant")
    );
}

async fn assert_delete_ignores_body() {
    let server = state_for(&load_config(ASSISTANT_CONFIG));
    let recorder = Arc::new(Recorder::default());
    recorder.queue(200, DELETED_BODY);
    let objects = dispatcher_objects(&server, &recorder);
    let hooks = Arc::new(RecordingHooks::default());
    let application = routes(object_state(objects, hooks));
    let exchange = Exchange {
        method: "DELETE",
        uri: "/v1/assistants/asst_a",
        body: Some(DELETE_BODY),
        authorization: None,
    };
    let reply = respond(&application, exchange, &Caller::direct(&server)).await;
    assert_eq!(reply.status, StatusCode::OK);
    assert_eq!(body_json(&reply.body), body_json(DELETED_BODY));
    let seen = recorder.seen();
    assert_eq!(seen.len(), 1);
    assert_eq!(seen[0].url, format!("{MOCK_BASE}/assistants/asst_a"));
}

#[tokio::test]
async fn assistant_body_failure() {
    assert_decode_failure(Some("{")).await;
    assert_decode_failure(Some("")).await;
    assert_non_object_failure(
        "[]",
        Json::List(Vec::new()),
        "pop expected at most 1 argument, got 2",
    )
    .await;
    assert_non_object_failure(
        "null",
        Json::Null,
        "'NoneType' object has no attribute 'pop'",
    )
    .await;
    assert_non_object_failure(
        "1",
        Json::Number(Number::from(1_u8)),
        "'int' object has no attribute 'pop'",
    )
    .await;
    assert_non_object_failure(
        "1.5",
        Json::Number(Number::from_f64(1.5_f64).expect("a finite float")),
        "'float' object has no attribute 'pop'",
    )
    .await;
    assert_body_limit().await;
}

async fn assert_body_limit() {
    let server = state_for(&load_config(LIMIT_CONFIG));
    let scripts = Arc::new(ScriptedObjects::replying(page_reply("{}")));
    let objects: Arc<dyn AssistantObjects> = scripts.clone();
    let hooks = Arc::new(RecordingHooks::default());
    let application = routes(object_state(objects, hooks));
    let payload = format!("\"{}\"", "a".repeat(16 * 1024 * 1024 + 8));
    let exchange = Exchange {
        method: "POST",
        uri: "/v1/assistants",
        body: Some(&payload),
        authorization: None,
    };
    let reply = respond(&application, exchange, &Caller::direct(&server)).await;
    assert_eq!(reply.status, StatusCode::PAYLOAD_TOO_LARGE);
    assert_eq!(error_field(&reply, "type"), text("invalid_request_error"));
    assert_eq!(error_field(&reply, "param"), text("body"));
    assert_eq!(error_field(&reply, "code"), text("request_too_large"));
    assert!(scripts.calls().is_empty());
}

async fn assert_decode_failure(body: Option<&str>) {
    let server = state_for(&load_config(MODEL_CONFIG));
    let scripts = Arc::new(ScriptedObjects::replying(page_reply("{}")));
    let objects: Arc<dyn AssistantObjects> = scripts.clone();
    let hooks = Arc::new(RecordingHooks::default());
    let application = routes(object_state(objects, Arc::clone(&hooks)));
    let context = auth_for(key(r#"{"api_key":"sk-valid"}"#));
    let exchange = Exchange {
        method: "POST",
        uri: "/v1/assistants",
        body,
        authorization: None,
    };
    let caller = Caller::direct(&server).authenticated(&context);
    let reply = respond(&application, exchange, &caller).await;
    assert_eq!(reply.status, StatusCode::INTERNAL_SERVER_ERROR);
    assert_eq!(error_field(&reply, "type"), text("None"));
    assert_eq!(error_field(&reply, "param"), text("None"));
    assert_eq!(error_field(&reply, "code"), text("500"));
    let recorded = hooks.failures();
    assert_eq!(recorded.len(), 1);
    assert_eq!(recorded[0].data, Json::Object(RequestData::new()));
    assert!(recorded[0].with_key);
    let Json::Text(message) = error_field(&reply, "message") else {
        panic!("the failure message is text");
    };
    assert_eq!(message, recorded[0].message);
    assert!(message.starts_with("the assistant body is not JSON:"));
    assert!(scripts.calls().is_empty());
}

async fn assert_non_object_failure(body: &str, decoded: Json, message: &str) {
    let server = state_for(&load_config(MODEL_CONFIG));
    let scripts = Arc::new(ScriptedObjects::replying(page_reply("{}")));
    let objects: Arc<dyn AssistantObjects> = scripts.clone();
    let hooks = Arc::new(RecordingHooks::default());
    let application = routes(object_state(objects, Arc::clone(&hooks)));
    let context = auth_for(key(r#"{"api_key":"sk-valid"}"#));
    let exchange = Exchange {
        method: "POST",
        uri: "/v1/assistants",
        body: Some(body),
        authorization: None,
    };
    let caller = Caller::direct(&server).authenticated(&context);
    let reply = respond(&application, exchange, &caller).await;
    assert_eq!(reply.status, StatusCode::INTERNAL_SERVER_ERROR);
    assert_eq!(error_field(&reply, "type"), text("None"));
    assert_eq!(error_field(&reply, "param"), text("None"));
    assert_eq!(error_field(&reply, "code"), text("500"));
    assert_eq!(error_field(&reply, "message"), text(message));
    let recorded = hooks.failures();
    assert_eq!(recorded.len(), 1);
    assert_eq!(recorded[0].data, decoded);
    assert!(recorded[0].with_key);
    assert!(scripts.calls().is_empty());
}

#[tokio::test]
async fn assistant_router_and_config_errors() {
    assert_no_router_requests().await;
    assert_required_provider().await;
    assert_http_exception().await;
    assert_plain_exception().await;
}

async fn assert_no_router_requests() {
    let server = state_for(&empty_config());
    let scripts = Arc::new(ScriptedObjects::replying(page_reply("{}")));
    let objects: Arc<dyn AssistantObjects> = scripts.clone();
    let hooks = Arc::new(RecordingHooks::default());
    let application = routes(object_state(objects, hooks));
    let (logs, _guard) = capture_logs();
    let exchanges = [
        Exchange::get("/v1/assistants"),
        Exchange::post("/v1/assistants", "{}"),
        Exchange::delete("/v1/assistants/asst_a"),
    ];
    for exchange in exchanges {
        let reply = respond(&application, exchange, &Caller::direct(&server)).await;
        assert_eq!(reply.status, StatusCode::INTERNAL_SERVER_ERROR);
        assert_eq!(reply.body, NO_ROUTER_BODY);
    }
    let captured = logs.contents();
    for operation in ["get_assistants", "create_assistant", "delete_assistant"] {
        let needle = format!("litellm.proxy.proxy_server.{operation}(): Exception occured -");
        assert_eq!(captured.matches(&needle).count(), 1, "{operation}");
    }
    assert_eq!(
        captured
            .matches("Traceback (most recent call last):")
            .count(),
        3
    );
    assert!(scripts.calls().is_empty());
}

async fn assert_required_provider() {
    let server = state_for(&load_config(MODEL_CONFIG));
    let recorder = Arc::new(Recorder::default());
    let objects = dispatcher_objects(&server, &recorder);
    let hooks = Arc::new(RecordingHooks::default());
    let application = routes(object_state(objects, hooks));
    let reply = respond(
        &application,
        Exchange::get("/v1/assistants"),
        &Caller::direct(&server),
    )
    .await;
    assert_eq!(reply.status, StatusCode::INTERNAL_SERVER_ERROR);
    assert_eq!(error_field(&reply, "type"), text("None"));
    assert_eq!(error_field(&reply, "param"), text("None"));
    assert_eq!(error_field(&reply, "code"), text("500"));
    assert_eq!(error_field(&reply, "message"), text(REQUIRED_PROVIDER));
    assert!(recorder.seen().is_empty());
}

async fn assert_http_exception() {
    let server = state_for(&load_config(MODEL_CONFIG));
    let scripts = Arc::new(ScriptedObjects::failing(http_failure(418, "teapot")));
    let hooks = Arc::new(RecordingHooks::default());
    let application = routes(object_state(scripts, hooks));
    let reply = respond(
        &application,
        Exchange::get("/v1/assistants"),
        &Caller::direct(&server),
    )
    .await;
    assert_eq!(reply.status, StatusCode::IM_A_TEAPOT);
    assert_eq!(reply.body, TEAPOT_BODY);
}

async fn assert_plain_exception() {
    let server = state_for(&load_config(MODEL_CONFIG));
    let scripts = Arc::new(ScriptedObjects::failing(plain_failure()));
    let hooks = Arc::new(RecordingHooks::default());
    let application = routes(object_state(scripts, hooks));
    let reply = respond(
        &application,
        Exchange::get("/v1/assistants"),
        &Caller::direct(&server),
    )
    .await;
    assert_eq!(reply.status, StatusCode::INTERNAL_SERVER_ERROR);
    assert_eq!(reply.body, PLAIN_500_BODY);
}

#[tokio::test]
async fn assistant_list_and_write_error_codes() {
    assert_provider_error_conversions().await;
    assert_callback_code_conversions().await;
    assert_absent_code_conversions().await;
    assert_null_field_conversions().await;
    assert_write_conversion(
        "POST",
        "/v1/assistants",
        no_deployments_failure(),
        StatusCode::TOO_MANY_REQUESTS,
        NO_DEPLOYMENTS_429_BODY,
    )
    .await;
    assert_list_conversion(
        plain_failure(),
        StatusCode::INTERNAL_SERVER_ERROR,
        PLAIN_500_BODY,
    )
    .await;
}

async fn assert_provider_error_conversions() {
    assert_list_conversion(provider_404(), StatusCode::NOT_FOUND, NULL_404_LIST_BODY).await;
    assert_write_conversion(
        "POST",
        "/v1/assistants",
        provider_404(),
        StatusCode::INTERNAL_SERVER_ERROR,
        SANITIZED_BODY,
    )
    .await;
    assert_write_conversion(
        "DELETE",
        "/v1/assistants/asst_a",
        provider_404(),
        StatusCode::INTERNAL_SERVER_ERROR,
        SANITIZED_BODY,
    )
    .await;
}

async fn assert_callback_code_conversions() {
    assert_list_conversion(callback_409(), StatusCode::BAD_GATEWAY, CALLBACK_502_BODY).await;
    assert_write_conversion(
        "POST",
        "/v1/assistants",
        callback_409(),
        StatusCode::CONFLICT,
        CALLBACK_409_BODY,
    )
    .await;
    assert_write_conversion(
        "DELETE",
        "/v1/assistants/asst_a",
        callback_409(),
        StatusCode::CONFLICT,
        CALLBACK_409_BODY,
    )
    .await;
}

async fn assert_absent_code_conversions() {
    assert_list_conversion(absent_code(), StatusCode::BAD_GATEWAY, ABSENT_502_BODY).await;
    assert_write_conversion(
        "POST",
        "/v1/assistants",
        absent_code(),
        StatusCode::BAD_GATEWAY,
        ABSENT_502_BODY,
    )
    .await;
}

async fn assert_null_field_conversions() {
    assert_list_conversion(null_fields(), StatusCode::BAD_REQUEST, NULL_FIELDS_BODY).await;
    assert_write_conversion(
        "POST",
        "/v1/assistants",
        null_fields_write(),
        StatusCode::BAD_REQUEST,
        NULL_FIELDS_BODY,
    )
    .await;
}

async fn assert_list_conversion(failure: HandledFailure, status: StatusCode, expected: &str) {
    let server = state_for(&load_config(MODEL_CONFIG));
    let scripts = Arc::new(ScriptedObjects::failing(failure));
    let hooks = Arc::new(RecordingHooks::default());
    let application = routes(object_state(scripts, hooks));
    let reply = respond(
        &application,
        Exchange::get("/v1/assistants"),
        &Caller::direct(&server),
    )
    .await;
    assert_eq!(reply.status, status);
    assert_eq!(reply.body, expected);
}

async fn assert_write_conversion(
    method: &str,
    uri: &str,
    failure: HandledFailure,
    status: StatusCode,
    expected: &str,
) {
    let server = state_for(&load_config(MODEL_CONFIG));
    let scripts = Arc::new(ScriptedObjects::failing(failure));
    let objects: Arc<dyn AssistantObjects> = scripts.clone();
    let hooks = Arc::new(RecordingHooks::default());
    let application = routes(object_state(objects, hooks));
    let body = (method == "POST").then_some("{\"model\":\"gpt-4o-mini\"}");
    let exchange = Exchange {
        method,
        uri,
        body,
        authorization: None,
    };
    let reply = respond(&application, exchange, &Caller::direct(&server)).await;
    assert_eq!(reply.status, status);
    assert_eq!(reply.body, expected);
    let calls = scripts.calls();
    assert_eq!(calls.len(), 1);
    let wanted_operation = if method == "DELETE" {
        ObjectOperation::Delete
    } else {
        ObjectOperation::Create
    };
    assert_eq!(calls[0].operation, wanted_operation);
    let wanted_id = (method == "DELETE").then_some("asst_a");
    assert_eq!(calls[0].assistant_id.as_deref(), wanted_id);
}

#[tokio::test]
async fn assistant_headers_and_hooks() {
    assert_hidden_headers().await;
    assert_empty_hidden_omitted().await;
    assert_status_scheduling().await;
    assert_failure_hook_only().await;
}

async fn assert_hidden_headers() {
    let server = state_for(&load_config(MODEL_CONFIG));
    let scripts = Arc::new(ScriptedObjects::replying(object_reply(HIDDEN)));
    let hooks = Arc::new(RecordingHooks::default());
    let application = routes(object_state(scripts, Arc::clone(&hooks)));
    let context = auth_for(key(r#"{"api_key":"sk-key","allowed_model_region":"eu"}"#));
    let caller = Caller::direct(&server).authenticated(&context);
    let reply = respond(&application, Exchange::get("/v1/assistants"), &caller).await;
    assert_eq!(reply.status, StatusCode::OK);
    for (name, expected) in [
        ("x-litellm-model-id", "deployment_a"),
        ("x-litellm-cache-key", "cache_a"),
        ("x-litellm-model-api-base", "https://provider.test/v1"),
        ("x-litellm-model-region", "eu"),
        ("x-litellm-version", TEST_VERSION),
    ] {
        assert_eq!(header_of(&reply, name).as_deref(), Some(expected), "{name}");
    }
    assert!(header_of(&reply, "x-litellm-call-id").is_none());
    // without a request call id the inline status job reports the empty string
    assert_eq!(
        hooks.statuses(),
        vec![(String::new(), String::from("success"))]
    );
    assert!(hooks.failures().is_empty());
}

async fn assert_empty_hidden_omitted() {
    let server = state_for(&load_config(MODEL_CONFIG));
    let scripts = Arc::new(ScriptedObjects::replying(object_reply(EMPTY_HIDDEN)));
    let hooks = Arc::new(RecordingHooks::default());
    let application = routes(object_state(scripts, hooks));
    let context = auth_for(key(r#"{"api_key":"sk-key"}"#));
    let caller = Caller::direct(&server).authenticated(&context);
    let reply = respond(&application, Exchange::get("/v1/assistants"), &caller).await;
    assert_eq!(reply.status, StatusCode::OK);
    for name in [
        "x-litellm-model-id",
        "x-litellm-cache-key",
        "x-litellm-model-api-base",
    ] {
        assert!(header_of(&reply, name).is_none(), "{name}");
    }
}

async fn assert_status_scheduling() {
    let server = state_for(&load_config(MODEL_CONFIG));
    let scripts = Arc::new(ScriptedObjects::replying(object_reply(HIDDEN)));
    let objects: Arc<dyn AssistantObjects> = scripts.clone();
    let hooks = Arc::new(RecordingHooks::default());
    let application = routes(object_state(objects, Arc::clone(&hooks)));
    let context = auth_for(key(r#"{"api_key":"sk-key"}"#));
    let tasks = TaskTracker::new();
    let caller = Caller::direct(&server)
        .authenticated(&context)
        .scheduled(&tasks);
    let exchange = Exchange::post("/v1/assistants", CREATE_WITH_CALL_ID);
    let reply = respond(&application, exchange, &caller).await;
    tasks.close();
    tasks.wait().await;
    assert_eq!(reply.status, StatusCode::OK);
    assert_eq!(
        header_of(&reply, "x-litellm-call-id").as_deref(),
        Some("call_a")
    );
    assert_eq!(
        hooks.statuses(),
        vec![(String::from("call_a"), String::from("success"))]
    );
    assert!(hooks.failures().is_empty());
    let calls = scripts.calls();
    assert_eq!(calls.len(), 1);
    assert_eq!(calls[0].operation, ObjectOperation::Create);
    assert_eq!(calls[0].data.get("model"), Some(&text("gpt-4o-mini")));
    assert!(calls[0].assistant_id.is_none());
}

async fn assert_failure_hook_only() {
    let server = state_for(&load_config(MODEL_CONFIG));
    let scripts = Arc::new(ScriptedObjects::failing(plain_failure()));
    let hooks = Arc::new(RecordingHooks::default());
    let application = routes(object_state(scripts, Arc::clone(&hooks)));
    let context = auth_for(key(r#"{"api_key":"sk-key"}"#));
    let caller = Caller::direct(&server).authenticated(&context);
    let reply = respond(&application, Exchange::get("/v1/assistants"), &caller).await;
    assert_eq!(reply.status, StatusCode::INTERNAL_SERVER_ERROR);
    let recorded = hooks.failures();
    assert_eq!(recorded.len(), 1);
    assert!(recorded[0].with_key);
    assert!(hooks.statuses().is_empty());
}

#[tokio::test]
async fn assistant_object_auth() {
    let server = state_for(&load_config(MASTER_CONFIG));
    let application = full_router(
        server,
        Arc::new(AtomicBool::new(false)),
        Router::new(),
        Router::new(),
    );
    assert_denied(&application, None, MISSING_BODY).await;
    assert_denied(&application, Some("Bearer "), MALFORMED_BODY).await;
    assert_master_reaches_handler(&application).await;
}

async fn assert_denied(application: &Router, authorization: Option<&str>, expected: &str) {
    for (method, uri) in ALIASES {
        let exchange = Exchange {
            method,
            uri,
            body: None,
            authorization,
        };
        let reply = respond(application, exchange, &Caller::default()).await;
        assert_eq!(reply.status, StatusCode::UNAUTHORIZED);
        assert_eq!(reply.body, expected);
    }
}

async fn assert_master_reaches_handler(application: &Router) {
    let exchange = Exchange::get("/v1/assistants").authorized("Bearer sk-test-master");
    let reply = respond(application, exchange, &Caller::default()).await;
    assert_eq!(reply.status, StatusCode::INTERNAL_SERVER_ERROR);
    assert_eq!(error_field(&reply, "type"), text("None"));
    assert_eq!(error_field(&reply, "param"), text("None"));
    assert_eq!(error_field(&reply, "code"), text("500"));
    assert_eq!(error_field(&reply, "message"), text(REQUIRED_PROVIDER));
}
