#[test]
fn error_router_error_uses_original_class_and_retry_count() {
    let mut error = RouterError::from(plain_error("outer"));
    error.original = Some(Box::new(plain_error("inner")));
    error.num_retries = Some(3_i64);
    let payload = NativeErrorPayload::from_router_error(&error);
    assert_eq!(payload.kind, "Exception");
    assert_eq!(payload.message, "inner");
    assert_eq!(payload.num_retries, Some(3_i64));
    assert_eq!(payload.status_code, None);
    assert_eq!(payload.max_retries, None);
    assert!(payload.headers.is_empty());
    assert_eq!(payload.body, None);
}

#[test]
fn error_router_error_without_original_uses_the_class() {
    let mut error = RouterError::from(rate_limited());
    error.num_retries = Some(1_i64);
    let payload = NativeErrorPayload::from_router_error(&error);
    assert_eq!(payload.kind, "RateLimitError");
    assert_eq!(payload.message, "rate limited");
    assert_eq!(payload.status_code, Some(429_u16));
    assert_eq!(payload.llm_provider.as_deref(), Some("openai"));
    assert_eq!(payload.model.as_deref(), Some("gpt-4o"));
    assert_eq!(
        payload.headers.get("retry-after").map(String::as_str),
        Some("5")
    );
    assert_eq!(payload.num_retries, Some(1_i64));
    assert_eq!(payload.max_retries, Some(2_i64));
    assert_eq!(payload.body, None);
}

#[test]
fn error_generic_unknown_call_type_is_a_value_error_naming_it() {
    let payload = NativeErrorPayload::from_generic_error(&GenericError::UnknownCallType(
        String::from("video_generation"),
    ));
    assert_eq!(payload.kind, "ValueError");
    assert_eq!(
        payload.message,
        "no executor is registered for the call type video_generation"
    );
    assert_eq!(payload.status_code, None);
    assert_eq!(payload.num_retries, None);
    assert_eq!(payload.max_retries, None);
}

#[test]
fn error_generic_class_cause_stays_plain() {
    let payload =
        NativeErrorPayload::from_generic_error(&GenericError::from(plain_error("bad gateway")));
    assert_eq!(payload.kind, "Exception");
    assert_eq!(payload.message, "bad gateway");
    assert_eq!(payload.status_code, None);
}

#[test]
fn error_generic_messages_and_hop_causes_keep_their_class() {
    let messages = GenericError::Failed(Box::new(GenericFailure {
        cause: FailureCause::Messages {
            class: rate_limited(),
            error: Arc::new(MessagesExecuteError::AdvisorNotBuilt),
        },
        failed_deployment_id: None,
        retry_skip_deployment_id: None,
        response_headers: None,
    }));
    let payload = NativeErrorPayload::from_generic_error(&messages);
    assert_eq!(payload.kind, "RateLimitError");
    assert_eq!(payload.message, "rate limited");
    let hop = GenericError::Failed(Box::new(GenericFailure {
        cause: FailureCause::Hop {
            class: rate_limited(),
            error: Arc::new(HopError::Json {
                source: serde_json::from_str::<i64>("x").unwrap_err(),
            }),
        },
        failed_deployment_id: None,
        retry_skip_deployment_id: None,
        response_headers: None,
    }));
    let payload = NativeErrorPayload::from_generic_error(&hop);
    assert_eq!(payload.kind, "RateLimitError");
    assert_eq!(payload.status_code, Some(429_u16));
}

#[test]
fn error_generic_passthrough_cause_uses_the_error_text() {
    let error = GenericError::Failed(Box::new(GenericFailure {
        cause: FailureCause::Passthrough(PassthroughCallError::ProviderNotFound(String::from(
            "openai",
        ))),
        failed_deployment_id: None,
        retry_skip_deployment_id: None,
        response_headers: None,
    }));
    let payload = NativeErrorPayload::from_generic_error(&error);
    assert_eq!(payload.kind, "Exception");
    assert_eq!(payload.message, "Provider openai not found");
    assert_eq!(payload.status_code, None);
}

#[test]
fn error_generic_argument_cause_names_the_argument() {
    let error = GenericError::Failed(Box::new(GenericFailure {
        cause: FailureCause::Argument {
            key: String::from("temperature"),
            expected: "a float",
        },
        failed_deployment_id: None,
        retry_skip_deployment_id: None,
        response_headers: None,
    }));
    let payload = NativeErrorPayload::from_generic_error(&error);
    assert_eq!(payload.kind, "Exception");
    assert_eq!(payload.message, "the temperature argument is not a float");
}

#[test]
fn error_payload_plain_has_every_field_unset() {
    let payload = NativeErrorPayload::plain("ValueError", String::from("nope"));
    assert_eq!(payload.kind, "ValueError");
    assert_eq!(payload.message, "nope");
    assert_eq!(payload.status_code, None);
    assert_eq!(payload.llm_provider, None);
    assert_eq!(payload.model, None);
    assert_eq!(payload.body, None);
    assert!(payload.headers.is_empty());
    assert_eq!(payload.num_retries, None);
    assert_eq!(payload.max_retries, None);
}

#[test]
fn error_item_marks_the_payload_as_an_error() {
    let payload = NativeErrorPayload::plain("ValueError", String::from("nope"));
    let item = payload.error_item().unwrap();
    let fields = object_of(&item);
    assert_eq!(fields.get("error"), Some(&Json::Bool(true)));
    assert_eq!(
        fields.get("type"),
        Some(&Json::Text(String::from("ValueError")))
    );
    assert_eq!(
        fields.get("message"),
        Some(&Json::Text(String::from("nope")))
    );
    assert_eq!(fields.get("status_code"), Some(&Json::Null));
    assert_eq!(
        fields.get("headers"),
        Some(&Json::Object(JsonObject::new()))
    );
    assert!(fields.get("kind").is_none());
}
