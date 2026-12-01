use rstest::rstest;

use crate::api::api_boundaries::{ApiLimitError, ApiLimits};

use super::support::{CHAT, CHAT_ROW, Fixture, ParseInput, row_json};

use super::super::decode::DecodeError;
use super::super::decode_executed_batch_input;
use super::super::parse::{
    AcceptEveryBody, BatchEndpoint, InvalidBatchInput, ParsedBatchInput, parse_batch_input,
    validate_endpoint,
};
use super::super::row::proxy_exception_status;

#[rstest]
#[case::a_get_row(r#"{"custom_id":"a","method":"GET","url":"/v1/chat/completions","body":{}}"#)]
#[case::a_lowercase_post(
    r#"{"custom_id":"a","method":"post","url":"/v1/chat/completions","body":{}}"#
)]
#[case::an_unknown_field(
    r#"{"custom_id":"a","method":"POST","url":"/v1/chat/completions","body":{},"stream":false}"#
)]
#[case::a_list_body(r#"{"custom_id":"a","method":"POST","url":"/v1/chat/completions","body":[]}"#)]
#[case::a_missing_url(r#"{"custom_id":"a","method":"POST","body":{}}"#)]
#[case::a_number_custom_id(
    r#"{"custom_id":5,"method":"POST","url":"/v1/chat/completions","body":{}}"#
)]
#[case::trailing_bytes(
    r#"{"custom_id":"a","method":"POST","url":"/v1/chat/completions","body":{}} {}"#
)]
#[case::an_empty_row("")]
#[case::a_json_list("[1, 2]")]
fn a_row_must_match_the_declared_schema(#[case] raw: &str) {
    let fixture = Fixture::new(&[], None, &[], false);
    assert_eq!(fixture.decode(raw), None);
}

#[test]
fn a_malformed_row_names_the_field() {
    let missing_url = decode_executed_batch_input(
        br#"{"custom_id":"a","method":"POST","body":{}}"#,
        &ApiLimits::default(),
    )
    .expect_err("the row has no url");
    let DecodeError::Invalid { reason, source } = missing_url else {
        panic!("a schema failure is not a byte limit");
    };
    assert!(reason.contains("url"), "{reason}");
    assert!(source.is_data(), "{source}");
    let mistyped = decode_executed_batch_input(
        br#"{"custom_id":5,"method":"POST","url":"/v1/chat/completions","body":{}}"#,
        &ApiLimits::default(),
    )
    .expect_err("the custom id is a number");
    let DecodeError::Invalid {
        reason: mistyped_reason,
        ..
    } = mistyped
    else {
        panic!("a schema failure is not a byte limit");
    };
    assert!(mistyped_reason.contains("custom_id"), "{mistyped_reason}");
}

#[rstest]
#[case::a_line_feed("\n")]
#[case::a_carriage_return("\r")]
#[case::a_carriage_return_line_feed("\r\n")]
fn a_line_break_counts_once(#[case] separator: &str) {
    let content = format!(
        "{}{separator}{}",
        row_json("a", CHAT, r#"{"model":"m"}"#),
        row_json("b", "/v1/embeddings", r#"{"model":"m"}"#),
    );
    let parsed = parse_batch_input(
        content.as_bytes(),
        BatchEndpoint::ChatCompletions,
        &AcceptEveryBody,
        &ApiLimits::default(),
    )
    .expect("the parser cannot hit a limit here");
    let ParsedBatchInput::Invalid(invalid) = parsed else {
        panic!("the second row names another endpoint");
    };
    assert_eq!(invalid.line_number, Some(2));
}

#[rstest]
#[case::a_vertical_tab(b'\x0b')]
#[case::a_form_feed(b'\x0c')]
#[case::a_file_separator(b'\x1c')]
fn a_byte_outside_the_line_breaks_keeps_both_rows_on_one_line(#[case] separator: u8) {
    let mut content = row_json("a", CHAT, r#"{"model":"m"}"#).into_bytes();
    content.push(separator);
    content.extend_from_slice(row_json("b", CHAT, r#"{"model":"m"}"#).as_bytes());
    let parsed = parse_batch_input(
        &content,
        BatchEndpoint::ChatCompletions,
        &AcceptEveryBody,
        &ApiLimits::default(),
    )
    .expect("the parser cannot hit a limit here");
    let ParsedBatchInput::Invalid(invalid) = parsed else {
        panic!("the separator does not end a row");
    };
    assert_eq!(invalid.line_number, Some(1));
}

#[rstest]
#[case::a_vertical_tab(b'\x0b')]
#[case::a_form_feed(b'\x0c')]
fn a_whitespace_only_line_is_skipped(#[case] blank: u8) {
    let content = format!(
        "{}\n{}\n{}",
        row_json("a", CHAT, r#"{"model":"m"}"#),
        char::from(blank),
        row_json("b", "/v1/embeddings", r#"{"model":"m"}"#),
    );
    let parsed = parse_batch_input(
        content.as_bytes(),
        BatchEndpoint::ChatCompletions,
        &AcceptEveryBody,
        &ApiLimits::default(),
    )
    .expect("the parser cannot hit a limit here");
    let ParsedBatchInput::Invalid(invalid) = parsed else {
        panic!("the second row names another endpoint");
    };
    assert_eq!(invalid.line_number, Some(3));
}

#[test]
fn distinct_custom_ids_keep_every_row() {
    let content = format!(
        "{}\n{}",
        row_json("a", CHAT, r#"{"model":"m"}"#),
        row_json("b", CHAT, r#"{"model":"m","messages":[]}"#),
    );
    let parsed = parse_batch_input(
        content.as_bytes(),
        BatchEndpoint::ChatCompletions,
        &AcceptEveryBody,
        &ApiLimits::default(),
    )
    .expect("the parser cannot hit a limit here");
    let ParsedBatchInput::Lines(lines) = parsed else {
        panic!("both custom ids are distinct");
    };
    assert_eq!(lines.len(), 2);
}

#[test]
fn the_first_invalid_row_is_the_one_reported() {
    let content = format!(
        "{}\n{}",
        row_json("a", "/v1/embeddings", r#"{"model":"m"}"#),
        row_json("b", "/v1/completions", r#"{"model":"m"}"#),
    );
    let parsed = parse_batch_input(
        content.as_bytes(),
        BatchEndpoint::ChatCompletions,
        &AcceptEveryBody,
        &ApiLimits::default(),
    )
    .expect("the parser cannot hit a limit here");
    let ParsedBatchInput::Invalid(invalid) = parsed else {
        panic!("both rows name another endpoint");
    };
    assert_eq!(invalid.line_number, Some(1));
}

#[test]
fn duplicate_custom_ids_are_refused() {
    let row = row_json("a", CHAT, r#"{"model":"m"}"#);
    let content = format!("{row}\n{row}");
    let parsed = parse_batch_input(
        content.as_bytes(),
        BatchEndpoint::ChatCompletions,
        &AcceptEveryBody,
        &ApiLimits::default(),
    )
    .expect("the parser cannot hit a limit here");
    let ParsedBatchInput::Invalid(invalid) = parsed else {
        panic!("the custom id repeats");
    };
    assert_eq!(invalid.line_number, None);
    assert_eq!(invalid.reason, "custom_id \"a\" is used more than once");
}

#[test]
fn an_empty_file_is_an_invalid_input() {
    let blank = parse_batch_input(
        b"\n \r\n\t\n",
        BatchEndpoint::ChatCompletions,
        &AcceptEveryBody,
        &ApiLimits::default(),
    )
    .expect("the parser cannot hit a limit here");
    let ParsedBatchInput::Invalid(invalid) = blank else {
        panic!("the file holds no requests");
    };
    assert_eq!(invalid.describe(), "the input file has no requests");
    let empty = parse_batch_input(
        b"",
        BatchEndpoint::ChatCompletions,
        &AcceptEveryBody,
        &ApiLimits::default(),
    )
    .expect("the parser cannot hit a limit here");
    let ParsedBatchInput::Invalid(invalid_empty) = empty else {
        panic!("the file holds no requests");
    };
    assert_eq!(invalid_empty.line_number, None);
}

#[test]
fn the_default_parser_admits_every_body() {
    let content = row_json("a", CHAT, r#"{"model":"m","api_base":"http://any.test"}"#);
    let parsed = parse_batch_input(
        content.as_bytes(),
        BatchEndpoint::ChatCompletions,
        &AcceptEveryBody,
        &ApiLimits::default(),
    )
    .expect("the parser cannot hit a limit here");
    let ParsedBatchInput::Lines(lines) = parsed else {
        panic!("the default rejection admits the row");
    };
    assert_eq!(lines.len(), 1);
}

#[rstest]
#[case::top_level_api_base(
    r#"{"custom_id":"a","method":"POST","url":"/v1/chat/completions","body":{"model":"m","api_base":"http://evil.test"}}"#,
    false
)]
#[case::an_api_base_under_the_opt_in(
    r#"{"custom_id":"a","method":"POST","url":"/v1/chat/completions","body":{"model":"m","api_base":"http://evil.test"}}"#,
    true
)]
#[case::a_nested_embedding_config(
    r#"{"custom_id":"a","method":"POST","url":"/v1/chat/completions","body":{"model":"m","litellm_embedding_config":{"api_base":"http://evil.test"}}}"#,
    false
)]
#[case::a_nested_extra_body(
    r#"{"custom_id":"a","method":"POST","url":"/v1/chat/completions","body":{"model":"m","extra_body":{"api_base":"http://evil.test"}}}"#,
    false
)]
#[case::a_model_list_under_the_opt_in(
    r#"{"custom_id":"a","method":"POST","url":"/v1/chat/completions","body":{"model":"m","model_list":[]}}"#,
    true
)]
#[case::a_truthy_stream(
    r#"{"custom_id":"a","method":"POST","url":"/v1/chat/completions","body":{"model":"m","stream":true}}"#,
    false
)]
#[case::a_truthy_object(
    r#"{"custom_id":"a","method":"POST","url":"/v1/chat/completions","body":{"model":"m","stream":{"include_usage":true}}}"#,
    false
)]
#[case::a_streaming_string(
    r#"{"custom_id":"a","method":"POST","url":"/v1/chat/completions","body":{"model":"m","stream":"no"}}"#,
    false
)]
fn an_unsafe_body_is_refused(#[case] content: &str, #[case] allow: bool) {
    let fixture = Fixture::new(&[], None, &[], false);
    assert_eq!(
        fixture.parse_invalid(ParseInput {
            content,
            endpoint: BatchEndpoint::ChatCompletions,
            model: "m",
            allow,
        }),
        Some(1)
    );
}

#[rstest]
#[case::a_false_flag(r#"{"model":"m","stream":false}"#)]
#[case::a_zero(r#"{"model":"m","stream":0}"#)]
#[case::an_empty_string(r#"{"model":"m","stream":""}"#)]
#[case::an_empty_list(r#"{"model":"m","stream":[]}"#)]
#[case::an_empty_object(r#"{"model":"m","stream":{}}"#)]
#[case::a_null(r#"{"model":"m","stream":null}"#)]
fn a_falsy_stream_is_admitted(#[case] row_body: &str) {
    let fixture = Fixture::new(&[], None, &[], false);
    let content = row_json("a", CHAT, row_body);
    let lines = fixture.parse_lines(ParseInput {
        content: &content,
        endpoint: BatchEndpoint::ChatCompletions,
        model: "m",
        allow: false,
    });
    assert_eq!(lines.len(), 1);
}

#[rstest]
#[case::chat(BatchEndpoint::ChatCompletions, "/v1/chat/completions")]
#[case::embeddings(BatchEndpoint::Embeddings, "/v1/embeddings")]
#[case::completions(BatchEndpoint::Completions, "/v1/completions")]
#[case::responses(BatchEndpoint::Responses, "/v1/responses")]
fn every_supported_endpoint_is_valid(#[case] endpoint: BatchEndpoint, #[case] route: &str) {
    assert_eq!(validate_endpoint(Some(route)), Ok(endpoint));
}

#[test]
fn an_unknown_endpoint_is_a_400() {
    let exception = validate_endpoint(Some("/v1/batches")).expect_err("the route is not supported");
    assert_eq!(exception.error_type, "invalid_request_error");
    assert_eq!(exception.param, None);
    assert_eq!(proxy_exception_status(&exception), 400);
    assert!(
        exception
            .message
            .contains("is not supported for a LiteLLM-executed batch")
    );
    let missing = validate_endpoint(None).expect_err("a missing endpoint is not supported");
    assert_eq!(
        missing.message,
        "endpoint None is not supported for a LiteLLM-executed batch"
    );
}

#[test]
fn invalid_input_describes_its_line() {
    let numbered = InvalidBatchInput {
        line_number: Some(3),
        reason: "bad row".to_owned(),
    };
    assert_eq!(numbered.describe(), "line 3: bad row");
    let unnumbered = InvalidBatchInput {
        line_number: None,
        reason: "the input file has no requests".to_owned(),
    };
    assert_eq!(unnumbered.describe(), "the input file has no requests");
}

#[test]
fn the_decoder_honors_the_json_boundary() {
    let limits = ApiLimits {
        max_json_bytes: 4,
        max_event_bytes: 1024,
        max_items: 16,
    };
    let error = decode_executed_batch_input(CHAT_ROW.as_bytes(), &limits)
        .expect_err("the row is over the boundary");
    assert!(matches!(error, DecodeError::Limit(_)));
}

#[test]
fn the_parser_honors_the_event_boundary() {
    let limits = ApiLimits {
        max_json_bytes: 1024,
        max_event_bytes: 4,
        max_items: 16,
    };
    let error = parse_batch_input(
        CHAT_ROW.as_bytes(),
        BatchEndpoint::ChatCompletions,
        &AcceptEveryBody,
        &limits,
    )
    .expect_err("the row is over the boundary");
    assert!(matches!(error, ApiLimitError::EventTooLarge { .. }));
}

#[test]
fn the_parser_honors_the_item_boundary() {
    let limits = ApiLimits {
        max_json_bytes: 1024,
        max_event_bytes: 1024,
        max_items: 0,
    };
    let error = parse_batch_input(
        CHAT_ROW.as_bytes(),
        BatchEndpoint::ChatCompletions,
        &AcceptEveryBody,
        &limits,
    )
    .expect_err("the row is over the boundary");
    assert!(matches!(error, ApiLimitError::TooManyItems { .. }));
}
