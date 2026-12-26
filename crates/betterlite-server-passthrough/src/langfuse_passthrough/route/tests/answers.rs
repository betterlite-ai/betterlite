use std::collections::BTreeMap;
use std::collections::HashMap;

use axum::http::Method;
use axum::http::StatusCode;
use betterlite_error::proxy_exception::ExceptionCode;

use super::ErrorEnvelope;
use super::Harness;
use super::basic;
use super::call;
use super::dynamic_harness;
use super::environment_harness;
use super::proxy_exception;
use super::request;

#[tokio::test]
async fn route_answers_500_for_a_secret_lookup_error() {
    let harness = Harness::default();
    harness.secrets.fail_lookup("the secret store is down");
    let authorization = basic("pk-lf:sk-lf");
    let (status, _, body) = call(
        harness.router(),
        request(
            Method::GET,
            "/langfuse/api/public/projects",
            Some(&authorization),
        ),
    )
    .await;
    assert_eq!(status, StatusCode::INTERNAL_SERVER_ERROR);
    assert_eq!(
        body,
        "{\"error\":{\"message\":\"Internal server error\",\"type\":\"internal_server_error\"}}"
    );
    assert!(harness.relay.relay_calls().is_empty());
}

// _get_dynamic_logging_metadata raises a ValueError for an unknown stored callback var, which Starlette answers as 500
#[tokio::test]
async fn route_answers_500_when_the_logging_settings_fail() {
    let harness = Harness::default();
    harness.logging.fail("not_a_callback_param");
    let authorization = basic("pk-lf:sk-lf");
    let (status, _, body) = call(
        harness.router(),
        request(
            Method::GET,
            "/langfuse/api/public/projects",
            Some(&authorization),
        ),
    )
    .await;
    assert_eq!(status, StatusCode::INTERNAL_SERVER_ERROR);
    assert_eq!(
        body,
        "{\"error\":{\"message\":\"Internal server error\",\"type\":\"internal_server_error\"}}"
    );
    assert!(harness.secrets.lookup_calls().is_empty());
    assert!(harness.relay.relay_calls().is_empty());
}

#[tokio::test]
async fn route_answers_500_for_an_unusable_host_header() {
    let harness = dynamic_harness();
    harness
        .guard
        .allow("http://10.0.0.7/api/public/projects", "bad\nhost");
    let authorization = basic("pk-lf:sk-lf");
    let (status, _, body) = call(
        harness.router(),
        request(
            Method::GET,
            "/langfuse/api/public/projects",
            Some(&authorization),
        ),
    )
    .await;
    assert_eq!(status, StatusCode::INTERNAL_SERVER_ERROR);
    assert_eq!(
        body,
        "{\"error\":{\"message\":\"Internal server error\",\"type\":\"internal_server_error\"}}"
    );
    assert!(harness.relay.relay_calls().is_empty());
}

#[tokio::test]
async fn route_answers_400_for_a_dynamic_host_without_credentials() {
    let harness = Harness::default();
    harness.logging.set(HashMap::from([(
        "langfuse_host".to_owned(),
        "http://langfuse.internal".to_owned(),
    )]));
    let authorization = basic("pk-lf:sk-lf");
    let (status, _, body) = call(
        harness.router(),
        request(
            Method::GET,
            "/langfuse/api/public/projects",
            Some(&authorization),
        ),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert_eq!(
        body,
        "{\"detail\":{\"error\":\"Dynamic Langfuse hosts must include dynamic Langfuse credentials\"}}"
    );
    assert!(harness.relay.relay_calls().is_empty());
}

#[tokio::test]
async fn route_treats_an_empty_dynamic_host_as_supplied() {
    let harness = Harness::default();
    harness
        .logging
        .set(HashMap::from([("langfuse_host".to_owned(), String::new())]));
    let authorization = basic("pk-lf:sk-lf");
    let (status, _, body) = call(
        harness.router(),
        request(
            Method::GET,
            "/langfuse/api/public/projects",
            Some(&authorization),
        ),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert_eq!(
        body,
        "{\"detail\":{\"error\":\"Dynamic Langfuse hosts must include dynamic Langfuse credentials\"}}"
    );
}

#[tokio::test]
async fn route_answers_400_for_a_path_that_is_not_utf8() {
    let harness = Harness::default();
    let authorization = basic("pk-lf:sk-lf");
    let (status, _, _) = call(
        harness.router(),
        request(Method::GET, "/langfuse/api/%ff", Some(&authorization)),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert!(harness.key_auth.bearer_calls().is_empty());
    assert!(harness.relay.relay_calls().is_empty());
}

#[tokio::test]
async fn route_answers_400_for_an_unsafe_path() {
    let harness = Harness::default();
    let authorization = basic("pk-lf:sk-lf");
    let (status, _, body) = call(
        harness.router(),
        request(
            Method::GET,
            "/langfuse/api/%2e%2e/secret",
            Some(&authorization),
        ),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert_eq!(
        body,
        "{\"detail\":{\"error\":\"Invalid Langfuse endpoint path\"}}"
    );
    assert!(harness.relay.relay_calls().is_empty());
}

#[tokio::test]
async fn route_answers_400_for_a_guard_refusal() {
    let harness = dynamic_harness();
    harness.guard.refuse();
    let authorization = basic("pk-lf:sk-lf");
    let (status, _, body) = call(
        harness.router(),
        request(
            Method::GET,
            "/langfuse/api/public/projects",
            Some(&authorization),
        ),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert_eq!(
        body,
        concat!(
            "{\"detail\":{\"error\":\"Invalid Langfuse host: URL targets a blocked address (127.0.0.1). ",
            "If this is a legitimate internal service, add the host to ",
            "`user_url_allowed_hosts` in litellm_settings.\"}}"
        )
    );
    assert!(harness.relay.relay_calls().is_empty());
}

#[tokio::test]
async fn route_answers_400_for_an_invalid_host() {
    let harness = environment_harness(BTreeMap::from([(
        "LANGFUSE_HOST".to_owned(),
        "https://user:pass@langfuse.internal".to_owned(),
    )]));
    let authorization = basic("pk-lf:sk-lf");
    let (status, _, body) = call(
        harness.router(),
        request(
            Method::GET,
            "/langfuse/api/public/projects",
            Some(&authorization),
        ),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert_eq!(
        body,
        "{\"detail\":{\"error\":\"Langfuse host must not include credentials\"}}"
    );
}

#[tokio::test]
async fn route_answers_400_for_a_host_that_does_not_parse() {
    let harness = environment_harness(BTreeMap::from([(
        "LANGFUSE_HOST".to_owned(),
        "http://[".to_owned(),
    )]));
    let authorization = basic("pk-lf:sk-lf");
    let (status, _, body) = call(
        harness.router(),
        request(
            Method::GET,
            "/langfuse/api/public/projects",
            Some(&authorization),
        ),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert!(body.starts_with("{\"detail\":{\"error\":\"Invalid Langfuse host: "));
}

#[tokio::test]
async fn route_answers_500_without_an_authorization_header() {
    let harness = Harness::default();
    let (status, _, body) = call(
        harness.router(),
        request(Method::GET, "/langfuse/api/public/projects", None),
    )
    .await;
    assert_eq!(status, StatusCode::INTERNAL_SERVER_ERROR);
    assert_eq!(
        body,
        "{\"error\":{\"message\":\"Internal server error\",\"type\":\"internal_server_error\"}}"
    );
    assert!(harness.key_auth.bearer_calls().is_empty());
}

#[tokio::test]
async fn route_answers_500_for_a_key_that_is_not_base64() {
    let harness = Harness::default();
    let (status, _, body) = call(
        harness.router(),
        request(
            Method::GET,
            "/langfuse/api/public/projects",
            Some("Basic not base64!"),
        ),
    )
    .await;
    assert_eq!(status, StatusCode::INTERNAL_SERVER_ERROR);
    assert_eq!(
        body,
        "{\"error\":{\"message\":\"Internal server error\",\"type\":\"internal_server_error\"}}"
    );
    assert!(harness.relay.relay_calls().is_empty());
}

#[tokio::test]
async fn route_answers_500_for_a_key_without_a_colon() {
    let harness = Harness::default();
    let authorization = basic("pk-lf-only");
    let (status, _, body) = call(
        harness.router(),
        request(
            Method::GET,
            "/langfuse/api/public/projects",
            Some(&authorization),
        ),
    )
    .await;
    assert_eq!(status, StatusCode::INTERNAL_SERVER_ERROR);
    assert_eq!(
        body,
        "{\"error\":{\"message\":\"Internal server error\",\"type\":\"internal_server_error\"}}"
    );
    assert!(harness.relay.relay_calls().is_empty());
}

#[tokio::test]
async fn route_answers_the_key_check_error() {
    let harness = Harness::default();
    harness.key_auth.fail(proxy_exception(
        ExceptionCode::Status(401),
        "auth_error",
        "the key is not valid",
    ));
    let authorization = basic("pk-lf:wrong");
    let (status, _, body) = call(
        harness.router(),
        request(
            Method::GET,
            "/langfuse/api/public/projects",
            Some(&authorization),
        ),
    )
    .await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);
    let parsed: ErrorEnvelope = serde_json::from_str(&body).expect("the error body is JSON");
    assert_eq!(parsed.error.error_type, "auth_error");
    assert_eq!(parsed.error.code, "401");
    assert!(harness.relay.relay_calls().is_empty());
}

#[tokio::test]
async fn route_copies_the_key_check_error_headers() {
    let harness = Harness::default();
    let mut exception =
        proxy_exception(ExceptionCode::Status(429), "rate_limit_error", "slow down");
    exception
        .headers
        .insert("retry-after".to_owned(), "7".to_owned());
    exception
        .headers
        .insert("x bad name".to_owned(), "value".to_owned());
    exception
        .headers
        .insert("x-bad-value".to_owned(), "line\nbreak".to_owned());
    harness.key_auth.fail(exception);
    let authorization = basic("pk-lf:sk-lf");
    let (status, headers, _) = call(
        harness.router(),
        request(
            Method::GET,
            "/langfuse/api/public/projects",
            Some(&authorization),
        ),
    )
    .await;
    assert_eq!(status, StatusCode::TOO_MANY_REQUESTS);
    assert_eq!(
        headers
            .get("retry-after")
            .expect("the header is copied")
            .to_str()
            .expect("the header is text"),
        "7"
    );
    assert!(headers.get("x bad name").is_none());
    assert!(headers.get("x-bad-value").is_none());
}

#[tokio::test]
async fn route_answers_the_relay_error() {
    let harness = Harness::default();
    harness.relay.fail(proxy_exception(
        ExceptionCode::Status(502),
        "api_error",
        "the upstream is down",
    ));
    let authorization = basic("pk-lf:sk-lf");
    let (status, _, body) = call(
        harness.router(),
        request(
            Method::GET,
            "/langfuse/api/public/projects",
            Some(&authorization),
        ),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_GATEWAY);
    let parsed: ErrorEnvelope = serde_json::from_str(&body).expect("the error body is JSON");
    assert_eq!(parsed.error.code, "502");
}

#[tokio::test]
async fn route_answers_500_for_an_error_code_that_is_not_a_status() {
    let harness = Harness::default();
    harness.key_auth.fail(proxy_exception(
        ExceptionCode::Absent,
        "auth_error",
        "no code",
    ));
    let authorization = basic("pk-lf:sk-lf");
    let (status, _, body) = call(
        harness.router(),
        request(
            Method::GET,
            "/langfuse/api/public/projects",
            Some(&authorization),
        ),
    )
    .await;
    assert_eq!(status, StatusCode::INTERNAL_SERVER_ERROR);
    let parsed: ErrorEnvelope = serde_json::from_str(&body).expect("the error body is JSON");
    assert_eq!(parsed.error.code, "None");
}
