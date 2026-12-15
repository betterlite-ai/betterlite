#[test]
fn limiter_cap_endpoint_maps_decisions_and_generic() {
    let cases = [
        (EndpointType::Decisions, CapEndpoint::Decisions),
        (EndpointType::VertexAi, CapEndpoint::Generic),
        (EndpointType::Gemini, CapEndpoint::Generic),
        (EndpointType::Anthropic, CapEndpoint::Generic),
        (EndpointType::OpenAi, CapEndpoint::Generic),
        (EndpointType::Tinyfish, CapEndpoint::Generic),
        (EndpointType::Generic, CapEndpoint::Generic),
    ];
    cases
        .into_iter()
        .for_each(|(endpoint, expected)| assert_eq!(cap_endpoint(endpoint), expected));
}

#[test]
fn limiter_read_and_write_request_data_round_trips() {
    let mut raw = support::data(r#"{"model":"gpt-test","nested":{"a":1},"n":3}"#);
    let mut parsed = read_request_data(&raw).expect("the request data reads");
    let _replaced = parsed.insert(String::from("added"), Json::Text(String::from("yes")));
    write_request_data(&parsed, &mut raw).expect("the request data writes");
    assert_eq!(raw.get("added").and_then(JsonValue::as_str), Some("yes"));
    assert_eq!(
        raw.get("model").and_then(JsonValue::as_str),
        Some("gpt-test")
    );
    assert_eq!(
        raw.get("nested")
            .and_then(JsonValue::as_object)
            .and_then(|nested| nested.get("a"))
            .and_then(JsonValue::as_i64),
        Some(1_i64)
    );
}

#[test]
fn limiter_data_field_and_decision_usage_parse_shapes() {
    let valid = support::data(
        r#"{"combined_usage_object":{"prompt_tokens":2,"completion_tokens":3,"total_tokens":5}}"#,
    );
    let usage = data_field_usage(&valid, "combined_usage_object").expect("the usage parses");
    assert_eq!(usage.total_tokens, 5_u64);
    let other = support::data(r#"{"combined_usage_object":5}"#);
    assert!(data_field_usage(&other, "combined_usage_object").is_none());
    let invalid = support::data(r#"{"combined_usage_object":{"prompt_tokens":"bad"}}"#);
    assert!(data_field_usage(&invalid, "combined_usage_object").is_none());
    assert!(data_field_usage(&support::data("{}"), "combined_usage_object").is_none());
    assert!(decision_usage(None).is_none());
    let text = support::decision_json(r#""plain""#);
    assert!(decision_usage(Some(&text)).is_none());
    let list = support::decision_json("[]");
    assert!(decision_usage(Some(&list)).is_none());
    let bad = support::decision_json(r#"{"prompt_tokens":"bad"}"#);
    assert!(decision_usage(Some(&bad)).is_none());
    let good = support::decision_json(COMBINED_USAGE);
    let usage = decision_usage(Some(&good)).expect("the decision usage parses");
    assert_eq!(usage.total_tokens, 4_u64);
}

#[test]
fn limiter_response_usage_reads_nested_usage_only() {
    assert!(response_usage(None).is_none());
    let text = support::decision_json(r#""plain""#);
    assert!(response_usage(Some(&text)).is_none());
    let no_usage = support::decision_json(r#"{"id":"r"}"#);
    assert!(response_usage(Some(&no_usage)).is_none());
    let bad_usage = support::decision_json(r#"{"usage":5}"#);
    assert!(response_usage(Some(&bad_usage)).is_none());
    let invalid = support::decision_json(r#"{"usage":{"prompt_tokens":"bad"}}"#);
    assert!(response_usage(Some(&invalid)).is_none());
    let empty = support::decision_json(r#"{"usage":{}}"#);
    let usage = response_usage(Some(&empty)).expect("an empty usage parses");
    assert_eq!(usage.total_tokens, 0_u64);
    let response = support::decision_json(RESPONSE_USAGE);
    let usage = response_usage(Some(&response)).expect("the response usage parses");
    assert_eq!(usage.total_tokens, 20_u64);
    assert_eq!(usage.prompt_tokens, 5_u64);
    assert_eq!(usage.completion_tokens, 15_u64);
}

#[test]
fn limiter_batch_response_view_parses_status_and_rejects_other_shapes() {
    let cases = [
        ("validating", BatchStatus::Validating),
        ("failed", BatchStatus::Failed),
        ("in_progress", BatchStatus::InProgress),
        ("finalizing", BatchStatus::Finalizing),
        ("completed", BatchStatus::Completed),
        ("expired", BatchStatus::Expired),
        ("cancelling", BatchStatus::Cancelling),
        ("cancelled", BatchStatus::Cancelled),
        ("complete", BatchStatus::Completed),
        ("COMPLETE", BatchStatus::Completed),
        ("IN_PROGRESS", BatchStatus::InProgress),
        ("paused", BatchStatus::Validating),
    ];
    cases.into_iter().for_each(|(status, expected)| {
        let wire = format!(r#"{{"object":"batch","id":"batch-1","status":"{status}"}}"#);
        let view = batch_response_view(&support::json_value(&wire)).expect("the batch view parses");
        assert_eq!(
            view,
            BatchResponseView {
                id: String::from("batch-1"),
                status: expected,
            }
        );
    });
    let invalid = [
        "null",
        "5",
        r#""batch""#,
        r#"{}"#,
        r#"{"object":"other","id":"batch-1","status":"completed"}"#,
        r#"{"object":"batch","status":"completed"}"#,
        r#"{"object":"batch","id":5,"status":"completed"}"#,
        r#"{"object":"batch","id":"batch-1"}"#,
        r#"{"object":"batch","id":"batch-1","status":5}"#,
    ];
    invalid
        .into_iter()
        .for_each(|wire| assert!(batch_response_view(&support::json_value(wire)).is_none()));
}

#[test]
fn limiter_hidden_params_helpers_handle_missing_and_non_object_fields() {
    let mut non_object = support::json_value("7");
    assert!(hidden_additional_headers(&mut non_object).is_empty());
    assert_eq!(non_object, support::json_value("7"));
    let mut missing = support::json_value(r#"{"a":1}"#);
    assert!(hidden_additional_headers(&mut missing).is_empty());
    let empty = support::json_value("{}");
    assert_eq!(
        nested(&missing, "_hidden_params", "additional_headers"),
        Some(&empty)
    );
    let mut bad_hidden = support::json_value(r#"{"_hidden_params":"bad"}"#);
    assert!(hidden_additional_headers(&mut bad_hidden).is_empty());
    assert_eq!(
        nested(&bad_hidden, "_hidden_params", "additional_headers"),
        Some(&empty)
    );
    let mut bad_headers = support::json_value(r#"{"_hidden_params":{"additional_headers":5}}"#);
    assert!(hidden_additional_headers(&mut bad_headers).is_empty());
    assert_eq!(
        nested(&bad_headers, "_hidden_params", "additional_headers"),
        Some(&empty)
    );
    let mut existing =
        support::json_value(r#"{"_hidden_params":{"additional_headers":{"x-existing":"keep"}}}"#);
    let mut headers = hidden_additional_headers(&mut existing);
    assert_eq!(
        headers.get("x-existing"),
        Some(&Json::Text(String::from("keep")))
    );
    let _replaced = headers.insert(String::from("x-test"), Json::Text(String::from("yes")));
    write_hidden_headers(&mut existing, &headers).expect("the headers write");
    assert_eq!(
        header_value(&existing, "x-test").and_then(JsonValue::as_str),
        Some("yes")
    );
    assert_eq!(
        header_value(&existing, "x-existing").and_then(JsonValue::as_str),
        Some("keep")
    );
    let mut plain = support::json_value(r#"{"id":"r"}"#);
    write_hidden_headers(&mut plain, &headers).expect("a missing hidden field is kept");
    assert_eq!(plain, support::json_value(r#"{"id":"r"}"#));
    let mut scalar = support::json_value("7");
    write_hidden_headers(&mut scalar, &headers).expect("a scalar response is kept");
    assert_eq!(scalar, support::json_value("7"));
    let mut wrong_hidden = support::json_value(r#"{"_hidden_params":"bad"}"#);
    write_hidden_headers(&mut wrong_hidden, &headers).expect("a non-object hidden field is kept");
    assert_eq!(
        wrong_hidden,
        support::json_value(r#"{"_hidden_params":"bad"}"#)
    );
    assert!(response_has_hidden_params(&support::json_value(
        r#"{"_hidden_params":null}"#
    )));
    assert!(response_has_hidden_params(&support::json_value(
        r#"{"_hidden_params":{}}"#
    )));
    assert!(!response_has_hidden_params(&support::json_value("{}")));
    assert!(!response_has_hidden_params(&support::json_value("[]")));
}

#[test]
fn limiter_gate_error_maps_missing_batch_limiter() {
    let error = gate_error(RateLimitPreCallError::MissingBatchLimiter {
        call_type: CallType::AcreateBatch,
    });
    let exception = support::proxy_exception(error);
    assert_eq!(
        exception.message,
        "the batch rate limiter is not registered for AcreateBatch"
    );
    assert_eq!(exception.code, "503");
    assert_eq!(exception.openai_code.as_deref(), Some("503"));
    assert_eq!(exception.error_type, "internal_server_error");
    assert!(exception.param.is_none());
    assert!(exception.headers.is_empty());
}

#[test]
fn limiter_gate_error_maps_rate_limit_rejection() {
    let error = PreCallHookError::RateLimited(Box::new(rate_limited_error("slow down")));
    let exception = support::proxy_exception(gate_error(RateLimitPreCallError::Hook(error)));
    assert_eq!(exception.message, "slow down");
    assert_eq!(exception.code, "429");
    assert_eq!(exception.openai_code.as_deref(), Some("429"));
    assert_eq!(exception.error_type, "rate_limit_error");
    assert_eq!(
        exception.headers.get("retry-after"),
        Some(&String::from("0"))
    );
    assert_eq!(
        exception.headers.get("x-ratelimit-reset"),
        Some(&String::from("9"))
    );
}

#[test]
fn limiter_gate_error_maps_unverifiable_rejections() {
    let cases = [
        (401_u16, "authentication_error"),
        (403_u16, "permission_error"),
        (404_u16, "invalid_request_error"),
        (429_u16, "rate_limit_error"),
        (503_u16, "internal_server_error"),
    ];
    cases.into_iter().for_each(|(status, error_type)| {
        let detail = BTreeMap::from([(String::from("error"), String::from("details"))]);
        let error = unverifiable_error(status, detail);
        let exception = support::proxy_exception(gate_error(RateLimitPreCallError::Hook(error)));
        let expected_code = status.to_string();
        assert_eq!(exception.message, "details");
        assert_eq!(exception.code, expected_code);
        assert_eq!(
            exception.openai_code.as_deref(),
            Some(expected_code.as_str())
        );
        assert_eq!(exception.error_type, error_type);
        assert!(exception.headers.is_empty());
    });
    let empty = unverifiable_error(503_u16, BTreeMap::new());
    let exception = support::proxy_exception(gate_error(RateLimitPreCallError::Hook(empty)));
    assert_eq!(exception.message, UNVERIFIABLE_MESSAGE);
    assert_eq!(exception.code, "503");
}

#[test]
fn limiter_gate_error_maps_unusable_unverifiable_status() {
    let detail = BTreeMap::from([(String::from("error"), String::from("details"))]);
    let error = unverifiable_error(7000_u16, detail);
    let cause = StatusCode::from_u16(7000_u16).expect_err("7000 is not an HTTP status");
    let exception = support::proxy_exception(gate_error(RateLimitPreCallError::Hook(error)));
    assert_eq!(
        exception.message,
        format!(
            "the fail-closed rate-limit rejection carries status 7000 that HTTP cannot carry: {cause}"
        )
    );
    assert_eq!(exception.code, "500");
    assert_eq!(exception.openai_code.as_deref(), Some("500"));
    assert_eq!(exception.error_type, "internal_server_error");
}

#[test]
fn limiter_gate_error_maps_other_hook_error_and_internal_error() {
    let source = PreCallHookError::AdmissionTaskLost;
    let message = source.to_string();
    let exception = support::proxy_exception(gate_error(RateLimitPreCallError::Hook(source)));
    assert_eq!(exception.message, message);
    assert_eq!(exception.code, "500");
    assert_eq!(exception.openai_code.as_deref(), Some("500"));
    assert_eq!(exception.error_type, "internal_server_error");
    let exception = support::proxy_exception(proxy_error(
        500,
        String::from("the hook broke"),
        BTreeMap::new(),
    ));
    assert_eq!(exception.message, "the hook broke");
    assert_eq!(exception.code, "500");
    assert_eq!(exception.openai_code.as_deref(), Some("500"));
    assert_eq!(exception.error_type, "internal_server_error");
    assert!(exception.headers.is_empty());
}
