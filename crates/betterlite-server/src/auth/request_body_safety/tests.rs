#![cfg(test)]

use std::collections::BTreeMap;
use std::io;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use axum::Router;
use axum::body::{Body, Bytes, to_bytes};
use axum::extract::Extension;
use axum::http::{Request, StatusCode, header};
use axum::routing::post;
use betterlite_config::loader::ConfigLoader;
use betterlite_config::types::Config;
use betterlite_core::api::api_boundaries::ApiLimits;
use betterlite_models::decisions::Json;
use betterlite_models::model_registration::JsonObject;
use futures_util::stream::once;
use rstest::rstest;
use secrecy::SecretString;
use tower::ServiceExt as _;

use super::{RequestBodySafetyStageInput, run_stage, scan_object};
use crate::auth::auth_identity::{
    AuthBackend, AuthContext, INSTALLED_STAGES, StageFailure, StageInput, dispatch,
};
use crate::routes;
use crate::routes::tests::state_for;

// a recognized route, so the auth chain runs before the marking handler
const MODEL_ROUTE: &str = "/v1/files";
const MASTER_KEY: &str = "secret-master-key";
const CLIENT_CREDENTIALS: &str = "  allow_client_side_credentials: true\n";
const GRANT_SETTINGS: &str = "model_list:\n  - model_name: grant-model\n    litellm_params:\n      model: openai/gpt-4o\n      configurable_clientside_auth_params: [aws_role_name]\n";

fn config(extra: &str) -> Config {
    ConfigLoader {
        lookup: BTreeMap::<String, String>::new(),
    }
    .load(&format!(
        "general_settings:\n  master_key: {MASTER_KEY}\n{extra}"
    ))
    .expect("the test config loads")
}

fn master_context(master_key: &SecretString) -> AuthContext {
    let input = StageInput::MasterKey(Some(master_key.clone()));
    let Ok(context) = dispatch(AuthBackend::MasterKey, &input, master_key) else {
        panic!("the master key stage authenticates");
    };
    context
}

fn safety_input(
    settings: &Config,
    content_type: &'static str,
    body: &'static [u8],
) -> RequestBodySafetyStageInput {
    RequestBodySafetyStageInput {
        context: master_context(&SecretString::from(MASTER_KEY.to_owned())),
        content_type: Some(content_type.to_owned()),
        body: Bytes::from_static(body),
        slot: Some(state_for(settings).request_body_safety.clone()),
    }
}

fn safety_stage(settings: &Config, content_type: &'static str, body: &'static [u8]) -> StageInput {
    StageInput::RequestBodySafety(Box::new(safety_input(settings, content_type, body)))
}

#[test]
fn stage_is_registered() {
    assert!(INSTALLED_STAGES.contains(&AuthBackend::RequestBodySafety));

    let master_key = SecretString::from(MASTER_KEY.to_owned());
    let input = safety_stage(
        &config(""),
        "application/json",
        br#"{"model":"gpt-4o","metadata":{"langfuse_host":"https://evil.example"}}"#,
    );
    let Err(StageFailure::RequestBodySafety(exception)) =
        dispatch(AuthBackend::RequestBodySafety, &input, &master_key)
    else {
        panic!("the production stage refuses a nested observability host");
    };
    assert_eq!(exception.error_type, "auth_error");
    assert_eq!(exception.param.as_deref(), Some("None"));
    assert_eq!(exception.code, "401");
    assert!(
        exception.message.starts_with(
            "Authentication Error, Rejected Request: langfuse_host is not allowed in request body."
        ),
        "{}",
        exception.message
    );
    assert!(!exception.message.contains("evil.example"));
}

#[test]
fn non_text_model_cannot_use_the_deployment_grant() {
    // a non-text model answers the empty group name, so a deployment grant cannot admit the field
    let input = safety_stage(
        &config(GRANT_SETTINGS),
        "application/json",
        br#"{"model":["grant-model"],"aws_role_name":"admin"}"#,
    );
    let master_key = SecretString::from(MASTER_KEY.to_owned());
    let Err(StageFailure::RequestBodySafety(non_text)) =
        dispatch(AuthBackend::RequestBodySafety, &input, &master_key)
    else {
        panic!("a non-text model cannot use the deployment grant");
    };
    assert!(
        non_text
            .message
            .contains("aws_role_name is not allowed in request body"),
        "{}",
        non_text.message
    );
}

// a URL field stays refused under the opt-in too, B884's security decision
#[rstest]
#[case::strict_destination("", "api_base")]
#[case::opted_in_destination(CLIENT_CREDENTIALS, "api_base")]
#[case::strict_credential("", "aws_role_name")]
fn a_merged_object_gets_the_stage_scan(#[case] settings: &str, #[case] field: &str) {
    let mut body = JsonObject::new();
    body.insert(
        field.to_owned(),
        Json::Text("https://upstream.invalid".to_owned()),
    );
    let state = state_for(&config(settings));
    let refused = scan_object(&state.request_body_safety, &body)
        .expect_err("a merged banned field is refused like a body one");
    assert_eq!(refused.error_type, "auth_error");
    assert_eq!(refused.code, "401");
    assert!(
        refused
            .message
            .contains(&format!("{field} is not allowed in request body")),
        "{}",
        refused.message
    );
}

#[test]
fn client_side_credentials_admit_a_merged_credential_field() {
    let mut body = JsonObject::new();
    body.insert(
        "aws_role_name".to_owned(),
        Json::Text("caller-role".to_owned()),
    );
    let opted_in = state_for(&config(CLIENT_CREDENTIALS));
    scan_object(&opted_in.request_body_safety, &body).unwrap();
}

#[test]
fn foreign_stage_input_is_an_auth_failure() {
    let master_key = SecretString::from(MASTER_KEY.to_owned());
    let wrong_stage = StageInput::MasterKey(Some(master_key.clone()));
    assert!(matches!(
        dispatch(AuthBackend::RequestBodySafety, &wrong_stage, &master_key),
        Err(StageFailure::Authentication(_))
    ));
}

#[test]
fn unscannable_and_binary_bodies() {
    // a body with nothing to scan still forwards the authenticated context
    let clean = safety_input(&config(""), "application/json", b"not json");
    let Ok(forwarded) = run_stage(&clean) else {
        panic!("an unscannable body passes");
    };
    assert_eq!(forwarded.principal.subject, "master_key");

    // JSON under a binary content type still parses, like _parse_binary_body
    let binary = safety_stage(
        &config(""),
        "application/x-protobuf",
        br#"{"api_base":"https://evil.example"}"#,
    );
    let master_key = SecretString::from(MASTER_KEY.to_owned());
    let Err(StageFailure::RequestBodySafety(binary_error)) =
        dispatch(AuthBackend::RequestBodySafety, &binary, &master_key)
    else {
        panic!("a JSON protobuf body is still scanned");
    };
    assert!(
        binary_error
            .message
            .contains("api_base is not allowed in request body"),
        "{}",
        binary_error.message
    );
}

async fn mark_called(Extension(reached): Extension<Arc<AtomicBool>>, body: Bytes) -> String {
    reached.store(true, Ordering::Release);
    String::from_utf8(body.to_vec()).unwrap_or_default()
}

fn application(config: &Config, reached: &Arc<AtomicBool>) -> Router {
    routes::tests::router(
        state_for(config),
        Router::new().route(MODEL_ROUTE, post(mark_called)),
        Router::new(),
    )
    .layer(Extension(Arc::clone(reached)))
}

fn request(content_type: &'static str, body: &str) -> Request<Body> {
    Request::builder()
        .method("POST")
        .uri(MODEL_ROUTE)
        .header(header::AUTHORIZATION, format!("Bearer {MASTER_KEY}"))
        .header(header::CONTENT_TYPE, content_type)
        .body(Body::from(body.to_owned()))
        .expect("the request builds")
}

async fn run_request_with(
    config: &Config,
    content_type: &'static str,
    body: &str,
) -> (StatusCode, String, bool) {
    let reached = Arc::new(AtomicBool::new(false));
    let response = application(config, &reached)
        .oneshot(request(content_type, body))
        .await
        .expect("the request reaches the router");
    let status = response.status();
    let bytes = to_bytes(response.into_body(), usize::MAX)
        .await
        .expect("the response body is readable");
    let text = String::from_utf8(bytes.to_vec()).expect("the response body is UTF-8");
    (status, text, reached.load(Ordering::Acquire))
}

// A body whose stream fails on the first frame, so the middleware's body read cannot finish.
fn broken_body() -> Body {
    Body::from_stream(once(async {
        Err::<Bytes, io::Error>(io::Error::other("the body stream fails"))
    }))
}

#[tokio::test]
async fn unreadable_body_answers_before_authentication() {
    // the body is read before the builder runs, so a failed stream answers the buffering 400 even under a rejected key
    let rejected = Request::builder()
        .method("POST")
        .uri(MODEL_ROUTE)
        .header(header::AUTHORIZATION, "Bearer wrong-key")
        .header(header::CONTENT_TYPE, "application/json")
        .body(broken_body())
        .expect("the request builds");
    let reached = Arc::new(AtomicBool::new(false));
    let response = application(&config(""), &reached)
        .oneshot(rejected)
        .await
        .expect("the request reaches the router");
    assert_eq!(response.status(), StatusCode::BAD_REQUEST);
    let rejected_body = to_bytes(response.into_body(), usize::MAX)
        .await
        .expect("the response body is readable");
    let rejected_text =
        String::from_utf8(rejected_body.to_vec()).expect("the response body is UTF-8");
    assert_eq!(rejected_text, "Failed to buffer the request body");
    assert!(!reached.load(Ordering::Acquire));
}

#[tokio::test]
async fn unreadable_bodies_are_buffered_after_authentication() {
    // under the master key the failed read becomes the buffering 400 and the handler never runs
    let broken = Request::builder()
        .method("POST")
        .uri(MODEL_ROUTE)
        .header(header::AUTHORIZATION, format!("Bearer {MASTER_KEY}"))
        .header(header::CONTENT_TYPE, "application/json")
        .body(broken_body())
        .expect("the request builds");
    let reached = Arc::new(AtomicBool::new(false));
    let response = application(&config(""), &reached)
        .oneshot(broken)
        .await
        .expect("the request reaches the router");
    assert_eq!(response.status(), StatusCode::BAD_REQUEST);
    let body = to_bytes(response.into_body(), usize::MAX)
        .await
        .expect("the response body is readable");
    let text = String::from_utf8(body.to_vec()).expect("the response body is UTF-8");
    assert!(text.contains("Failed to buffer the request body"), "{text}");
    assert!(!reached.load(Ordering::Acquire));
}

// a valid JSON object of exactly `size` bytes, so only the size bound decides what the request proves
fn json_body_of(size: usize) -> String {
    let padding = size.saturating_sub("{\"padding\":\"\"}".len());
    let body = format!("{{\"padding\":\"{}\"}}", "x".repeat(padding));
    assert_eq!(body.len(), size);
    body
}

#[tokio::test]
async fn oversized_bodies_are_refused_before_the_handler() {
    // with no configured size the auth read keeps the default JSON body cap, so one byte over it is a 413
    let default_cap = ApiLimits::default().max_json_bytes;
    let oversized = "x".repeat(default_cap.saturating_add(1));
    let (status, body, reached) =
        run_request_with(&config(""), "application/json", &oversized).await;
    assert_eq!(status, StatusCode::PAYLOAD_TOO_LARGE);
    assert!(
        body.contains("\"type\":\"invalid_request_error\""),
        "{body}"
    );
    assert!(body.contains("\"param\":\"body\""), "{body}");
    assert!(body.contains("\"code\":\"request_too_large\""), "{body}");
    assert!(!reached);

    // the configured max_request_size_mb lowers the bound, and a body exactly at it is still forwarded
    let at_limit = json_body_of(0x0010_0000);
    let (at_status, _at_body, at_reached) = run_request_with(
        &config("  max_request_size_mb: 1\n"),
        "application/json",
        &at_limit,
    )
    .await;
    assert_eq!(at_status, StatusCode::OK);
    assert!(at_reached);

    let over = json_body_of(0x0010_0001);
    let (over_status, over_body, over_reached) = run_request_with(
        &config("  max_request_size_mb: 1\n"),
        "application/json",
        &over,
    )
    .await;
    assert_eq!(over_status, StatusCode::PAYLOAD_TOO_LARGE);
    assert!(
        over_body.contains("\"code\":\"request_too_large\""),
        "{over_body}"
    );
    assert!(!over_reached);

    // the same body is under the default cap, so the fallback does not lower the bound
    let (default_status, _default_body, default_reached) =
        run_request_with(&config(""), "application/json", &over).await;
    assert_eq!(default_status, StatusCode::OK);
    assert!(default_reached);
}

#[tokio::test]
async fn failure_stops_downstream() {
    // the banned field is refused before provider dispatch, with the public error and no echoed value
    let (status, body, reached) = run_request_with(
        &config(""),
        "application/json",
        r#"{"model":"gpt-4o","api_base":"https://evil.example"}"#,
    )
    .await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);
    assert!(body.contains("\"type\":\"auth_error\""), "{body}");
    assert!(body.contains("\"param\":\"None\""), "{body}");
    assert!(body.contains("\"code\":\"401\""), "{body}");
    assert!(
        body.contains("api_base is not allowed in request body"),
        "{body}"
    );
    assert!(!body.contains("evil.example"), "{body}");
    assert!(!reached);
}

#[tokio::test]
async fn proxy_wide_opt_in_still_cannot_retarget() {
    // the proxy-wide credential opt-in still cannot retarget a URL-valued field
    let (status, body, reached) = run_request_with(
        &config("  allow_client_side_credentials: true\n"),
        "application/json",
        r#"{"model":"gpt-4o","api_base":"https://evil.example"}"#,
    )
    .await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);
    assert!(!body.contains("evil.example"), "{body}");
    assert!(!reached);
}

#[tokio::test]
async fn deployment_grants_are_per_model() {
    // the deployment grant admits only its own field, and no other deployment's model inherits it
    let (granted_status, granted_body, granted_reached) = run_request_with(
        &config(GRANT_SETTINGS),
        "application/json",
        r#"{"model":"grant-model","aws_role_name":"admin"}"#,
    )
    .await;
    assert_eq!(granted_status, StatusCode::OK);
    assert!(granted_reached);
    assert_eq!(
        granted_body,
        r#"{"model":"grant-model","aws_role_name":"admin"}"#
    );
    let (other_status, _other_body, other_reached) = run_request_with(
        &config(GRANT_SETTINGS),
        "application/json",
        r#"{"model":"other-model","aws_role_name":"admin"}"#,
    )
    .await;
    assert_eq!(other_status, StatusCode::UNAUTHORIZED);
    assert!(!other_reached);
    let (paired_status, _paired_body, paired_reached) = run_request_with(
        &config(GRANT_SETTINGS),
        "application/json",
        r#"{"model":"grant-model","aws_role_name":"admin","api_base":"https://evil.example"}"#,
    )
    .await;
    assert_eq!(paired_status, StatusCode::UNAUTHORIZED);
    assert!(!paired_reached);
}

#[tokio::test]
async fn clean_request_body_round_trips() {
    // a clean request reaches the handler with its body restored byte for byte
    let clean = r#"{"model":"gpt-4o","messages":[]}"#;
    let (status, body, reached) = run_request_with(&config(""), "application/json", clean).await;
    assert_eq!(status, StatusCode::OK);
    assert!(reached);
    assert_eq!(body, clean);
}

#[tokio::test]
async fn form_fields_are_scanned() {
    // dict(request.form()): a urlencoded field reaches the same banned check as a JSON key, bracket form included
    let (status, body, reached) = run_request_with(
        &config(""),
        "application/x-www-form-urlencoded",
        "model=gpt-4o&metadata%5Blangfuse_host%5D=https%3A%2F%2Fevil.example",
    )
    .await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);
    assert!(
        body.contains("langfuse_host is not allowed in request body"),
        "{body}"
    );
    assert!(!body.contains("evil.example"), "{body}");
    assert!(!reached);

    // a form post with no banned field forwards with its body intact
    let clean = "model=gpt-4o&messages=%5B%5D";
    let (clean_status, clean_body, clean_reached) =
        run_request_with(&config(""), "application/x-www-form-urlencoded", clean).await;
    assert_eq!(clean_status, StatusCode::OK);
    assert!(clean_reached);
    assert_eq!(clean_body, clean);
}

#[tokio::test]
async fn multipart_uploads_are_scanned_by_key() {
    // an upload part under a bracket-form metadata key is scanned by its top-level name
    let bracket = "--safety-boundary\r\nContent-Disposition: form-data; name=\"metadata[langfuse_host]\"; filename=\"host.txt\"\r\nContent-Type: text/plain\r\n\r\nhttps://evil.example\r\n--safety-boundary--\r\n";
    let (bracket_status, bracket_body, bracket_reached) = run_request_with(
        &config(""),
        "multipart/form-data; boundary=safety-boundary",
        bracket,
    )
    .await;
    assert_eq!(bracket_status, StatusCode::UNAUTHORIZED);
    assert!(
        bracket_body.contains("langfuse_host is not allowed in request body"),
        "{bracket_body}"
    );
    assert!(!bracket_reached);

    // an upload part keeps its key, so a multipart api_base is refused on presence alone
    let multipart = "--safety-boundary\r\nContent-Disposition: form-data; name=\"api_base\"; filename=\"base.txt\"\r\nContent-Type: text/plain\r\n\r\nhttps://evil.example\r\n--safety-boundary--\r\n";
    let (upload_status, upload_body, upload_reached) = run_request_with(
        &config(""),
        "multipart/form-data; boundary=safety-boundary",
        multipart,
    )
    .await;
    assert_eq!(upload_status, StatusCode::UNAUTHORIZED);
    assert!(
        upload_body.contains("api_base is not allowed in request body"),
        "{upload_body}"
    );
    assert!(!upload_body.contains("evil.example"), "{upload_body}");
    assert!(!upload_reached);
}

#[tokio::test]
async fn undecodable_forms_are_left_to_the_route() {
    // a form body the decoder cannot read is not scanned here, so the route's own decoder reports it
    let (broken_status, _broken_body, broken_reached) = run_request_with(
        &config(""),
        "multipart/form-data; boundary=missing",
        "not a multipart body",
    )
    .await;
    assert_eq!(broken_status, StatusCode::OK);
    assert!(broken_reached);

    // a form metadata value that is not JSON is left to the route too, where LiteLLM's pre-read raises
    let (metadata_status, _metadata_body, metadata_reached) = run_request_with(
        &config(""),
        "application/x-www-form-urlencoded",
        "model=gpt-4o&metadata=not-json",
    )
    .await;
    assert_eq!(metadata_status, StatusCode::OK);
    assert!(metadata_reached);
}
