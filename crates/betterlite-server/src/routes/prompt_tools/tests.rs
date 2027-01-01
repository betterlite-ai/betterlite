#![cfg(test)]

use std::collections::BTreeMap;
use std::fs;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use axum::Router;
use axum::body::{Body, to_bytes};
use axum::http::{Request, StatusCode};
use axum::response::{IntoResponse as _, Response};
use betterlite_auth::auth_errors::conversion::AuthFailure;
use betterlite_config::loader::ConfigLoader;
use betterlite_config::sections::deployment_construction::RouterConstruction;
use betterlite_core::api::api_boundaries::ApiLimits;
use betterlite_db::budget_permission_rows::JsonData;
use betterlite_http_fixture::error::FixtureError;
use betterlite_http_fixture::reply::reply;
use betterlite_http_fixture::server::{serve, serve_each};
use betterlite_models::prompt_contracts::{PromptParams, TestPromptRequest};
use betterlite_prompts::dotprompt_templates::preview::render;
use rstest::rstest;
use serde::Deserialize;
use tower::ServiceExt as _;

#[path = "corpus.rs"]
mod corpus;

use super::decode::{self, DecodeError, decode_preview_body, decode_prompt_upload};
use super::{CONVERT, PREVIEW, ToolError};
use crate::auth::route_match::admit;
use crate::routes::tests::router;
use crate::routes::tests::state_for;
use crate::state::ServerState;
use crate::virtual_key_auth::ports::{CustomAuth, CustomRequest};

const FORM: &str = "multipart/form-data; boundary=prompt";
const SOURCE: &str = "general_settings: {master_key: oracle-master}\nmodel_list:\n  - model_name: demo\n    litellm_params: {model: openai/gpt-4o-mini, api_base: 'http://127.0.0.1:9/v1', api_key: dummy, mock_response: hi}\n";
const PREVIEW_BODY: &str = r#"{"dotprompt_content":"---\nmodel: demo\n---\nUser: hello"}"#;

fn upload(name: &str, content: &str) -> String {
    format!(
        "--prompt\r\nContent-Disposition: form-data; name=\"file\"; filename=\"{name}\"\r\n\r\n{content}\r\n--prompt--\r\n"
    )
}

// the booted proxy, whose startup installs the router the preview plans on
fn installed(state: &ServerState) {
    let router = &state.shared.router;
    let construction = RouterConstruction::default();
    assert!(
        router
            .install_from_config(&state.config, false, construction)
            .unwrap()
    );
}

fn application(source: &str) -> Router {
    let config = ConfigLoader {
        lookup: BTreeMap::new(),
    }
    .load(source)
    .unwrap();
    let state = state_for(&config);
    installed(&state);
    router(state, Router::new(), Router::new())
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
    installed(&state);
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
    let bytes = to_bytes(response.into_body(), 0x0001_0000).await.unwrap();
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
    let response = application(SOURCE).oneshot(request).await.unwrap();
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
    let response = application(SOURCE).oneshot(request).await.unwrap();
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
        Err(DecodeError::Json { .. })
    ));
    assert!(matches!(
        decode_preview_body(b"{}", &limits),
        Err(DecodeError::Json { .. })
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
    assert_eq!(limits.max_json_bytes, 0x0100_0000);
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
#[case::template("a".repeat(0x0001_0000))]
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
        application(SOURCE).oneshot(request).await.unwrap().status(),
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
    let app = application(SOURCE);
    let large = vec![b'x'; 0x0100_0001];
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
    let response = application(SOURCE).oneshot(request).await.unwrap();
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

#[rstest]
#[case::absent("", String::new())]
#[case::non_form("application/json", "{}".to_owned())]
#[case::unselected(FORM, upload("", ""))]
#[tokio::test]
async fn missing_upload(#[case] media: &str, #[case] body: String) {
    let failure =
        decode_prompt_upload(media.as_bytes(), body.as_bytes(), &ApiLimits::default()).unwrap_err();
    assert!(matches!(failure, DecodeError::MissingFile));
    let response = ToolError::from(failure).into_response();
    assert_eq!(response.status(), StatusCode::UNPROCESSABLE_ENTITY);
    let bytes = to_bytes(response.into_body(), 4096).await.unwrap();
    assert_eq!(&*bytes, br#"{"detail":[{"type":"missing","loc":["body","file"],"msg":"Field required","input":null}]}"#);
}

#[test]
fn distinguishes_empty_file() {
    let limits = ApiLimits::default();
    let unnamed = upload("", "text");
    assert!(matches!(
        decode_prompt_upload(FORM.as_bytes(), unnamed.as_bytes(), &limits),
        Err(DecodeError::Extension)
    ));
    let named = upload("blank.prompt", "");
    decode_prompt_upload(FORM.as_bytes(), named.as_bytes(), &limits).unwrap();
    let invalid =
        decode_prompt_upload(b"multipart/form-data", named.as_bytes(), &limits).unwrap_err();
    assert_eq!(
        ToolError::from(invalid).into_response().status(),
        StatusCode::BAD_REQUEST
    );
}

#[test]
fn limits_form_parts() {
    let field = "--prompt\r\nContent-Disposition: form-data; name=\"text\"\r\n\r\nx\r\n";
    let full = format!("{}{}", field.repeat(999), upload("test.prompt", "text"));
    let limits = ApiLimits::default();
    decode_prompt_upload(FORM.as_bytes(), full.as_bytes(), &limits).unwrap();
    let overflow = format!("{field}{full}");
    let error = decode_prompt_upload(FORM.as_bytes(), overflow.as_bytes(), &limits).unwrap_err();
    assert_eq!(
        ToolError::from(error).into_response().status(),
        StatusCode::BAD_REQUEST
    );
    let encoded = "a=1&".repeat(1000);
    let invalid = decode_prompt_upload(
        b"application/x-www-form-urlencoded",
        encoded.as_bytes(),
        &limits,
    )
    .unwrap_err();
    assert_eq!(
        ToolError::from(invalid).into_response().status(),
        StatusCode::BAD_REQUEST
    );
}

#[rstest]
#[case::empty("", "missing", r#"["body"]"#, "null")]
#[case::null("null", "model_attributes_type", r#"["body"]"#, "null")]
#[case::padded_null(" null\n", "model_attributes_type", r#"["body"]"#, "null")]
#[case::scalar("5", "model_attributes_type", r#"["body"]"#, "5")]
#[case::root_string(r#""secret""#, "model_attributes_type", r#"["body"]"#, r#""""#)]
#[case::root_array("[]", "model_attributes_type", r#"["body"]"#, "[]")]
#[case::positional(
    r#"["secret",null,null]"#,
    "model_attributes_type",
    r#"["body"]"#,
    "[]"
)]
#[case::duplicate(
    r#"{"dotprompt_content":"secret","dotprompt_content":"secret"}"#,
    "value_error",
    r#"["body"]"#,
    "{}"
)]
#[case::broken_array("[", "json_invalid", r#"["body",1]"#, r#""""#)]
#[case::missing("{}", "missing", r#"["body","dotprompt_content"]"#, "{}")]
#[case::syntax("{", "json_invalid", r#"["body",1]"#, r#""""#)]
#[case::string(
    r#"{"dotprompt_content":42}"#,
    "string_type",
    r#"["body","dotprompt_content"]"#,
    "42"
)]
#[case::list(
    r#"{"dotprompt_content":"secret","conversation_history":false}"#,
    "list_type",
    r#"["body","conversation_history"]"#,
    "false"
)]
#[case::nested(
    r#"{"dotprompt_content":"secret","conversation_history":[{"content":5}]}"#,
    "string_type",
    r#"["body","conversation_history",0,"content"]"#,
    "5"
)]
#[case::text(
    r#"{"dotprompt_content":"secret","conversation_history":"secret"}"#,
    "list_type",
    r#"["body","conversation_history"]"#,
    r#""""#
)]
#[case::array(
    r#"{"dotprompt_content":["secret"]}"#,
    "string_type",
    r#"["body","dotprompt_content"]"#,
    "[]"
)]
#[case::map(
    r#"{"dotprompt_content":"secret","prompt_variables":true}"#,
    "dict_type",
    r#"["body","prompt_variables"]"#,
    "true"
)]
#[case::variables_array(
    r#"{"dotprompt_content":"secret","prompt_variables":[]}"#,
    "dict_type",
    r#"["body","prompt_variables"]"#,
    "[]"
)]
#[case::history_item(
    r#"{"dotprompt_content":"secret","conversation_history":[{},true]}"#,
    "dict_type",
    r#"["body","conversation_history",1]"#,
    "true"
)]
#[case::null_item(
    r#"{"dotprompt_content":"secret","conversation_history":[null]}"#,
    "dict_type",
    r#"["body","conversation_history",0]"#,
    "null"
)]
#[tokio::test]
async fn validation_issues(
    #[case] body: &str,
    #[case] kind: &str,
    #[case] loc: &str,
    #[case] input: &str,
) {
    let error = decode_preview_body(body.as_bytes(), &ApiLimits::default()).unwrap_err();
    let response = ToolError::from(error).into_response();
    assert_eq!(response.status(), StatusCode::UNPROCESSABLE_ENTITY);
    let bytes = to_bytes(response.into_body(), 4096).await.unwrap();
    let text = str::from_utf8(&bytes).unwrap();
    assert!(text.starts_with(r#"{"detail":[{"#));
    assert!(text.contains(&format!(r#""type":"{kind}""#)));
    assert!(text.contains(&format!(r#""loc":{loc}"#)));
    assert!(text.contains(&format!(r#""input":{input}"#)));
    assert!(!text.contains("secret"));
    if kind == "model_attributes_type" {
        assert!(
            text.contains("Input should be a valid dictionary or object to extract fields from")
        );
    }
    if kind == "value_error" {
        assert!(text.contains("Invalid field value"));
    }
    if kind == "dict_type" {
        assert!(text.contains(r#""msg":"Input should be a valid dictionary""#));
    }
}

#[tokio::test]
async fn unknown_model_detail() {
    let request = Request::post(PREVIEW)
        .header("authorization", "Bearer oracle-master")
        .header("content-type", "application/json")
        .body(Body::from(PREVIEW_BODY.replace("demo", "missing")))
        .unwrap();
    let response = application(SOURCE).oneshot(request).await.unwrap();
    assert_eq!(response.status(), StatusCode::BAD_REQUEST);
    let bytes = to_bytes(response.into_body(), 4096).await.unwrap();
    assert_eq!(&*bytes,br#"{"detail":{"error":"/chat/completions: Invalid model name passed in model=missing. Call `/v1/models` to view available models for your key."}}"#);
}

#[tokio::test]
async fn retry_header_retries_on_the_router() {
    let json = [("content-type", "application/json")];
    let failed = reply(
        "500 Internal Server Error",
        &json,
        r#"{"error":{"message":"down"}}"#,
    );
    let events = [("content-type", "text/event-stream")];
    let answered = reply("200 OK", &events, "data: [DONE]\n\n");
    let upstream = serve_each(vec![failed, answered]).unwrap();
    // the router's own retries stay off, so only the header's one retry reaches the second reply
    let source = SOURCE
        .replace("127.0.0.1:9", &upstream.address.to_string())
        .replace(", mock_response: hi", "")
        .replace(
            "model_list:",
            "router_settings: {num_retries: 0}\nmodel_list:",
        );
    let request = Request::post(PREVIEW)
        .header("authorization", "Bearer oracle-master")
        .header("content-type", "application/json")
        .header("x-litellm-num-retries", "1")
        .body(Body::from(PREVIEW_BODY))
        .unwrap();
    let response = application(&source).oneshot(request).await.unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    let bytes = to_bytes(response.into_body(), 0x0001_0000).await.unwrap();
    assert!(str::from_utf8(&bytes).unwrap().contains("[DONE]"));
    assert_eq!(upstream.finish().unwrap().len(), 2);
}

#[tokio::test]
async fn preview_serves_a_model_only_the_router_knows() {
    let source = SOURCE.replace(
        "model_list:",
        "router_settings: {model_group_alias: {alias: demo}}\nmodel_list:",
    );
    let request = Request::post(PREVIEW)
        .header("authorization", "Bearer oracle-master")
        .header("content-type", "application/json")
        .body(Body::from(
            PREVIEW_BODY.replace("model: demo", "model: alias"),
        ))
        .unwrap();
    let response = application(&source).oneshot(request).await.unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    let bytes = to_bytes(response.into_body(), 0x0001_0000).await.unwrap();
    assert!(str::from_utf8(&bytes).unwrap().contains(r#""hi""#));
}

// the chat route refuses these before any provider call, as it does on /chat/completions
#[rstest]
#[case::typed("max_tokens", "wrong")]
#[case::mock_timeout("mock_timeout", "false")]
#[case::max_retries("max_retries", "2")]
#[case::mock_delay("mock_delay", "0")]
#[case::fallback_dict("context_window_fallback_dict", "{demo: large}")]
#[case::option("mock_timeout", "invalid")]
#[case::retries("max_retries", "-2")]
#[case::delay("mock_delay", "-1")]
// the mock gate refuses a mock key by presence, so a null one is refused as well
#[case::null_delay("mock_delay", "null")]
#[case::null_timeout("mock_timeout", "null")]
#[case::context("context_window_fallback_dict", "1")]
#[tokio::test]
async fn invalid_chat_field(#[case] param: &str, #[case] value: &str) {
    let data = PREVIEW_BODY.replace("model: demo", &format!("model: demo\\n{param}: {value}"));
    let request = Request::post(PREVIEW)
        .header("authorization", "Bearer oracle-master")
        .header("content-type", "application/json")
        .body(Body::from(data))
        .unwrap();
    let upstream = serve(reply("200 OK", &[], "{}"), Duration::ZERO).unwrap();
    let source = SOURCE
        .replace("127.0.0.1:9", &upstream.address.to_string())
        .replace(", mock_response: hi", "");
    let response = application(&source).oneshot(request).await.unwrap();
    assert!(matches!(upstream.finish(), Err(FixtureError::NoRequest)));
    assert_eq!(response.status(), StatusCode::BAD_REQUEST);
}

async fn provider_body(data: &'static str) -> String {
    let answer = reply(
        "200 OK",
        &[("content-type", "text/event-stream")],
        "data: [DONE]\n\n",
    );
    let upstream = serve(answer, Duration::ZERO).unwrap();
    let source = SOURCE
        .replace("127.0.0.1:9", &upstream.address.to_string())
        .replace(", mock_response: hi", "");
    let request = Request::post(PREVIEW)
        .header("authorization", "Bearer oracle-master")
        .header("content-type", "application/json")
        .body(Body::from(data))
        .unwrap();
    let response = application(&source).oneshot(request).await.unwrap();
    let sent = upstream.finish().unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    sent.body
}

#[tokio::test]
async fn provider_receives_context() {
    let data = r#"{"dotprompt_content":"---\nmodel: demo\nallowed_openai_params: [context_management]\ncontext_management: [{type: compaction, compact_threshold: 1000}]\n---\nUser: hello"}"#;
    let body = provider_body(data).await;
    let fields = serde_json::from_str::<PromptParams>(&body).unwrap();
    let expected = serde_json::from_str::<PromptParams>(
        r#"{"context_management":[{"type":"compaction","compact_threshold":1000}]}"#,
    )
    .unwrap();
    assert_eq!(fields["context_management"], expected["context_management"]);
}

#[tokio::test]
async fn provider_omits_call_controls() {
    let data = r#"{"dotprompt_content":"---\nmodel: demo\nmax_tokens: 7\ncaching: null\nmax_retries: null\ncontext_window_fallback_dict: null\ncache_key: private\n_litellm_test: private\n---\nUser: hello"}"#;
    let body = provider_body(data).await;
    let fields = serde_json::from_str::<PromptParams>(&body).unwrap();
    assert!(fields.contains_key("max_tokens"));
    let controls = ["caching", "max_retries", "context_window_fallback_dict"];
    assert!(controls.iter().all(|key| !fields.contains_key(*key)));
    assert!(!body.contains("private"));
}

// route_request sends a comma model with fastest_response to the router's batch call, not to the unknown-model answer
#[tokio::test]
async fn preview_batches_a_comma_model_on_the_router() {
    let stream = concat!(
        r#"data: {"id":"c1","object":"chat.completion.chunk","created":7,"model":"gpt-4o-mini","choices":[{"index":0,"delta":{"role":"assistant","content":"good"},"finish_reason":"stop"}]}"#,
        "\n\ndata: [DONE]\n\n"
    );
    let answer = reply("200 OK", &[("content-type", "text/event-stream")], stream);
    let upstream = serve(answer, Duration::ZERO).unwrap();
    // beta is a second router group whose provider refuses the connection, so only demo answers
    let mut source = SOURCE
        .replace("127.0.0.1:9", &upstream.address.to_string())
        .replace(", mock_response: hi", "");
    source.push_str("  - model_name: beta\n    litellm_params: {model: openai/gpt-4o-mini, api_base: 'http://127.0.0.1:9/v1', api_key: dummy}\n");
    let data = r#"{"dotprompt_content":"---\nmodel: beta,demo\nfastest_response: true\n---\nUser: hello"}"#;
    let request = Request::post(PREVIEW)
        .header("authorization", "Bearer oracle-master")
        .header("content-type", "application/json")
        .body(Body::from(data))
        .unwrap();
    let response = application(&source).oneshot(request).await.unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(
        response.headers()["x-litellm-fastest_response_batch_completion"],
        "True"
    );
    let bytes = to_bytes(response.into_body(), 0x0001_0000).await.unwrap();
    assert!(
        str::from_utf8(&bytes)
            .unwrap()
            .contains(r#""content":"good""#)
    );
    upstream.finish().unwrap();
}
