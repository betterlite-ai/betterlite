#![cfg(test)]

use http::{HeaderMap, HeaderValue, Method};
use rstest::rstest;
use secrecy::SecretString;
use tokio::sync::Barrier;
use tokio::time::{Duration, timeout};

use super::{ProbeAnswer, check_passthrough_auth, probe_request};
use crate::mcp::auth_challenge::tests::{
    FakePorts, assert_calls, assert_challenge, forwarded_headers, port_error, scope, server, view,
};

#[rstest]
#[case::anonymous("")]
#[case::token("Bearer test-token")]
fn request_shape(#[case] authorization: &str) {
    let request = probe_request(
        "https://test-upstream.test/mcp",
        &SecretString::from(authorization),
    )
    .unwrap();
    assert_eq!(request.method(), Method::POST);
    assert_eq!(request.uri(), "https://test-upstream.test/mcp");
    assert_eq!(
        request.headers()["accept"],
        "application/json, text/event-stream"
    );
    assert_eq!(request.headers()["content-type"], "application/json");
    if authorization.is_empty() {
        assert_eq!(request.headers().len(), 2);
    } else {
        assert_eq!(request.headers().len(), 3);
        assert_eq!(request.headers()["authorization"], authorization);
        assert!(request.headers()["authorization"].is_sensitive());
    }
    assert_eq!(
        serde_json::to_string(request.body()).unwrap(),
        r#"{"jsonrpc":"2.0","id":"litellm-mcp-auth-probe","method":"initialize","params":{"protocolVersion":"2025-06-18","capabilities":{},"clientInfo":{"name":"litellm-mcp-auth-probe","version":"1.0.0"}}}"#
    );
}

#[rstest]
#[case::bad_url("http://[", "")]
#[case::bad_header("https://test-upstream.test", "Bearer test\r\nInjected: yes")]
fn malformed_request_is_an_error(#[case] url: &str, #[case] auth: &str) {
    assert!(probe_request(url, &SecretString::from(auth)).is_err());
}

#[rstest]
#[case::absent(false)]
#[case::gateway_bearer(true)]
#[tokio::test]
async fn no_forwarded_token(#[case] bearer: bool) {
    let ports = FakePorts::for_servers(Vec::new());
    let mut headers = HeaderMap::new();
    if bearer {
        headers.insert(
            "authorization",
            HeaderValue::from_static("Bearer test-token"),
        );
    }
    check_passthrough_auth(&ports, &view(&headers), &scope(&[]))
        .await
        .unwrap();
    assert_calls(&ports, &[]);
}

#[rstest]
#[case::unauthorized(401, 403, 401)]
#[case::forbidden(403, 401, 403)]
#[case::later_refusal(200, 401, 401)]
#[case::fail_open_answer(200, 200, 200)]
#[case::other_status(500, 404, 200)]
#[tokio::test]
async fn parallel_target_order(#[case] first: u16, #[case] second: u16, #[case] expected: u16) {
    let ports = probe_ports(first, second);
    let headers = forwarded_headers();
    let request = view(&headers);
    let query = scope(&[]);
    let result = timeout(
        Duration::from_secs(1),
        check_passthrough_auth(&ports, &request, &query),
    )
    .await
    .unwrap();
    if expected == 200 {
        result.unwrap();
    } else {
        let error = result.unwrap_err();
        assert_eq!(error.status, expected);
        if expected == 401 {
            let name = if first == 401 { "test-one" } else { "test-two" };
            assert_challenge(
                &error,
                &format!(
                    "Bearer error=\"invalid_token\", resource_metadata=\"https://test-gateway.test/.well-known/oauth-protected-resource/test-root/mcp/{name}\""
                ),
            );
        } else {
            assert_eq!(error.detail, "Forbidden");
            assert!(error.headers.is_empty());
        }
    }
    assert_calls(
        &ports,
        &[
            "allowed:",
            "probe:https://test-one.test/mcp",
            "probe:https://test-two.test/mcp",
        ],
    );
}

#[tokio::test]
async fn authorization_scope_error() {
    let mut ports = FakePorts::for_servers(Vec::new());
    ports.fail = Some("allowed");
    let headers = forwarded_headers();
    assert_eq!(
        check_passthrough_auth(&ports, &view(&headers), &scope(&[])).await,
        Err(port_error())
    );
}

fn probe_ports(first: u16, second: u16) -> FakePorts {
    let mut ports = FakePorts::for_servers(Vec::new());
    let mut one = server("test-one", "none");
    one.fields.oauth_passthrough = true;
    one.fields.extra_headers = Some(vec!["Authorization".to_owned()]);
    let mut two = server("test-two", "none");
    two.fields.oauth_passthrough = true;
    two.fields.extra_headers = Some(vec!["Authorization".to_owned()]);
    ports.allowed = vec![one, server("test-managed", "oauth2"), two];
    ports.barrier = Some(Barrier::new(2));
    ports.answers.insert(
        "https://test-one.test/mcp".to_owned(),
        ProbeAnswer {
            status: first,
            www_authenticate: Some("test-upstream-ignored".to_owned()),
        },
    );
    ports.answers.insert(
        "https://test-two.test/mcp".to_owned(),
        ProbeAnswer {
            status: second,
            www_authenticate: None,
        },
    );
    ports.probe_auth = Some(SecretString::from("Bearer test-token"));
    ports
}
