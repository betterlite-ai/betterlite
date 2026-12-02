#![cfg(test)]

mod support;

use axum::body::{Body, Bytes};
use axum::http::Request;
use axum::http::StatusCode;
use futures_util::stream;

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

#[tokio::test]
async fn compact_aliases() {
    for path in COMPACT_PATHS {
        let harness = required();
        let uri = format!("{path}?model=wrong");
        let (status, bytes) = call(&harness.router, post(&uri, COMPACT_BODY)).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(body_json(&bytes), parsed(COMPACT_REPLY));
        assert_single_pre_call(&harness.pre_call, path);
        assert_single_compact(&harness.compact, path);
    }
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
    let request = &calls[0].request;
    let messages = request.messages.as_ref().unwrap();
    let expected =
        parsed(r#"[{"role":"system","content":"be brief"},{"role":"user","content":"hi"}]"#);
    assert_eq!(as_json(messages), expected);
    let expected_tools = parsed(r#"[{"type":"function","function":{"name":"f"}}]"#);
    assert_eq!(as_json(request.tools.as_ref().unwrap()), expected_tools);

    let harness = required();
    let body = r#"{"model":"gpt-4o","input":[{"role":"user","content":"hi"}],"instructions":""}"#;
    let (status, _bytes) = call(&harness.router, post(INPUT_PRIMARY, body)).await;
    assert_eq!(status, StatusCode::OK);
    let calls = harness.counter.calls();
    let messages = calls[0].request.messages.as_ref().unwrap();
    assert_eq!(
        as_json(messages),
        parsed(r#"[{"role":"user","content":"hi"}]"#)
    );
}

#[tokio::test]
async fn model_validation() {
    let bodies = [
        r#"{"input":"Hello"}"#,
        r#"{"model":null,"input":"Hello"}"#,
        r#"{"model":7,"input":"Hello"}"#,
        r#"{"model":"","input":"Hello"}"#,
    ];
    for path in INPUT_TOKENS_PATHS {
        for body in bodies {
            let harness = required();
            let (status, bytes) = call(&harness.router, post(path, body)).await;
            assert_eq!(status, StatusCode::BAD_REQUEST);
            assert_eq!(body_json(&bytes), parsed(MISSING_MODEL));
            assert!(harness.counter.calls().is_empty());
        }
    }
}

#[tokio::test]
async fn input_validation() {
    let cases = [
        (r#"{"model":"gpt-4o"}"#, MISSING_INPUT),
        (r#"{"model":"gpt-4o","input":null}"#, MISSING_INPUT),
        (r#"{"model":"gpt-4o","input":""}"#, EMPTY_INPUT),
        (r#"{"model":"gpt-4o","input":[]}"#, EMPTY_INPUT),
    ];
    for path in INPUT_TOKENS_PATHS {
        for (body, expected) in cases {
            let harness = required();
            let (status, bytes) = call(&harness.router, post(path, body)).await;
            assert_eq!(status, StatusCode::BAD_REQUEST);
            assert_eq!(body_json(&bytes), parsed(expected));
            assert!(harness.counter.calls().is_empty());
        }
    }
}

#[tokio::test]
async fn conversion_validation() {
    let cases = [
        r#"{"model":"gpt-4o","input":[1]}"#,
        r#"{"model":"gpt-4o","input":"hi","tools":"not-a-list"}"#,
        r#"{"model":"gpt-4o","input":"hi","instructions":42}"#,
    ];
    for body in cases {
        let harness = required();
        let (status, bytes) = call(&harness.router, post(INPUT_PRIMARY, body)).await;
        assert_eq!(status, StatusCode::BAD_REQUEST);
        assert_conversion_error(&body_json(&bytes));
        assert!(harness.counter.calls().is_empty());
    }
}

#[tokio::test]
async fn runtime_shapes() {
    let harness = required();
    let body = r#"{"model":"gpt-4o","input":42}"#;
    let (status, bytes) = call(&harness.router, post(INPUT_PRIMARY, body)).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body_json(&bytes), parsed(TOKEN_REPLY));
    let calls = harness.counter.calls();
    assert!(calls[0].request.messages.as_ref().unwrap().is_empty());

    let harness = required();
    let body = r#"{"model":"does-not-exist","input":"Hello"}"#;
    let (status, _bytes) = call(&harness.router, post(INPUT_PRIMARY, body)).await;
    assert_eq!(status, StatusCode::OK);
    let calls = harness.counter.calls();
    assert_eq!(calls[0].request.model, "does-not-exist");
}

#[tokio::test]
async fn authentication() {
    for path in COMPACT_PATHS.into_iter().chain(INPUT_TOKENS_PATHS) {
        let harness = required();
        let (status, bytes) = call(&harness.router, unauthenticated(path, COMPACT_BODY)).await;
        assert_eq!(status, StatusCode::UNAUTHORIZED);
        assert_eq!(body_json(&bytes), parsed(MISSING_KEY));
        let (status, bytes) = call(&harness.router, with_key_header(path, COMPACT_BODY)).await;
        assert_eq!(status, StatusCode::UNAUTHORIZED);
        assert_eq!(body_json(&bytes), parsed(MISSING_KEY));
        assert!(harness.pre_call.calls().is_empty());
        assert!(harness.compact.calls().is_empty());
        assert!(harness.counter.calls().is_empty());

        let (status, _bytes) = call(&harness.router, post(path, COMPACT_BODY)).await;
        assert_eq!(status, StatusCode::OK);
    }
}

#[tokio::test]
async fn route_table_is_post_only_under_both_aliases() {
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
    for path in COMPACT_PATHS.into_iter().chain(INPUT_TOKENS_PATHS) {
        let harness = required();
        let (status, _bytes) = call(&harness.router, get(path)).await;
        assert_eq!(status, StatusCode::METHOD_NOT_ALLOWED);
        assert!(harness.pre_call.calls().is_empty());
        assert!(harness.compact.calls().is_empty());
        assert!(harness.counter.calls().is_empty());
    }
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

    let harness = required();
    let request = cached_post(COMPACT_PRIMARY, "not json at all", COMPACT_BODY);
    let (status, bytes) = call(&harness.router, request).await;
    assert_eq!(status, StatusCode::OK);
    assert_single_pre_call(&harness.pre_call, COMPACT_PRIMARY);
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
        Err::<Bytes, _>(axum::Error::new(std::io::Error::other("boom")))
    }));
    let request = Request::from_parts(parts, broken);
    let (status, bytes) = call(&harness.router, request).await;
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
    let (status, _bytes) = call(
        &harness.router,
        unauthenticated(COMPACT_PRIMARY, COMPACT_BODY),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_single_pre_call(&harness.pre_call, COMPACT_PRIMARY);
}
