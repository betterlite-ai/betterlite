#![cfg(test)]

use super::decode;
use std::collections::BTreeMap;
use std::fs;
use std::path::PathBuf;
#[path = "corpus.rs"]
mod corpus;
use std::sync::Arc;

use axum::Router;
use axum::body::{Body, to_bytes};
use axum::http::{Request, StatusCode};
use axum::response::{IntoResponse as _, Response};
use betterlite_config::loader::ConfigLoader;
use betterlite_core::api::api_boundaries::ApiLimits;
use betterlite_models::prompt_contracts::TestPromptRequest;
use betterlite_prompts::dotprompt_templates::preview::render;
use rstest::rstest;
use serde::Deserialize;
use tower::ServiceExt as _;

use super::decode::{DecodeError, decode_preview_body, decode_prompt_upload};
use super::{CONVERT, PREVIEW, ToolError};
use crate::auth::auth_key_lookup::tests::caller_through_key_stage;
use crate::routes::router;
use crate::routes::tests::state_for;

const FORM: &str = "multipart/form-data; boundary=prompt";
const SOURCE: &str = "general_settings: {master_key: oracle-master}\nmodel_list:\n  - model_name: demo\n    litellm_params: {model: openai/gpt-4o-mini, api_key: dummy, mock_response: hello}\n";
const PREVIEW_BODY: &str = r#"{"dotprompt_content":"---\nmodel: demo\n---\nUser: hello"}"#;

fn upload(name: &str, content: &str) -> String {
    format!(
        "--prompt\r\nContent-Disposition: form-data; name=\"file\"; filename=\"{name}\"\r\n\r\n{content}\r\n--prompt--\r\n"
    )
}

fn application() -> Router {
    let config = ConfigLoader {
        lookup: BTreeMap::new(),
    }
    .load(SOURCE)
    .unwrap();
    router(state_for(&config), Router::new(), Router::new())
}

fn post(path: &str, content_type: &str, body: String) -> Request<Body> {
    let caller = caller_through_key_stage(r#"{"user_id":"ordinary","user_role":"internal_user"}"#);
    Request::post(path)
        .extension(caller)
        .header("content-type", content_type)
        .header("x-litellm-call-id", "preview-id")
        .body(Body::from(body))
        .unwrap()
}

#[tokio::test]
async fn ordinary_key_no_registry_write() {
    let config = ConfigLoader {
        lookup: BTreeMap::new(),
    }
    .load(SOURCE)
    .unwrap();
    let state = state_for(&config);
    let app = router(Arc::clone(&state), Router::new(), Router::new());
    let file = post(CONVERT, FORM, upload("..\\dir/v1.2.prompt", " {{name}} "));
    let converted = app.clone().oneshot(file).await.unwrap();
    assert_eq!(converted.status(), StatusCode::OK);
    let json = to_bytes(converted.into_body(), 1024).await.unwrap();
    assert_eq!(
        &*json,
        br#"{"prompt_id":"v1.2","json_data":{"content":"{{name}}","metadata":{}}}"#
    );
    let preview = post(PREVIEW, "application/json", PREVIEW_BODY.to_owned());
    let response = app.oneshot(preview).await.unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(response.headers()["x-litellm-call-id"], "preview-id");
    assert!(
        response.headers()["content-type"]
            .to_str()
            .unwrap()
            .starts_with("text/event-stream")
    );
    let events = String::from_utf8(
        to_bytes(response.into_body(), 65_536)
            .await
            .unwrap()
            .to_vec(),
    )
    .unwrap();
    assert!(events.contains("hello"));
    assert!(events.contains("[DONE]"));
    let registry = state.shared.prompts.read().await;
    assert!(registry.in_memory_prompts.is_empty());
    assert!(registry.prompt_id_to_custom_prompt.is_empty());
}

#[rstest]
#[case::preview(PREVIEW, "application/json", PREVIEW_BODY.to_owned())]
#[case::convert(CONVERT, FORM, upload("a.prompt", "hello"))]
#[tokio::test]
async fn requires_key(#[case] path: &str, #[case] media: &str, #[case] data: String) {
    let request = Request::post(path)
        .header("content-type", media)
        .body(Body::from(data))
        .unwrap();
    let response = application().oneshot(request).await.unwrap();
    assert_ne!(response.status(), StatusCode::OK);
    let body = to_bytes(response.into_body(), 4096).await.unwrap();
    assert!(body.starts_with(br#"{"error":"#));
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Detail {
    detail: String,
}

#[rstest]
#[case::model(PREVIEW, r#"{"dotprompt_content":"hidden"}"#.to_owned(), 400)]
#[case::empty(PREVIEW, r#"{"dotprompt_content":"---\nmodel: demo\n---\n  "}"#.to_owned(), 400)]
#[case::yaml(PREVIEW, r#"{"dotprompt_content":"---\nmodel: [hidden\n---\nhi"}"#.to_owned(), 400)]
#[case::syntax(PREVIEW, r#"{"dotprompt_content":"---\nmodel: demo\n---\n{{ hidden"}"#.to_owned(), 500)]
#[case::runtime(PREVIEW, r#"{"dotprompt_content":"---\nmodel: demo\n---\n{{ hidden() }}"}"#.to_owned(), 500)]
#[case::unsafe_base(PREVIEW, r#"{"dotprompt_content":"---\nmodel: demo\napi_base: https://hidden.example\n---\nhi"}"#.to_owned(),400)]
#[case::extension(CONVERT, upload("wrong.PROMPT", "---\nmodel: [hidden\n---\nhi"), 400)]
#[case::conversion(CONVERT, upload("right.prompt", "---\nmodel: [hidden\n---\nhi"), 500)]
#[tokio::test]
async fn detail_errors(#[case] path: &str, #[case] data: String, #[case] status: u16) {
    let media = if path == PREVIEW {
        "application/json"
    } else {
        FORM
    };
    let response = application()
        .oneshot(post(path, media, data))
        .await
        .unwrap();
    assert_eq!(response.status(), status);
    let bytes = to_bytes(response.into_body(), 4096).await.unwrap();
    let detail = serde_json::from_slice::<Detail>(&bytes).unwrap().detail;
    assert!(!detail.is_empty());
    assert!(!detail.contains("hidden"));
}

#[test]
fn rejects_wrong_field_types() {
    let limits = ApiLimits::default();
    let json = br#"{"dotprompt_content":"test","conversation_history":[{"content":2}]}"#;
    assert!(matches!(
        decode_preview_body(json, &limits),
        Err(DecodeError::Json(_))
    ));
    assert!(matches!(
        decode_preview_body(b"{}", &limits),
        Err(DecodeError::Json(_))
    ));
    let nullable =
        br#"{"dotprompt_content":"hi","conversation_history":null,"prompt_variables":null}"#;
    let input = decode_preview_body(nullable, &limits).unwrap();
    assert_eq!(input.conversation_history, None);
    assert_eq!(input.prompt_variables, None);
}

#[derive(Deserialize)]
struct Rejection {
    error: Fields,
}

#[derive(Deserialize)]
struct Fields {
    r#type: String,
    param: String,
    code: String,
}

async fn assert_limit(response: Response, status: u16, param: &str, code: &str) {
    assert_eq!(response.status(), status);
    let bytes = to_bytes(response.into_body(), 4096).await.unwrap();
    let fields = serde_json::from_slice::<Rejection>(&bytes).unwrap().error;
    assert_eq!(fields.r#type, "invalid_request_error");
    assert_eq!(fields.param, param);
    assert_eq!(fields.code, code);
}

#[tokio::test]
async fn limits_body_and_upload() {
    let limits = ApiLimits::default();
    assert_eq!(limits.max_json_bytes, 16_777_216);
    let mut body = PREVIEW_BODY.as_bytes().to_vec();
    body.resize(limits.max_json_bytes, b' ');
    decode_preview_body(&body, &limits).unwrap();
    body.push(b' ');
    let failure = decode_preview_body(&body, &limits).unwrap_err();
    assert_limit(
        ToolError::from(failure).into_response(),
        413,
        "body",
        "request_too_large",
    )
    .await;
    let remaining = limits
        .max_json_bytes
        .checked_sub(upload("a.prompt", "").len())
        .unwrap();
    let mut form = upload("a.prompt", &"a".repeat(remaining));
    decode_prompt_upload(FORM.as_bytes(), form.as_bytes(), &limits).unwrap();
    form.push(' ');
    let rejected = decode_prompt_upload(FORM.as_bytes(), form.as_bytes(), &limits).unwrap_err();
    assert_limit(
        ToolError::from(rejected).into_response(),
        413,
        "body",
        "request_too_large",
    )
    .await;
}

fn template(source: &str) -> TestPromptRequest {
    TestPromptRequest {
        dotprompt_content: format!("---\nmodel: demo\n---\n{source}"),
        prompt_variables: None,
        conversation_history: None,
    }
}

#[rstest]
#[case::template("a".repeat(65_536))]
#[case::render(format!("{{% for i in range(1024) %}}{}{{% endfor %}}","x".repeat(1024)))]
#[tokio::test]
async fn limits_render(#[case] source: String) {
    render(template(&source)).unwrap();
    let error = render(template(&format!("{source}x"))).unwrap_err();
    assert_limit(
        ToolError::from(error).into_response(),
        413,
        "dotprompt_content",
        "prompt_too_large",
    )
    .await;
}

#[tokio::test]
async fn limits_fuel() {
    let source = "{% for i in range(1000) %}{% for j in range(1000) %}x{% endfor %}{% endfor %}";
    let error = render(template(source)).unwrap_err();
    assert_limit(
        ToolError::from(error).into_response(),
        400,
        "dotprompt_content",
        "prompt_render_limit",
    )
    .await;
}

#[rstest]
fn replay_prompt_tools_corpus(#[files("fuzz/corpus/prompt_tools/*")] path: PathBuf) {
    let bytes = fs::read(path).unwrap();
    corpus::exercise(&bytes);
}
