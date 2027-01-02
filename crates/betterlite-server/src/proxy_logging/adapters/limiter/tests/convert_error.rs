#[rstest]
#[case::decisions(EndpointType::Decisions, CapEndpoint::Decisions)]
#[case::vertex_ai(EndpointType::VertexAi, CapEndpoint::Generic)]
#[case::gemini(EndpointType::Gemini, CapEndpoint::Generic)]
#[case::anthropic(EndpointType::Anthropic, CapEndpoint::Generic)]
#[case::open_ai(EndpointType::OpenAi, CapEndpoint::Generic)]
#[case::tinyfish(EndpointType::Tinyfish, CapEndpoint::Generic)]
#[case::generic(EndpointType::Generic, CapEndpoint::Generic)]
fn limiter_cap_endpoint_maps_decisions_and_generic(
    #[case] endpoint: EndpointType,
    #[case] expected: CapEndpoint,
) {
    assert_eq!(cap_endpoint(endpoint), expected);
}

#[tokio::test]
async fn limiter_read_and_write_request_data_round_trips() {
    let fixture = support::limiter_fixture();
    let auth = support::limited_auth();
    let mut raw = support::data(
        r#"{"model":"gpt-test","litellm_call_id":"round-trip","messages":[{"role":"user","content":"hi"}],"_extra":{"a":[null,false,3,""]},"optional":null}"#,
    );
    let mut expected = raw.clone();
    expected.insert(String::from("max_tokens"), JsonValue::from(25_i64));
    support::admit_with_endpoint(
        &fixture,
        &auth,
        &mut raw,
        CallType::Acompletion,
        EndpointType::Generic,
    )
    .await
    .expect("the pre-call gate admits the request");
    assert_eq!(raw, expected);
}

#[test]
fn limiter_decision_usage_parse_shapes() {
    assert!(decision_usage(None).is_none());
    let text = support::decision_json(r#""plain""#);
    assert!(decision_usage(Some(&text)).is_none());
    let list = support::decision_json("[]");
    assert!(decision_usage(Some(&list)).is_none());
    let bad = support::decision_json(r#"{"prompt_tokens":"bad"}"#);
    assert!(decision_usage(Some(&bad)).is_none());
    let invalid = support::decision_json(r#"{"prompt_tokens_details":{"cached_tokens":"bad"}}"#);
    assert!(decision_usage(Some(&invalid)).is_none());
    let good = support::decision_json(COMBINED_USAGE);
    let usage = decision_usage(Some(&good)).expect("the decision usage parses");
    assert_eq!(usage.total_tokens, 4_u64);
    let details = support::decision_json(
        r#"{"prompt_tokens_details":{"cached_tokens":null},"input_tokens_details":{"cached_tokens":3}}"#,
    );
    let parsed = decision_usage(Some(&details)).unwrap();
    assert_eq!(parsed.prompt_tokens_details.unwrap().cached_tokens, 0);
    assert_eq!(parsed.input_tokens_details.unwrap().cached_tokens, 3);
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
    let empty_usage = response_usage(Some(&empty)).expect("an empty usage parses");
    assert_eq!(empty_usage.total_tokens, 0_u64);
    let response = support::decision_json(RESPONSE_USAGE);
    let usage = response_usage(Some(&response)).expect("the response usage parses");
    assert_eq!(usage.total_tokens, 20_u64);
    assert_eq!(usage.prompt_tokens, 5_u64);
    assert_eq!(usage.completion_tokens, 15_u64);
    let details =
        support::decision_json(r#"{"usage":{"input_tokens_details":{"cached_tokens":null}}}"#);
    let parsed = response_usage(Some(&details)).unwrap();
    assert_eq!(parsed.input_tokens_details.unwrap().cached_tokens, 0);
}

#[rstest]
#[case::validating("validating", BatchStatus::Validating)]
#[case::failed("failed", BatchStatus::Failed)]
#[case::in_progress("in_progress", BatchStatus::InProgress)]
#[case::finalizing("finalizing", BatchStatus::Finalizing)]
#[case::completed("completed", BatchStatus::Completed)]
#[case::expired("expired", BatchStatus::Expired)]
#[case::cancelling("cancelling", BatchStatus::Cancelling)]
#[case::cancelled("cancelled", BatchStatus::Cancelled)]
#[case::complete("complete", BatchStatus::Completed)]
#[case::uppercase_complete("COMPLETE", BatchStatus::Completed)]
#[case::uppercase_progress("IN_PROGRESS", BatchStatus::InProgress)]
#[case::unknown("paused", BatchStatus::Validating)]
fn limiter_batch_response_view_parses_status_and_rejects_other_shapes(
    #[case] status: &str,
    #[case] expected: BatchStatus,
) {
    let wire = format!(r#"{{"object":"batch","id":"batch-1","status":"{status}"}}"#);
    let view = batch_response_view(&support::json_value(&wire)).expect("the batch view parses");
    assert_eq!(
        view,
        BatchResponseView {
            id: String::from("batch-1"),
            status: expected,
        }
    );
    let other = format!(r#"{{"object":"other","id":"batch-1","status":"{status}"}}"#);
    assert!(batch_response_view(&support::json_value(&other)).is_none());
}

#[rstest]
#[case::null("null")]
#[case::number("5")]
#[case::string(r#""batch""#)]
#[case::empty("{}")]
#[case::missing_id(r#"{"object":"batch","status":"completed"}"#)]
#[case::numeric_id(r#"{"object":"batch","id":5,"status":"completed"}"#)]
#[case::missing_status(r#"{"object":"batch","id":"batch-1"}"#)]
#[case::numeric_status(r#"{"object":"batch","id":"batch-1","status":5}"#)]
fn limiter_batch_response_rejects_incomplete_objects(#[case] wire: &str) {
    assert!(batch_response_view(&support::json_value(wire)).is_none());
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
}

#[test]
fn limiter_hidden_headers_preserve_existing_values_and_skip_non_objects() {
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
}

#[test]
fn limiter_hidden_params_presence_includes_explicit_null() {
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
        call_type: HookCallType::Known(CallType::AcreateBatch),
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

#[rstest]
#[case::unauthorized(401_u16, "authentication_error")]
#[case::forbidden(403_u16, "permission_error")]
#[case::missing(404_u16, "invalid_request_error")]
#[case::limited(429_u16, "rate_limit_error")]
#[case::unavailable(503_u16, "internal_server_error")]
fn limiter_gate_error_maps_unverifiable_rejections(#[case] status: u16, #[case] error_type: &str) {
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
}

#[test]
fn limiter_gate_error_uses_default_message_for_empty_detail() {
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
    let internal = support::proxy_exception(proxy_error(
        500,
        String::from("the hook broke"),
        BTreeMap::new(),
    ));
    assert_eq!(internal.message, "the hook broke");
    assert_eq!(internal.code, "500");
    assert_eq!(internal.openai_code.as_deref(), Some("500"));
    assert_eq!(internal.error_type, "internal_server_error");
    assert!(internal.headers.is_empty());
}
