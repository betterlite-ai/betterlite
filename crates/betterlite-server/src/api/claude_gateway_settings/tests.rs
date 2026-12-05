#![cfg(test)]

use std::collections::BTreeMap;
use std::sync::Arc;
use std::sync::atomic::AtomicBool;

use axum::Router;
use axum::body::{Body, to_bytes};
use axum::http::{HeaderMap, Request, StatusCode};
use betterlite_config::loader::ConfigLoader;
use betterlite_config::types::Config;
use betterlite_core::api::api_boundaries::ApiLimits;
use betterlite_core::api::claude_gateway_policy::ClaudeGatewayPolicyInput;
use rstest::rstest;
use tower::ServiceExt as _;

use super::{
    ClaudeGatewaySettingsState, LOGS_PATH, MANAGED_SETTINGS_PATH, METRICS_PATH, TRACES_PATH, mount,
};
use crate::routes::router;
use crate::routes::tests::state_for;

const AUTHORIZATION: (&str, &str) = ("authorization", "Bearer oracle-master-gateway");
const PROTOBUF: (&str, &str) = ("content-type", "application/x-protobuf");
const OPAQUE_BODY: &[u8] = b"\x00\xffbinary\x80\x0a";

const PRESENT_ETAG: &str =
    "\"sha256:97209060d6c0690a968faecaca9cd0bdaae0799518bed635288eaba212b18cd1\"";
const PRESENT_BODY: &str = r#"{"uuid":"sha256:97209060d6c0690a968faecaca9cd0bdaae0799518bed635288eaba212b18cd1","checksum":"sha256:97209060d6c0690a968faecaca9cd0bdaae0799518bed635288eaba212b18cd1","settings":{"permissions":{"deny":["Bash"]},"env":{"CLAUDE_CODE_DISABLE_NONESSENTIAL_TRAFFIC":"1"}}}"#;
const AUTH_ERROR_BODY: &str = r#"{"error":{"message":"Authentication Error, No api key passed in.","type":"auth_error","param":"None","code":"401"}}"#;
const NO_DB_BODY: &str = r#"{"error":{"message":"No connected db.","type":"no_db_connection","param":null,"code":"400"}}"#;
const DISABLED_BODY: &str = r#"{"detail":"Claude Code gateway is not enabled"}"#;

const ENABLED_CONFIG: &str = "general_settings:
  master_key: oracle-master-gateway
  enable_claude_code_gateway: true
  claude_code_gateway_managed_settings:
    permissions:
      deny:
        - Bash
    env:
      CLAUDE_CODE_DISABLE_NONESSENTIAL_TRAFFIC: '1'
";
const ABSENT_CONFIG: &str = "general_settings:
  master_key: oracle-master-gateway
  enable_claude_code_gateway: true
";
const NULL_CONFIG: &str = "general_settings:
  master_key: oracle-master-gateway
  enable_claude_code_gateway: true
  claude_code_gateway_managed_settings: null
";
const DISABLED_CONFIG: &str = "general_settings:
  master_key: oracle-master-gateway
";

struct Reply {
    status: StatusCode,
    headers: HeaderMap,
    text: String,
}

impl Reply {
    fn header(&self, name: &str) -> Option<&str> {
        let value = self.headers.get(name)?;
        value.to_str().ok()
    }
}

fn load_config(config_text: &str) -> Config {
    ConfigLoader {
        lookup: BTreeMap::<String, String>::new(),
    }
    .load(config_text)
    .expect("the test config")
}

fn booted(config_text: &str) -> Router {
    let config = load_config(config_text);
    router(
        state_for(&config),
        Arc::new(AtomicBool::new(false)),
        Router::new(),
        Router::new(),
    )
}

async fn send(
    application: Router,
    method: &str,
    path: &str,
    headers: &[(&str, &str)],
    body: Option<Vec<u8>>,
) -> Reply {
    let mut builder = Request::builder().method(method).uri(path);
    for header in headers {
        builder = builder.header(header.0, header.1);
    }
    let request = builder
        .body(body.map_or_else(Body::empty, Body::from))
        .expect("the request builds");
    let response = application
        .oneshot(request)
        .await
        .expect("the router answers");
    let status = response.status();
    let response_headers = response.headers().clone();
    let bytes = to_bytes(response.into_body(), usize::MAX)
        .await
        .expect("the response body");
    Reply {
        status,
        headers: response_headers,
        text: String::from_utf8(bytes.to_vec()).expect("the response is UTF-8"),
    }
}

#[rstest]
#[case::omitted_header(None, StatusCode::OK)]
#[case::matching_header(Some(PRESENT_ETAG), StatusCode::NOT_MODIFIED)]
#[case::mismatched_header(Some("\"sha256:not-the-checksum\""), StatusCode::OK)]
#[tokio::test]
async fn managed_settings_present(
    #[case] if_none_match: Option<&str>,
    #[case] expected: StatusCode,
) {
    let mut headers = vec![AUTHORIZATION];
    if let Some(value) = if_none_match {
        headers.push(("if-none-match", value));
    }
    let reply = send(
        booted(ENABLED_CONFIG),
        "GET",
        MANAGED_SETTINGS_PATH,
        &headers,
        None,
    )
    .await;
    assert_eq!(reply.status, expected);
    assert_eq!(reply.header("etag"), Some(PRESENT_ETAG));
    if expected == StatusCode::OK {
        assert_eq!(reply.text, PRESENT_BODY);
        assert_eq!(reply.header("content-type"), Some("application/json"));
    } else {
        assert_eq!(reply.text, "");
    }
}

#[rstest]
#[case::absent(ABSENT_CONFIG)]
#[case::null(NULL_CONFIG)]
#[tokio::test]
async fn managed_settings_absent(#[case] config_text: &str) {
    let reply = send(
        booted(config_text),
        "GET",
        MANAGED_SETTINGS_PATH,
        &[AUTHORIZATION],
        None,
    )
    .await;
    assert_eq!(reply.status, StatusCode::NOT_FOUND);
    assert_eq!(reply.text, "");
    assert!(reply.header("etag").is_none());
    assert!(reply.header("content-type").is_none());
}

#[rstest]
#[case::missing_key_with_disabled_gateway(
    DISABLED_CONFIG,
    None,
    StatusCode::UNAUTHORIZED,
    AUTH_ERROR_BODY
)]
#[case::missing_key_with_enabled_gateway(
    ENABLED_CONFIG,
    None,
    StatusCode::UNAUTHORIZED,
    AUTH_ERROR_BODY
)]
#[case::valid_key_with_disabled_gateway(
    DISABLED_CONFIG,
    Some(AUTHORIZATION),
    StatusCode::NOT_FOUND,
    DISABLED_BODY
)]
#[tokio::test]
async fn gateway_auth_required(
    #[case] config_text: &str,
    #[case] authorization: Option<(&str, &str)>,
    #[case] expected: StatusCode,
    #[case] expected_body: &str,
) {
    let headers: Vec<(&str, &str)> = authorization.into_iter().collect();
    let reply = send(
        booted(config_text),
        "GET",
        MANAGED_SETTINGS_PATH,
        &headers,
        None,
    )
    .await;
    assert_eq!(reply.status, expected);
    assert_eq!(reply.text, expected_body);
}

#[rstest]
#[case::metrics(METRICS_PATH)]
#[case::logs(LOGS_PATH)]
#[case::traces(TRACES_PATH)]
#[tokio::test]
async fn otlp_body_accepted(#[case] path: &str) {
    let reply = send(
        booted(ENABLED_CONFIG),
        "POST",
        path,
        &[PROTOBUF, AUTHORIZATION],
        Some(OPAQUE_BODY.to_vec()),
    )
    .await;
    assert_eq!(reply.status, StatusCode::OK);
    assert_eq!(reply.text, "");
    assert!(reply.header("content-type").is_none());
}

#[rstest]
#[case::managed_settings("GET", MANAGED_SETTINGS_PATH, None)]
#[case::metrics("POST", METRICS_PATH, Some(OPAQUE_BODY))]
#[case::logs("POST", LOGS_PATH, Some(OPAQUE_BODY))]
#[case::traces("POST", TRACES_PATH, Some(OPAQUE_BODY))]
#[tokio::test]
async fn route_aliases(#[case] method: &str, #[case] path: &str, #[case] body: Option<&[u8]>) {
    let reply = send(
        booted(ENABLED_CONFIG),
        method,
        path,
        &[PROTOBUF, AUTHORIZATION],
        body.map(<[u8]>::to_vec),
    )
    .await;
    assert_eq!(reply.status, StatusCode::OK);
}

#[rstest]
#[case::metrics(METRICS_PATH)]
#[case::logs(LOGS_PATH)]
#[case::traces(TRACES_PATH)]
#[tokio::test]
async fn auth_missing(#[case] path: &str) {
    let reply = send(
        booted(ENABLED_CONFIG),
        "POST",
        path,
        &[PROTOBUF],
        Some(OPAQUE_BODY.to_vec()),
    )
    .await;
    assert_eq!(reply.status, StatusCode::UNAUTHORIZED);
    assert_eq!(reply.text, AUTH_ERROR_BODY);
}

#[tokio::test]
async fn auth_invalid() {
    let reply = send(
        booted(ENABLED_CONFIG),
        "GET",
        MANAGED_SETTINGS_PATH,
        &[("authorization", "Bearer sk-not-the-master")],
        None,
    )
    .await;
    assert_eq!(reply.status, StatusCode::BAD_REQUEST);
    assert_eq!(reply.text, NO_DB_BODY);
}

fn state_with_limit(max_json_bytes: usize) -> ClaudeGatewaySettingsState {
    ClaudeGatewaySettingsState {
        policy: ClaudeGatewayPolicyInput::from(
            &load_config(ENABLED_CONFIG).sections.claude_gateway_policy,
        ),
        limits: ApiLimits {
            max_json_bytes,
            max_event_bytes: 1024 * 1024,
            max_items: 64 * 1024,
        },
    }
}

#[tokio::test]
async fn otlp_payload_is_bounded_at_the_limit() {
    let headers = [PROTOBUF, AUTHORIZATION];
    let at_limit = send(
        mount(state_with_limit(1)),
        "POST",
        METRICS_PATH,
        &headers,
        Some(b"a".to_vec()),
    )
    .await;
    assert_eq!(at_limit.status, StatusCode::OK);
    let over = send(
        mount(state_with_limit(1)),
        "POST",
        METRICS_PATH,
        &headers,
        Some(b"ab".to_vec()),
    )
    .await;
    assert_eq!(over.status, StatusCode::PAYLOAD_TOO_LARGE);
    assert_eq!(
        over.text,
        r#"{"error":{"message":"the request JSON body is 2 bytes; the maximum is 1","type":"invalid_request_error","param":"body","code":"request_too_large"}}"#
    );
}

#[tokio::test]
async fn json_otlp_body_is_scanned_by_the_shared_stage() {
    let reply = send(
        booted(ENABLED_CONFIG),
        "POST",
        METRICS_PATH,
        &[("content-type", "application/json"), AUTHORIZATION],
        Some(br#"{"model_list":[]}"#.to_vec()),
    )
    .await;
    assert_eq!(reply.status, StatusCode::UNAUTHORIZED);
    assert_eq!(
        reply.text,
        r#"{"error":{"message":"Authentication Error, Rejected Request: model_list is not allowed in the request body.","type":"auth_error","param":"None","code":"401"}}"#
    );
}

#[rstest]
#[case::metrics(METRICS_PATH)]
#[case::logs(LOGS_PATH)]
#[case::traces(TRACES_PATH)]
#[tokio::test]
async fn otlp_on_a_disabled_gateway_answers_not_enabled(#[case] path: &str) {
    let reply = send(
        booted(DISABLED_CONFIG),
        "POST",
        path,
        &[PROTOBUF, AUTHORIZATION],
        Some(OPAQUE_BODY.to_vec()),
    )
    .await;
    assert_eq!(reply.status, StatusCode::NOT_FOUND);
    assert_eq!(reply.text, DISABLED_BODY);
}
