use axum::body::Body;
use axum::http::{Request, StatusCode};
use betterlite_config::sections::settings::JsonValue;
use betterlite_core::api::file_content_stream::error::FileContentError;
use betterlite_openai::files::error::StatusError;

use super::super::ports::{OpenFailure, OpenedContent};
use super::support;

fn status_error(
    status: u16,
    message: &str,
    error_type: Option<&str>,
    param: Option<&str>,
) -> OpenFailure {
    OpenFailure::Status(Box::new(StatusError {
        status,
        message: message.to_owned(),
        error_type: error_type.map(str::to_owned),
        param: param.map(str::to_owned),
        code: None,
    }))
}

// a rejected provider is litellm.BadRequestError with its synthesized 400, which the handler renders as invalid_request_error
#[test]
fn a_rejected_provider_maps_to_the_handlers_400() {
    let error = super::super::open::failure(FileContentError::Unsupported {
        provider: String::from("cohere"),
    });
    let OpenFailure::Status(status) = error else {
        panic!("the rejected provider is not a status failure");
    };
    assert_eq!(status.status, 400);
    assert!(status.error_type.is_none());
    assert!(status.param.is_none());
    assert_eq!(
        status.message,
        "LiteLLM doesn't support cohere for 'file_content'. Supported providers are 'openai', 'azure', 'vertex_ai', 'bedrock', 'manus', 'anthropic'."
    );
}

// the buffered reply is a fresh Response: upstream status and headers only, the custom headers are discarded
#[tokio::test]
async fn buffered_content_response() {
    let fixture = support::basic();
    fixture.opener.replies(vec![Ok(support::buffered_reply(
        206,
        &[("content-type", "text/plain"), ("x-origin", "upstream")],
        b"part",
    ))]);
    let response = support::send(&fixture, with_call_id("/azure/v1/files/file-1/content")).await;
    let (status, headers, body) = support::read(response).await;
    assert_eq!(status, StatusCode::PARTIAL_CONTENT);
    assert_eq!(body, b"part");
    assert_eq!(
        support::header(&headers, "content-type").as_deref(),
        Some("text/plain")
    );
    assert_eq!(
        support::header(&headers, "x-origin").as_deref(),
        Some("upstream")
    );
    assert!(support::header(&headers, "x-litellm-version").is_none());
    assert!(support::header(&headers, "x-litellm-model-id").is_none());
    assert!(support::header(&headers, "x-litellm-cache-key").is_none());
    assert!(support::header(&headers, "x-litellm-model-api-base").is_none());
    assert_eq!(fixture.hooks.events(), vec![String::from("success:call-1")]);
    missing_response_after_success().await;
}

#[tokio::test]
async fn team_provider_key_reaches_buffered_open_as_trusted_credentials() {
    let fixture = support::fixture(
        support::Catalog::with(&[(
            "gpt-4o",
            r#"{"api_key":"team-secret","custom_llm_provider":"azure","api_base":"https://team.test"}"#,
        )]),
        support::Grants::default(),
        false,
        None,
        Vec::new(),
    );
    fixture.opener.replies(vec![Ok(support::buffered_reply(
        200,
        &[("content-type", "application/octet-stream")],
        b"abc",
    ))]);
    let response = support::send(
        &fixture,
        support::request(
            "GET",
            "/azure/v1/files/file-1/content",
            Some(r#"{"models":["gpt-4o"]}"#),
            &[],
            None,
        ),
    )
    .await;
    assert_eq!(support::read(response).await.0, StatusCode::OK);
    let call = support::locked(fixture.opener.calls())
        .first()
        .cloned()
        .unwrap();
    assert_eq!(call.trusted_key.as_deref(), Some("team-secret"));
    assert_eq!(call.data.get("api_key"), None);
}

fn with_call_id(path: &str) -> Request<Body> {
    support::request(
        "GET",
        path,
        Some("{}"),
        &[("x-litellm-call-id", "call-1")],
        None,
    )
}

// response.response is validated only after the success status was enqueued
async fn missing_response_after_success() {
    let fixture = support::basic();
    fixture
        .opener
        .replies(vec![Ok(OpenedContent::MissingResponse(String::from(
            "None",
        )))]);
    let response = support::send(&fixture, with_call_id("/azure/v1/files/file-1/content")).await;
    let (status, _, body) = support::read(response).await;
    assert_eq!(status, StatusCode::INTERNAL_SERVER_ERROR);
    let error = support::error_body(&body);
    assert_eq!(
        error["error"]["message"],
        "Invalid response - response.response is None - got None"
    );
    assert_eq!(error["error"]["type"], "internal_server_error");
    assert_eq!(error["error"]["param"], JsonValue::Null);
    assert_eq!(error["error"]["code"], "500");
    assert_eq!(
        fixture.hooks.events(),
        vec![
            String::from("success:call-1"),
            String::from("failure:Invalid response - response.response is None - got None"),
        ]
    );
}

// an opened failure keeps the provider's status, type, param and message, and every failure reaches the hook
#[tokio::test]
async fn content_open_failures() {
    rate_limited_keeps_the_providers_fields().await;
    a_none_param_is_absent().await;
    forbidden_is_permission_error().await;
    a_generic_failure_is_500().await;
}

async fn rate_limited_keeps_the_providers_fields() {
    let fixture = support::basic();
    fixture.opener.replies(vec![Err(status_error(
        429,
        r#"Error code: 429 - {"error":{"message":"slow","type":"rate_limit_error","param":"file_id"}}"#,
        Some("rate_limit_error"),
        Some("file_id"),
    ))]);
    let (logs, _guard) = support::capture_logs();
    let response = support::send(&fixture, support::get("/azure/v1/files/file-1/content")).await;
    let (status, _, body) = support::read(response).await;
    assert_eq!(status, StatusCode::TOO_MANY_REQUESTS);
    let error = support::error_body(&body);
    assert_eq!(error["error"]["message"], "slow");
    assert_eq!(error["error"]["type"], "rate_limit_error");
    assert_eq!(error["error"]["param"], "file_id");
    assert_eq!(error["error"]["code"], "429");
    assert_eq!(fixture.hooks.events(), vec![String::from("failure:slow")]);
    let rendered = logs.text();
    assert!(rendered.contains("Exception occured - slow"), "{rendered}");
    assert!(rendered.contains("file content traceback"), "{rendered}");
}

async fn a_none_param_is_absent() {
    let fixture = support::basic();
    fixture.opener.replies(vec![Err(status_error(
        400,
        "bad request",
        None,
        Some("None"),
    ))]);
    let response = support::send(&fixture, support::get("/azure/v1/files/file-1/content")).await;
    let (status, _, body) = support::read(response).await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    let error = support::error_body(&body);
    assert_eq!(error["error"]["type"], "invalid_request_error");
    assert_eq!(error["error"]["param"], JsonValue::Null);
    assert_eq!(error["error"]["code"], "400");
}

async fn forbidden_is_permission_error() {
    let fixture = support::basic();
    fixture
        .opener
        .replies(vec![Err(status_error(403, "denied", None, None))]);
    let response = support::send(&fixture, support::get("/azure/v1/files/file-1/content")).await;
    let (status, _, body) = support::read(response).await;
    assert_eq!(status, StatusCode::FORBIDDEN);
    let error = support::error_body(&body);
    assert_eq!(error["error"]["type"], "permission_error");
    assert_eq!(error["error"]["param"], JsonValue::Null);
    assert_eq!(error["error"]["code"], "403");
}

async fn a_generic_failure_is_500() {
    let fixture = support::basic();
    fixture
        .opener
        .replies(vec![Err(OpenFailure::Failure(String::from("boom")))]);
    let response = support::send(&fixture, support::get("/azure/v1/files/file-1/content")).await;
    let (status, _, body) = support::read(response).await;
    assert_eq!(status, StatusCode::INTERNAL_SERVER_ERROR);
    let error = support::error_body(&body);
    assert_eq!(error["error"]["message"], "boom");
    assert_eq!(error["error"]["type"], "internal_server_error");
    assert_eq!(error["error"]["code"], "500");
    assert_eq!(fixture.hooks.events(), vec![String::from("failure:boom")]);
}
