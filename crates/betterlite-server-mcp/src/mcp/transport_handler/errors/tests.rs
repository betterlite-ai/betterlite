#![cfg(test)]

use axum::body::{Body, to_bytes};
use axum::http::header::CONTENT_TYPE;
use axum::http::{Response, StatusCode};
use betterlite_config::sections::settings::JsonValue;
use betterlite_mcp::toolset_scope::ToolsetScopeError;
use betterlite_mcp::wire_compat::errors::UpstreamAuthError;

use super::{
    Failure, SessionRefusal, failure_result, http_exception_response, session_refusal_response,
    toolset_failure, version_refusal_response,
};
use crate::mcp::transport_checks::McpHttpError;
use crate::mcp::transport_checks::gates::version_refusal;

async fn body_text(response: Response<Body>) -> String {
    let bytes = to_bytes(response.into_body(), 1024 * 1024)
        .await
        .expect("the response body");
    String::from_utf8(bytes.to_vec()).expect("a utf-8 body")
}

fn detail(text: &str) -> JsonValue {
    JsonValue::String(text.to_owned())
}

#[tokio::test]
async fn an_http_error_passes_through_unchanged() {
    let error = McpHttpError {
        status: 401,
        detail: detail("Unauthorized"),
        headers: vec![("www-authenticate".to_owned(), "Bearer test".to_owned())],
    };
    let rendered = failure_result(Failure::Http(error.clone()), "base", None, "/mcp")
        .expect_err("an HTTPException is re-raised");
    assert_eq!(rendered, error);
}

#[tokio::test]
async fn an_upstream_auth_error_becomes_the_litellm_http_exception() {
    let failure = Failure::UpstreamAuth(UpstreamAuthError {
        status_code: 401,
        www_authenticate: None,
        server_name: "test-server".to_owned(),
    });
    let error = failure_result(failure, "https://proxy.test/", None, "/test-server/mcp")
        .expect_err("an upstream 401 is re-raised");
    assert_eq!(error.status, 401);
    assert_eq!(error.detail, detail("Unauthorized"));
    assert_eq!(
        error.headers,
        vec![(
            "www-authenticate".to_owned(),
            "Bearer resource_metadata=\"https://proxy.test/.well-known/oauth-protected-resource/test-server/mcp\""
                .to_owned(),
        )]
    );
}

#[tokio::test]
async fn an_upstream_401_challenge_names_the_original_path() {
    let failure = Failure::UpstreamAuth(UpstreamAuthError {
        status_code: 401,
        www_authenticate: None,
        server_name: "test-server".to_owned(),
    });
    let error = failure_result(
        failure,
        "https://proxy.test",
        Some("/test-server/mcp"),
        "/rewritten",
    )
    .expect_err("an upstream 401 is re-raised");
    assert_eq!(error.status, 401);
    assert_eq!(
        error.headers,
        vec![(
            "www-authenticate".to_owned(),
            "Bearer resource_metadata=\"https://proxy.test/.well-known/oauth-protected-resource/test-server/mcp\""
                .to_owned(),
        )]
    );
}

#[tokio::test]
async fn an_upstream_forbidden_names_the_original_path() {
    let failure = Failure::UpstreamAuth(UpstreamAuthError {
        status_code: 403,
        www_authenticate: Some("Bearer given".to_owned()),
        server_name: "test-server".to_owned(),
    });
    let error = failure_result(
        failure,
        "https://proxy.test",
        Some("/original"),
        "/rewritten",
    )
    .expect_err("an upstream 403 is re-raised");
    assert_eq!(error.status, 403);
    assert_eq!(error.detail, detail("Forbidden"));
    assert_eq!(
        error.headers,
        vec![("www-authenticate".to_owned(), "Bearer given".to_owned())]
    );
}

#[tokio::test]
async fn a_proxy_error_keeps_its_status_message_and_headers() {
    let failure = Failure::Proxy {
        code: Some("429".to_owned()),
        message: "rate limited".to_owned(),
        headers: vec![("retry-after".to_owned(), "7".to_owned())],
    };
    let error =
        failure_result(failure, "base", None, "/mcp").expect_err("a proxy error is re-raised");
    assert_eq!(error.status, 429);
    assert_eq!(error.detail, detail("rate limited"));
    assert_eq!(
        error.headers,
        vec![("retry-after".to_owned(), "7".to_owned())]
    );
}

#[tokio::test]
async fn a_proxy_error_without_a_status_answers_500() {
    let failure = Failure::Proxy {
        code: None,
        message: "upstream failed".to_owned(),
        headers: Vec::new(),
    };
    let error =
        failure_result(failure, "base", None, "/mcp").expect_err("a proxy error is re-raised");
    assert_eq!(error.status, 500);
}

#[tokio::test]
async fn any_other_failure_answers_the_generic_500_body() {
    let failure = Failure::Other("test failure".to_owned());
    let response = failure_result(failure, "base", None, "/mcp")
        .expect("an unknown failure answers a response");
    assert_eq!(response.status(), StatusCode::INTERNAL_SERVER_ERROR);
    assert_eq!(
        body_text(response).await,
        r#"{"error":"MCP request failed","details":"test failure"}"#
    );
}

#[tokio::test]
async fn an_http_exception_renders_the_detail_body_and_headers() {
    let error = McpHttpError {
        status: 401,
        detail: detail("Unauthorized"),
        headers: vec![("www-authenticate".to_owned(), "Bearer test".to_owned())],
    };
    let response = http_exception_response(&error);
    assert_eq!(response.status(), StatusCode::UNAUTHORIZED);
    assert_eq!(
        response
            .headers()
            .get("www-authenticate")
            .and_then(|value| value.to_str().ok()),
        Some("Bearer test")
    );
    assert_eq!(
        response
            .headers()
            .get(CONTENT_TYPE)
            .and_then(|value| value.to_str().ok()),
        Some("application/json")
    );
    assert_eq!(body_text(response).await, r#"{"detail":"Unauthorized"}"#);
}

#[tokio::test]
async fn the_version_refusal_renders_the_error_object_itself() {
    let refusal = version_refusal("1999-01-01", &["2025-06-18".to_owned()]);
    let response = version_refusal_response(&refusal);
    assert_eq!(response.status(), StatusCode::BAD_REQUEST);
    let body: JsonValue = serde_json::from_str(&body_text(response).await)
        .expect("the refusal renders the error object");
    let expected: JsonValue = serde_json::from_str(concat!(
        r#"{"jsonrpc":"2.0","id":null,"error":{"code":-32600,"#,
        r#""message":"Unsupported MCP-Protocol-Version 1999-01-01; supported: 2025-06-18"}}"#
    ))
    .expect("the expected refusal parses");
    assert_eq!(body, expected);
}

#[tokio::test]
async fn the_owner_mismatch_and_cap_bodies_match_litellm() {
    let forbidden = session_refusal_response(SessionRefusal::ForeignOwner);
    assert_eq!(forbidden.status(), StatusCode::FORBIDDEN);
    assert_eq!(
        body_text(forbidden).await,
        r#"{"error":"Forbidden","details":"mcp-session-id is bound to a different caller."}"#
    );
    let capped = session_refusal_response(SessionRefusal::OverCap);
    assert_eq!(capped.status(), StatusCode::TOO_MANY_REQUESTS);
    assert_eq!(
        body_text(capped).await,
        r#"{"error":"Too Many Requests","details":"Too many active MCP sessions for this caller."}"#
    );
}

#[tokio::test]
async fn a_forbidden_toolset_is_an_http_failure_and_a_port_failure_is_unknown() {
    let forbidden = toolset_failure(ToolsetScopeError::Forbidden("toolset denied".to_owned()));
    match forbidden {
        Failure::Http(error) => {
            assert_eq!(error.status, 403);
            assert_eq!(error.detail, detail("toolset denied"));
        }
        Failure::UpstreamAuth(_) | Failure::Proxy { .. } | Failure::Other(_) => {
            panic!("a forbidden toolset is an HTTP failure");
        }
    }
    let port = toolset_failure(ToolsetScopeError::Port("port failed".to_owned()));
    match port {
        Failure::Other(message) => assert_eq!(message, "port failed"),
        Failure::Http(_) | Failure::UpstreamAuth(_) | Failure::Proxy { .. } => {
            panic!("a port failure is an unknown failure");
        }
    }
}
