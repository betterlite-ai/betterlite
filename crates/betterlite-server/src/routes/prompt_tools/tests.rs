#![cfg(test)]

use std::collections::BTreeMap;
use std::fs;
use std::path::PathBuf;
use std::sync::Arc;

use async_trait::async_trait;
use axum::Router;
use axum::body::{Body, to_bytes};
use axum::http::{Request, StatusCode};
use axum::response::{IntoResponse as _, Response};
use betterlite_auth::auth_errors::conversion::AuthFailure;
use betterlite_config::loader::ConfigLoader;
use betterlite_core::api::api_boundaries::ApiLimits;
use betterlite_db::budget_permission_rows::JsonData;
use betterlite_models::prompt_contracts::TestPromptRequest;
use betterlite_prompts::dotprompt_templates::preview::render;
use rstest::rstest;
use serde::Deserialize;
use tower::ServiceExt as _;

#[path = "corpus.rs"]
mod corpus;

use super::decode::{self, DecodeError, decode_preview_body, decode_prompt_upload};
use super::{CONVERT, PREVIEW, ToolError};
use crate::auth::route_match::admit;
use crate::routes::router;
use crate::routes::tests::state_for;
use crate::virtual_key_auth::ports::{CustomAuth, CustomRequest};

const FORM: &str = "multipart/form-data; boundary=prompt";
const SOURCE: &str = "general_settings: {master_key: oracle-master}\nmodel_list:\n  - model_name: demo\n    litellm_params: {model: openai/gpt-4o-mini, api_base: 'http://127.0.0.1:9/v1', api_key: dummy, mock_response: hi}\n";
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

struct OrdinaryKey;

#[async_trait]
impl CustomAuth for OrdinaryKey {
    async fn authenticate(&self, request: CustomRequest<'_>) -> Result<JsonData, AuthFailure> {
        assert!(request.api_key.is_some());
        Ok(JsonData::Object(BTreeMap::from([
            (
                "user_id".to_owned(),
                JsonData::String("ordinary".to_owned()),
            ),
            (
                "user_role".to_owned(),
                JsonData::String("internal_user".to_owned()),
            ),
        ])))
    }
}

fn post(path: &str, content_type: &str, body: String) -> Request<Body> {
    Request::post(path)
        .header("authorization", "Bearer sk-ordinary")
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
    let mut state = state_for(&config);
    Arc::get_mut(&mut state).unwrap().virtual_key_auth.custom = Some(Arc::new(OrdinaryKey));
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
    let bytes = to_bytes(response.into_body(), 65_536).await.unwrap();
    let events = str::from_utf8(&bytes).unwrap();
    assert!(events.contains(r#""hi""#));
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
    assert_eq!(response.status(), StatusCode::UNAUTHORIZED);
    let body = to_bytes(response.into_body(), 4096).await.unwrap();
    let fields = serde_json::from_slice::<Rejection>(&body).unwrap().error;
    assert_eq!(fields.r#type, "auth_error");
    assert_eq!(fields.param, "None");
    assert_eq!(fields.code, "401");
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
    let request = Request::post(path)
        .header("content-type", media)
        .header("authorization", "Bearer oracle-master")
        .body(Body::from(data))
        .unwrap();
    let response = application().oneshot(request).await.unwrap();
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

#[rstest]
#[case::preview("/v1/prompts/test")]
#[case::upload("/v1/utils/dotprompt_json_converter")]
#[case::near_miss("/utils/dotprompt_json_converter/other")]
#[tokio::test]
async fn no_aliases(#[case] path: &str) {
    let request = Request::post(path).body(Body::empty()).unwrap();
    assert_eq!(
        application().oneshot(request).await.unwrap().status(),
        StatusCode::NOT_FOUND
    );
}

#[test]
fn upload_checks_file_field() {
    let limits = ApiLimits::default();
    let other = upload("a.prompt", "secret").replace("name=\"file\"", "name=\"other\"");
    let err = decode_prompt_upload(FORM.as_bytes(), other.as_bytes(), &limits).unwrap_err();
    assert!(matches!(err, DecodeError::MissingFile));
    let wrong = upload("bad.PROMPT", "private");
    let error = decode_prompt_upload(FORM.as_bytes(), wrong.as_bytes(), &limits).unwrap_err();
    assert_eq!(format!("{error:?}"), "file must have a .prompt extension");
    let uploaded = upload(r"..\folder\safe.v2.prompt", "private");
    let result = decode_prompt_upload(FORM.as_bytes(), uploaded.as_bytes(), &limits).unwrap();
    assert_eq!(format!("{result:?}"), "Converted { .. }");
    let text = serde_json::to_string(&result).unwrap();
    assert!(text.contains(r#""prompt_id":"safe.v2""#));
}

#[tokio::test]
async fn limits_http_bodies() {
    let app = application();
    let large = vec![b'x'; 16_777_217];
    let request = Request::post(PREVIEW)
        .header("authorization", "Bearer oracle-master")
        .body(Body::from(large))
        .unwrap();
    let response = app.oneshot(request).await.unwrap();
    assert_limit(response, 413, "body", "request_too_large").await;
}

#[test]
fn diagnostics_exclude_input() {
    let invalid = upload("a.prompt", "---\nname: [private\n---\nx");
    let error = decode_prompt_upload(FORM.as_bytes(), invalid.as_bytes(), &ApiLimits::default())
        .unwrap_err();
    let failure = ToolError::from(error);
    assert_eq!(
        format!("{failure:?}"),
        "could not convert the uploaded prompt"
    );
}

#[tokio::test]
async fn upload_bad_utf8_is_internal() {
    let mut body = upload("example.prompt", "~").into_bytes();
    let marker = body.iter_mut().find(|byte| **byte == b'~').unwrap();
    *marker = 0xff;
    let request = Request::post(CONVERT)
        .header("authorization", "Bearer oracle-master")
        .header("content-type", FORM)
        .body(Body::from(body))
        .unwrap();
    let response = application().oneshot(request).await.unwrap();
    assert_eq!(response.status(), StatusCode::INTERNAL_SERVER_ERROR);
    let bytes = to_bytes(response.into_body(), 4096).await.unwrap();
    let detail = serde_json::from_slice::<Detail>(&bytes).unwrap();
    assert_eq!(detail.detail, "could not convert the uploaded prompt");
}

#[test]
fn admits_only_exact_converter() {
    admit(CONVERT, "POST").unwrap();
    admit(PREVIEW, "POST").unwrap();
    admit("/utils/dotprompt_json_converter/extra", "POST").unwrap_err();
    admit("/v1/utils/dotprompt_json_converter", "POST").unwrap_err();
}

#[test]
fn replays_the_upload_seed() {
    let seed = include_bytes!("../../../fuzz/corpus/prompt_tools/upload");
    let [b'M', high, low, rest @ ..] = seed.as_slice() else {
        panic!("missing multipart seed header");
    };
    let length = usize::from(u16::from_be_bytes([*high, *low]));
    let (header, bytes) = rest.split_at_checked(length).unwrap();
    let result = decode_prompt_upload(header, bytes, &ApiLimits::default()).unwrap();
    let text = serde_json::to_string(&result).unwrap();
    assert_eq!(
        text,
        r#"{"prompt_id":"demo.v1","json_data":{"content":"{{hello}}","metadata":{"stream":false}}}"#
    );
}
