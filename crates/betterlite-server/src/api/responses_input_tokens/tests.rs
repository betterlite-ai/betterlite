#![cfg(test)]

mod support;

use std::io::Error as IoError;

use axum::Error;
use axum::body::{Body, Bytes};
use axum::http::Request;
use axum::http::StatusCode;
use futures_util::stream;
use rstest::rstest;

use super::ports::Authentication;
use super::{COMPACT_PATHS, INPUT_TOKENS_PATHS, OPENAPI_TAG};
use crate::utility_routes::UtilityRouteError;
use support::{
    COMPACT_BODY, COMPACT_REPLY, EMPTY_INPUT, FakeCompact, FakeCounter, FakePreCall, HANDLED,
    MISSING_INPUT, MISSING_KEY, MISSING_MODEL, as_json, assert_conversion_error,
    assert_single_compact, assert_single_pre_call, body_json, cached_post, call, get, harness_with,
    http_failure, parsed, post, required, unauthenticated, with_key_header, without_cache,
};

const COMPACT_PRIMARY: &str = "/v1/responses/compact";
const INPUT_PRIMARY: &str = "/v1/responses/input_tokens";
const TOKEN_REPLY: &str = r#"{"object":"response.input_tokens","input_tokens":7}"#;

#[tokio::test]
async fn compact_primary() {
    let harness = required();
    let (status, bytes) = call(&harness.router, post(COMPACT_PRIMARY, COMPACT_BODY)).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body_json(&bytes), parsed(COMPACT_REPLY));
    assert_single_pre_call(&harness.pre_call, COMPACT_PRIMARY);
    assert_single_compact(&harness.compact, COMPACT_PRIMARY);
}

#[rstest]
#[case::primary("/v1/responses/compact")]
#[case::alias("/responses/compact")]
#[case::openai_alias("/openai/v1/responses/compact")]
#[tokio::test]
async fn compact_aliases(#[case] path: &'static str) {
    let harness = required();
    let uri = format!("{path}?model=wrong");
    let (status, bytes) = call(&harness.router, post(&uri, COMPACT_BODY)).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body_json(&bytes), parsed(COMPACT_REPLY));
    assert_single_pre_call(&harness.pre_call, path);
    assert_single_compact(&harness.compact, path);
}

#[tokio::test]
async fn string_input() {
    let harness = required();
    let body = r#"{"model":"gpt-4o","input":"Hello"}"#;
    let (status, bytes) = call(&harness.router, post(INPUT_PRIMARY, body)).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body_json(&bytes), parsed(TOKEN_REPLY));
    let calls = harness.counter.calls();
    assert_eq!(calls.len(), 1);
    assert!(calls[0].call_endpoint);
    let request = &calls[0].request;
    assert_eq!(request.model, "gpt-4o");
    assert!(request.prompt.is_none());
    assert!(request.contents.is_none());
    assert!(request.system.is_none());
    assert!(request.tools.is_none());
    let messages = request.messages.as_ref().unwrap();
    assert_eq!(
        as_json(messages),
        parsed(r#"[{"role":"user","content":"Hello"}]"#)
    );
}

#[tokio::test]
async fn list_instructions_tools() {
    let harness = required();
    let body = concat!(
        r#"{"model":"gpt-4o","input":[{"role":"user","content":"hi"}],"#,
        r#""instructions":"be brief","tools":[{"type":"function","function":{"name":"f"}}]}"#
    );
    let (status, _bytes) = call(&harness.router, post(INPUT_PRIMARY, body)).await;
    assert_eq!(status, StatusCode::OK);
    let calls = harness.counter.calls();
    assert_eq!(calls.len(), 1);
    let request = &calls[0].request;
    let messages = request.messages.as_ref().unwrap();
    let expected =
        parsed(r#"[{"role":"system","content":"be brief"},{"role":"user","content":"hi"}]"#);
    assert_eq!(as_json(messages), expected);
    let expected_tools = parsed(r#"[{"type":"function","function":{"name":"f"}}]"#);
    assert_eq!(as_json(request.tools.as_ref().unwrap()), expected_tools);

    let empty_harness = required();
    let empty_body =
        r#"{"model":"gpt-4o","input":[{"role":"user","content":"hi"}],"instructions":""}"#;
    let (empty_status, _empty_bytes) =
        call(&empty_harness.router, post(INPUT_PRIMARY, empty_body)).await;
    assert_eq!(empty_status, StatusCode::OK);
    let empty_calls = empty_harness.counter.calls();
    assert_eq!(empty_calls.len(), 1);
    let empty_messages = empty_calls[0].request.messages.as_ref().unwrap();
    assert_eq!(
        as_json(empty_messages),
        parsed(r#"[{"role":"user","content":"hi"}]"#)
    );
}

#[tokio::test]
async fn reasoning_item_stays_visible_content() {
    let harness = required();
    let body = concat!(
        r#"{"model":"gpt-4o","input":[{"type":"reasoning","id":"rs_1","#,
        r#""summary":[{"type":"summary_text","text":"thinking about it"}]}]}"#
    );
    let (status, _bytes) = call(&harness.router, post(INPUT_PRIMARY, body)).await;
    assert_eq!(status, StatusCode::OK);
    let calls = harness.counter.calls();
    assert_eq!(calls.len(), 1);
    let messages = calls[0].request.messages.as_ref().unwrap();
    assert_eq!(
        as_json(messages),
        parsed(r#"[{"role":"user","content":"thinking about it"}]"#)
    );
}

#[rstest]
#[case::absent_model("/v1/responses/input_tokens", r#"{"input":"Hello"}"#)]
#[case::null_model("/v1/responses/input_tokens", r#"{"model":null,"input":"Hello"}"#)]
#[case::numeric_model("/v1/responses/input_tokens", r#"{"model":7,"input":"Hello"}"#)]
#[case::empty_model("/v1/responses/input_tokens", r#"{"model":"","input":"Hello"}"#)]
#[case::absent_model_on_alias("/responses/input_tokens", r#"{"input":"Hello"}"#)]
#[case::empty_model_on_openai_alias(
    "/openai/v1/responses/input_tokens",
    r#"{"model":"","input":"Hello"}"#
)]
#[tokio::test]
async fn model_validation(#[case] path: &'static str, #[case] body: &'static str) {
    let harness = required();
    let (status, bytes) = call(&harness.router, post(path, body)).await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert_eq!(body_json(&bytes), parsed(MISSING_MODEL));
    assert!(harness.counter.calls().is_empty());
}

#[rstest]
#[case::absent_input("/v1/responses/input_tokens", r#"{"model":"gpt-4o"}"#, MISSING_INPUT)]
#[case::null_input(
    "/v1/responses/input_tokens",
    r#"{"model":"gpt-4o","input":null}"#,
    MISSING_INPUT
)]
#[case::empty_string_input(
    "/v1/responses/input_tokens",
    r#"{"model":"gpt-4o","input":""}"#,
    EMPTY_INPUT
)]
#[case::empty_list_input(
    "/v1/responses/input_tokens",
    r#"{"model":"gpt-4o","input":[]}"#,
    EMPTY_INPUT
)]
#[case::empty_string_input_on_openai_alias(
    "/openai/v1/responses/input_tokens",
    r#"{"model":"gpt-4o","input":""}"#,
    EMPTY_INPUT
)]
#[tokio::test]
async fn input_validation(
    #[case] path: &'static str,
    #[case] body: &'static str,
    #[case] expected: &'static str,
) {
    let harness = required();
    let (status, bytes) = call(&harness.router, post(path, body)).await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert_eq!(body_json(&bytes), parsed(expected));
    assert!(harness.counter.calls().is_empty());
}

#[rstest]
#[case::non_object_item(r#"{"model":"gpt-4o","input":[1]}"#)]
#[case::tools_not_a_list(r#"{"model":"gpt-4o","input":"hi","tools":"not-a-list"}"#)]
#[case::instructions_not_a_string(r#"{"model":"gpt-4o","input":"hi","instructions":42}"#)]
#[tokio::test]
async fn conversion_validation(#[case] body: &'static str) {
    let harness = required();
    let (status, bytes) = call(&harness.router, post(INPUT_PRIMARY, body)).await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert_conversion_error(&body_json(&bytes));
    assert!(harness.counter.calls().is_empty());
}

#[tokio::test]
async fn runtime_shapes() {
    let harness = required();
    let body = r#"{"model":"gpt-4o","input":42}"#;
    let (status, bytes) = call(&harness.router, post(INPUT_PRIMARY, body)).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body_json(&bytes), parsed(TOKEN_REPLY));
    let calls = harness.counter.calls();
    assert_eq!(calls.len(), 1);
    assert!(calls[0].request.messages.as_ref().unwrap().is_empty());

    let unknown_harness = required();
    let unknown_body = r#"{"model":"does-not-exist","input":"Hello"}"#;
    let (unknown_status, _bytes) =
        call(&unknown_harness.router, post(INPUT_PRIMARY, unknown_body)).await;
    assert_eq!(unknown_status, StatusCode::OK);
    let unknown_calls = unknown_harness.counter.calls();
    assert_eq!(unknown_calls.len(), 1);
    assert_eq!(unknown_calls[0].request.model, "does-not-exist");
}

#[rstest]
#[case::compact_primary("/v1/responses/compact")]
#[case::compact_alias("/responses/compact")]
#[case::compact_openai_alias("/openai/v1/responses/compact")]
#[case::input_primary("/v1/responses/input_tokens")]
#[case::input_alias("/responses/input_tokens")]
#[case::input_openai_alias("/openai/v1/responses/input_tokens")]
#[tokio::test]
async fn authentication(#[case] path: &'static str) {
    let harness = required();
    let (missing_status, missing_bytes) =
        call(&harness.router, unauthenticated(path, COMPACT_BODY)).await;
    assert_eq!(missing_status, StatusCode::UNAUTHORIZED);
    assert_eq!(body_json(&missing_bytes), parsed(MISSING_KEY));
    let (invalid_status, invalid_bytes) =
        call(&harness.router, with_key_header(path, COMPACT_BODY)).await;
    assert_eq!(invalid_status, StatusCode::UNAUTHORIZED);
    assert_eq!(body_json(&invalid_bytes), parsed(MISSING_KEY));
    assert!(harness.pre_call.calls().is_empty());
    assert!(harness.compact.calls().is_empty());
    assert!(harness.counter.calls().is_empty());

    let (admitted_status, _bytes) = call(&harness.router, post(path, COMPACT_BODY)).await;
    assert_eq!(admitted_status, StatusCode::OK);
}

#[test]
fn route_table_is_post_only_under_both_aliases() {
    assert_eq!(OPENAPI_TAG, "responses");
    assert_eq!(
        COMPACT_PATHS,
        [
            "/v1/responses/compact",
            "/responses/compact",
            "/openai/v1/responses/compact"
        ]
    );
    assert_eq!(
        INPUT_TOKENS_PATHS,
        [
            "/v1/responses/input_tokens",
            "/responses/input_tokens",
            "/openai/v1/responses/input_tokens"
        ]
    );
}

#[rstest]
#[case::compact_primary("/v1/responses/compact")]
#[case::compact_alias("/responses/compact")]
#[case::compact_openai_alias("/openai/v1/responses/compact")]
#[case::input_primary("/v1/responses/input_tokens")]
#[case::input_alias("/responses/input_tokens")]
#[case::input_openai_alias("/openai/v1/responses/input_tokens")]
#[tokio::test]
async fn every_alias_answers_get_with_method_not_allowed(#[case] path: &'static str) {
    let harness = required();
    let (status, _bytes) = call(&harness.router, get(path)).await;
    assert_eq!(status, StatusCode::METHOD_NOT_ALLOWED);
    assert!(harness.pre_call.calls().is_empty());
    assert!(harness.compact.calls().is_empty());
    assert!(harness.counter.calls().is_empty());
}

#[tokio::test]
async fn compact_provider_failure_reaches_the_exception_port() {
    let failure = http_failure(503);
    let harness = harness_with(
        Authentication::Required,
        FakePreCall::passing(),
        FakeCompact::failing(failure.clone()),
        FakeCounter::answering(7),
    );
    let (status, bytes) = call(&harness.router, post(COMPACT_PRIMARY, COMPACT_BODY)).await;
    assert_eq!(status, StatusCode::BAD_GATEWAY);
    assert_eq!(body_json(&bytes), parsed(HANDLED));
    assert_eq!(harness.compact.calls().len(), 1);
    assert_eq!(harness.compact.exceptions(), vec![failure]);
}

#[tokio::test]
async fn pre_call_failure_skips_the_processor() {
    let failure = http_failure(429);
    let harness = harness_with(
        Authentication::Required,
        FakePreCall::failing(failure.clone()),
        FakeCompact::answering(),
        FakeCounter::answering(7),
    );
    let (status, bytes) = call(&harness.router, post(COMPACT_PRIMARY, COMPACT_BODY)).await;
    assert_eq!(status, StatusCode::BAD_GATEWAY);
    assert_eq!(body_json(&bytes), parsed(HANDLED));
    assert!(harness.compact.calls().is_empty());
    assert_eq!(harness.compact.exceptions(), vec![failure]);
}

#[tokio::test]
async fn counter_failure_uses_the_b196_error_body() {
    let counter = FakeCounter::failing(UtilityRouteError::Detail {
        status: StatusCode::TOO_MANY_REQUESTS,
        message: "slow down".to_owned(),
    });
    let harness = harness_with(
        Authentication::Required,
        FakePreCall::passing(),
        FakeCompact::answering(),
        counter,
    );
    let (status, bytes) = call(&harness.router, post(INPUT_PRIMARY, COMPACT_BODY)).await;
    assert_eq!(status, StatusCode::TOO_MANY_REQUESTS);
    assert_eq!(body_json(&bytes), parsed(r#"{"detail":"slow down"}"#));
}

#[tokio::test]
async fn cached_body_wins_over_the_stream() {
    let harness = required();
    let request = cached_post(
        INPUT_PRIMARY,
        "not json at all",
        r#"{"model":"gpt-4o","input":"Hello"}"#,
    );
    let (status, bytes) = call(&harness.router, request).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body_json(&bytes), parsed(TOKEN_REPLY));

    let compact_harness = required();
    let compact_request = cached_post(COMPACT_PRIMARY, "not json at all", COMPACT_BODY);
    let (compact_status, compact_bytes) = call(&compact_harness.router, compact_request).await;
    assert_eq!(compact_status, StatusCode::OK);
    assert_eq!(body_json(&compact_bytes), parsed(COMPACT_REPLY));
    assert_single_pre_call(&compact_harness.pre_call, COMPACT_PRIMARY);
}

#[tokio::test]
async fn missing_cache_is_an_internal_error() {
    let harness = without_cache();
    let (status, _bytes) = call(&harness.router, post(INPUT_PRIMARY, COMPACT_BODY)).await;
    assert_eq!(status, StatusCode::INTERNAL_SERVER_ERROR);
    assert!(harness.counter.calls().is_empty());
}

#[tokio::test]
async fn unreadable_body_is_a_read_failure() {
    let harness = required();
    let request = post(INPUT_PRIMARY, COMPACT_BODY);
    let (parts, _body) = request.into_parts();
    let broken = Body::from_stream(stream::once(async {
        Err::<Bytes, _>(Error::new(IoError::other("boom")))
    }));
    let broken_request = Request::from_parts(parts, broken);
    let (status, bytes) = call(&harness.router, broken_request).await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    let body = body_json(&bytes);
    assert_eq!(body["error"]["message"].as_str(), Some("boom"));
    assert!(harness.counter.calls().is_empty());
}

#[tokio::test]
async fn optional_authentication_lets_a_keyless_request_through() {
    let harness = harness_with(
        Authentication::Optional,
        FakePreCall::passing(),
        FakeCompact::answering(),
        FakeCounter::answering(7),
    );
    let (status, _bytes) = call(
        &harness.router,
        unauthenticated(INPUT_PRIMARY, COMPACT_BODY),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let (compact_status, _compact_bytes) = call(
        &harness.router,
        unauthenticated(COMPACT_PRIMARY, COMPACT_BODY),
    )
    .await;
    assert_eq!(compact_status, StatusCode::OK);
    assert_single_pre_call(&harness.pre_call, COMPACT_PRIMARY);
}
