use axum::http::StatusCode;
use betterlite_core::api::request_body::ParsedBody;

use super::support::{
    Harness, body_json, compact, json, json_object, request, send, signed_directly, signed_headers,
    state_custom, state_raw, with_body_input,
};

const AGENT_ENDPOINT: &str = "https://bedrock-agent-runtime.us-west-2.amazonaws.com/agents/x";
const PLAIN_BODY: &str = r#"{"inputText":"hi","sessionId":"s-1"}"#;
const SPACED_BODY: &str = "{ \"inputText\" : \"hi\" , \"sessionId\" : \"s-1\" }";

fn harness() -> Harness {
    Harness::with(&[("AWS_REGION_NAME", "us-west-2")], "{}", None)
}

#[tokio::test]
async fn agent_signing_matches_the_direct_signature() {
    let harness = harness();
    let response = send(
        &harness.app,
        request("POST", "/bedrock/agents/x", PLAIN_BODY),
    )
    .await;
    assert_eq!(response.status(), StatusCode::OK);
    let expected = signed_directly(
        "bedrock",
        Some("us-west-2"),
        AGENT_ENDPOINT,
        &compact(PLAIN_BODY),
        &[("Content-Type", "application/json")],
    );
    let seen = harness.routes.seen();
    assert_eq!(seen[0].headers, signed_headers(&expected));
    // the Bedrock route asks for credentials with no region; the region goes only to the signer
    assert_eq!(harness.credentials.regions(), vec![None]);
}

#[tokio::test]
async fn agent_signing_signs_the_serialized_body_and_keeps_those_bytes() {
    let harness = harness();
    let response = send(
        &harness.app,
        request("POST", "/bedrock/agents/x", SPACED_BODY),
    )
    .await;
    assert_eq!(response.status(), StatusCode::OK);
    let serialized = compact(SPACED_BODY);
    let expected = signed_directly(
        "bedrock",
        Some("us-west-2"),
        AGENT_ENDPOINT,
        &serialized,
        &[("Content-Type", "application/json")],
    );
    let seen = harness.routes.seen();
    let state = seen[0].state.as_ref().unwrap();
    assert_eq!(state_raw(state), serialized.into_bytes());
    assert_eq!(state_raw(state), expected.body);
    assert_eq!(state_custom(state), json(SPACED_BODY));
    assert_eq!(seen[0].body, SPACED_BODY.as_bytes());
}

#[tokio::test]
async fn agent_signing_streams_when_the_full_url_holds_stream() {
    let harness = harness();
    let streamed = send(
        &harness.app,
        request("POST", "/bedrock/agents/x/stream", "{}"),
    )
    .await;
    assert_eq!(streamed.status(), StatusCode::OK);
    let plain = send(&harness.app, request("POST", "/bedrock/agents/x", "{}")).await;
    assert_eq!(plain.status(), StatusCode::OK);
    let named = send(
        &harness.app,
        request("POST", "/bedrock/agents/streaming-agent/x", "{}"),
    )
    .await;
    assert_eq!(named.status(), StatusCode::OK);
    let seen = harness.routes.seen();
    assert_eq!(seen[0].streaming, Some(true));
    assert_eq!(seen[1].streaming, Some(false));
    assert_eq!(seen[2].streaming, Some(true));
}

#[tokio::test]
async fn agent_signing_does_not_read_the_stream_key_of_the_body() {
    let harness = harness();
    let response = send(
        &harness.app,
        request("POST", "/bedrock/agents/x", r#"{"stream":true}"#),
    )
    .await;
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(harness.routes.seen()[0].streaming, Some(false));
}

#[tokio::test]
async fn agent_signing_uses_a_body_the_auth_stage_cached() {
    let harness = harness();
    let cached = ParsedBody::from_client_body(json_object(r#"{"marker":"cached"}"#));
    let request = with_body_input(
        request("POST", "/bedrock/agents/x", r#"{"marker":"stream"}"#),
        Some(cached),
    );
    let response = send(&harness.app, request).await;
    assert_eq!(response.status(), StatusCode::OK);
    let seen = harness.routes.seen();
    let state = seen[0].state.as_ref().unwrap();
    assert_eq!(state_custom(state), json(r#"{"marker":"cached"}"#));
    assert_eq!(
        state_raw(state),
        compact(r#"{"marker":"cached"}"#).into_bytes()
    );
    // the cache was used instead of the stream, so the caller's bytes are still there untouched
    assert_eq!(seen[0].body, br#"{"marker":"stream"}"#.to_vec());
}

#[tokio::test]
async fn agent_signing_a_body_error_is_the_reads_own_400() {
    let harness = harness();
    let response = send(&harness.app, request("POST", "/bedrock/agents/x", "{")).await;
    assert_eq!(response.status(), StatusCode::BAD_REQUEST);
    let body = body_json(response).await;
    assert_eq!(
        body.get("error")
            .and_then(|error| error.get("message"))
            .and_then(|message| message.as_str()),
        Some("the request body is not valid JSON")
    );
    assert!(harness.routes.seen().is_empty());
    assert!(harness.credentials.regions().is_empty());
}

#[tokio::test]
async fn agent_signing_a_non_object_body_is_the_reads_own_400() {
    let harness = harness();
    let response = send(&harness.app, request("POST", "/bedrock/agents/x", "[1,2]")).await;
    assert_eq!(response.status(), StatusCode::BAD_REQUEST);
    let body = body_json(response).await;
    assert_eq!(
        body.get("error")
            .and_then(|error| error.get("message"))
            .and_then(|message| message.as_str()),
        Some("the request body must be a JSON object")
    );
    assert!(harness.routes.seen().is_empty());
}

#[tokio::test]
async fn agent_signing_reads_the_stream_when_no_body_was_cached() {
    let harness = harness();
    let request = with_body_input(
        request("POST", "/bedrock/agents/x", r#"{"marker":"stream"}"#),
        None,
    );
    let response = send(&harness.app, request).await;
    assert_eq!(response.status(), StatusCode::OK);
    let seen = harness.routes.seen();
    let state = seen[0].state.as_ref().unwrap();
    assert_eq!(state_custom(state), json(r#"{"marker":"stream"}"#));
    assert_eq!(seen[0].body, compact(r#"{"marker":"stream"}"#).into_bytes());
}
