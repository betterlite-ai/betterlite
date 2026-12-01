use axum::http::StatusCode;
use rstest::rstest;

use super::super::bedrock::agent_target;
use super::support::{
    Harness, caller_key, compact, request_with, send, serialized, signed_directly, signed_headers,
    with_key,
};

const BODY: &str = r#"{"inputText":"hi"}"#;

fn harness() -> Harness {
    Harness::with(&[("AWS_REGION_NAME", "us-west-2")], "{}", None)
}

#[rstest]
#[case("accept-encoding")]
#[case("host")]
#[tokio::test]
async fn agent_headers_keep_caller_headers_and_drop_the_never_forwarded_ones(
    #[case] dropped: &str,
) {
    let harness = harness();
    let request = request_with(
        "POST",
        "/bedrock/agents/x",
        BODY,
        &[
            ("x-caller", "keep"),
            ("accept-encoding", "gzip"),
            ("host", "caller.example"),
            ("authorization", "Bearer caller"),
            ("x-amz-date", "old"),
        ],
    );
    let response = send(&harness.app, request).await;
    assert_eq!(response.status(), StatusCode::OK);
    let seen = harness.routes.seen();
    let headers = &seen[0].headers;
    assert_eq!(
        headers.get("x-caller").map(String::as_str),
        Some("keep"),
        "a caller header survives"
    );
    assert!(
        !headers.contains_key(dropped),
        "{dropped} is never forwarded"
    );
    assert_ne!(
        headers.get("authorization").map(String::as_str),
        Some("Bearer caller"),
        "the signed authorization wins"
    );
    assert_ne!(
        headers.get("x-amz-date").map(String::as_str),
        Some("old"),
        "the signed date wins"
    );
    assert!(headers.contains_key("authorization"));
    assert!(headers.contains_key("x-amz-date"));
}

// botocore's prepared request carries the body's Content-Length, so the signed header wins over the caller's
#[tokio::test]
async fn agent_headers_replace_the_callers_content_length() {
    let harness = harness();
    let response = send(
        &harness.app,
        request_with(
            "POST",
            "/bedrock/agents/x",
            BODY,
            &[("content-length", "999")],
        ),
    )
    .await;
    assert_eq!(response.status(), StatusCode::OK);
    let headers = &harness.routes.seen()[0].headers;
    let signed_length = compact(BODY).len().to_string();
    assert_eq!(
        headers.get("content-length").map(String::as_str),
        Some(signed_length.as_str())
    );
}

#[tokio::test]
async fn agent_headers_come_from_b3603_with_the_signed_headers() {
    let harness = harness();
    let response = send(
        &harness.app,
        request_with("POST", "/bedrock/agents/x", BODY, &[("x-caller", "keep")]),
    )
    .await;
    assert_eq!(response.status(), StatusCode::OK);
    let target = agent_target("agents/x", Some("us-west-2")).unwrap();
    let expected = signed_directly(
        "bedrock",
        Some("us-west-2"),
        &target.url,
        &compact(BODY),
        &[("Content-Type", "application/json")],
    );
    let mut forwarded = signed_headers(&expected);
    forwarded.insert(String::from("x-caller"), String::from("keep"));
    assert_eq!(harness.routes.seen()[0].headers, forwarded);
}

#[tokio::test]
async fn agent_headers_drop_a_caller_header_carrying_the_master_key() {
    let harness = Harness::with(&[("AWS_REGION_NAME", "us-west-2")], "{}", Some("sk-master"));
    let request = request_with(
        "POST",
        "/bedrock/agents/x",
        BODY,
        &[("x-proxy-key", "sk-master"), ("x-unrelated", "sk-master-2")],
    );
    let response = send(&harness.app, request).await;
    assert_eq!(response.status(), StatusCode::OK);
    let headers = &harness.routes.seen()[0].headers;
    assert!(
        !headers.contains_key("x-proxy-key"),
        "the master key never goes upstream"
    );
    assert!(headers.contains_key("x-unrelated"));
}

#[tokio::test]
async fn agent_headers_handler_gets_the_endpoint_and_the_signed_target() {
    let harness = harness();
    let response = send(
        &harness.app,
        request_with("POST", "/bedrock/agents/x", BODY, &[]),
    )
    .await;
    assert_eq!(response.status(), StatusCode::OK);
    let seen = harness.routes.seen();
    assert_eq!(seen[0].endpoint, "agents/x");
    assert_eq!(
        seen[0].target,
        "https://bedrock-agent-runtime.us-west-2.amazonaws.com/agents/x"
    );
    assert_eq!(seen[0].provider, None);
    assert_eq!(seen[0].subpath, None);
    assert_eq!(seen[0].method, "POST");
}

#[tokio::test]
async fn agent_headers_handler_receives_the_callers_key() {
    let harness = harness();
    let key = caller_key();
    let response = send(
        &harness.app,
        with_key(request_with("POST", "/bedrock/agents/x", BODY, &[]), &key),
    )
    .await;
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(harness.routes.seen()[0].auth, serialized(&key));
}
