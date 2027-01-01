#![cfg(test)]

use std::collections::BTreeMap;
use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use axum::Router;
use axum::body::{Body, to_bytes};
use axum::http::{HeaderMap, Request, StatusCode};
use betterlite_auth::resolved_key::auth::{AuthInput, UserAPIKeyAuth};
use betterlite_config::loader::ConfigLoader;
use betterlite_config::sections::deployment_construction::RouterConstruction;
use betterlite_config::sections::settings::JsonValue;
use betterlite_core::routes::CallType;
use betterlite_core::routes::hook_call_type::HookCallType;
use betterlite_guardrails::guardrail_startup::from_config::start_from_config;
use betterlite_http_fixture::reply::reply;
use betterlite_http_fixture::request::Request as Sent;
use betterlite_http_fixture::server::{Serving, serve, serve_each};
use betterlite_ocr::json::Json;
use betterlite_ocr::ocr_config::connection::OcrInputSource;
use betterlite_openai::openai_base_config::Object;
use betterlite_server_base::auth_context::testing::master_caller;
use rstest::rstest;
use secrecy::ExposeSecret as _;
use tokio::task::JoinSet;
use tower::ServiceExt as _;

use super::{Pipeline, mount};
use crate::api::ocr_request::{FormField, FormValue};
use crate::api::ocr_wiring::call::{connection_inputs, options};
use crate::app::callbacks::start;
use crate::app::inference::pre_call::pre_call_step;
use crate::app::tests::started_state;
use crate::auth::auth_context_sources::rewrite::Markers;
use crate::pre_call::failure::{PreCallError, PreCallFailure};
use crate::pre_call::route_type::RouteType;
use crate::pre_call::step_port::{PreCall, PreCallInput, PreCallOutput};
use crate::proxy_logging::testing::{TestProxyLogging, proxy_logging};
use crate::routes::tests::{executor_and_shared, router};
use crate::state::ServerState;

const OK: &str =
    r#"{"pages":[{"index":0,"markdown":"Answer"}],"usage_info":{"pages_processed":1}}"#;
const DOCUMENT: &str = r#"{"model":"scan","document":{"type":"document_url","document_url":"https://example.org/a.pdf"},"pages":[0],"include_image_base64":false}"#;
const MULTIPART: &str = "multipart/form-data; boundary=report";

fn state(base: &str) -> (Arc<ServerState>, TestProxyLogging) {
    let yaml = format!(
        "general_settings: {{master_key: sk-master}}\nmodel_list:\n  - model_name: scan\n    litellm_params: {{model: mistral/mistral-ocr-latest, api_key: deployed, api_base: '{base}/v1'}}\n"
    );
    let config = ConfigLoader {
        lookup: BTreeMap::new(),
    }
    .load(&yaml)
    .unwrap();
    let (executor, mut shared) = executor_and_shared(&config, BTreeMap::new(), None);
    let recorded = proxy_logging().unwrap();
    shared.proxy_logging = Arc::clone(&recorded.logging);
    let server = ServerState::new(&config, Arc::new(executor), Arc::new(shared));
    // route_request sends an OCR call to the router, which has to be installed
    let construction = RouterConstruction::default();
    let handle = &server.shared.router;
    assert!(
        handle
            .install_from_config(&config, false, construction)
            .unwrap()
    );
    (Arc::new(server), recorded)
}

fn provider(status: &str, body: &str) -> (Arc<ServerState>, TestProxyLogging, Serving) {
    let answer = reply(status, &[("content-type", "application/json")], body);
    let server = serve(answer, Duration::ZERO).unwrap();
    let (app, recorded) = state(&format!("http://{}", server.address));
    (app, recorded, server)
}

async fn capture_request(server: Serving) -> (String, JsonValue) {
    let mut tasks = JoinSet::new();
    tasks.spawn_blocking(move || server.finish());
    let sent = tasks.join_next().await.unwrap().unwrap().unwrap();
    assert!(sent.line.starts_with("POST /v1/ocr "));
    let headers = sent.head.to_ascii_lowercase();
    assert!(headers.contains("authorization: bearer deployed"));
    (headers, serde_json::from_str(&sent.body).unwrap())
}

fn input(path: &str, content: &str, body: &str) -> Request<Body> {
    Request::post(path)
        .header("content-type", content)
        .header("authorization", "Bearer sk-master")
        .header("x-litellm-call-id", "scan-id")
        .body(Body::from(body.to_owned()))
        .unwrap()
}

async fn send(
    server: &Arc<ServerState>,
    request: Request<Body>,
    status: StatusCode,
) -> (HeaderMap, JsonValue) {
    let app = router(Arc::clone(server), Router::new(), Router::new());
    let (parts, stream) = app.oneshot(request).await.unwrap().into_parts();
    let bytes = to_bytes(stream, 0x0001_0000).await.unwrap();
    assert_eq!(parts.status, status, "{bytes:?}");
    (parts.headers, serde_json::from_slice(&bytes).unwrap())
}

#[rstest]
#[case::short("/ocr")]
#[case::versioned("/v1/ocr")]
#[tokio::test]
async fn aliases_use_aocr(#[case] path: &str) {
    let (app, recorded, server) = provider("200 OK", OK);
    let request = input(path, "application/json", DOCUMENT);
    let (headers, body) = send(&app, request, StatusCode::OK).await;
    assert_eq!(body["object"], "ocr");
    assert_eq!(body["model"], "scan");
    assert_eq!(body["pages"][0]["markdown"], "Answer");
    assert_eq!(headers["content-type"], "application/json");
    assert_eq!(headers["x-litellm-call-id"], "scan-id");
    let calls = recorded.hooks.calls();
    assert_eq!(calls.during, vec![HookCallType::Known(CallType::Aocr)]);
    assert_eq!(calls.successes, 1);
    assert_eq!(calls.headers, 1);
    assert_eq!(calls.failures, 0);
    let (_, sent) = capture_request(server).await;
    assert_eq!(sent["model"], "mistral-ocr-latest");
    assert_eq!(sent["pages"], JsonValue::from([0_u32]));
    assert_eq!(sent["include_image_base64"], false);
    assert_eq!(
        sent["document"]["document_url"],
        "https://example.org/a.pdf"
    );
    assert!(sent.get("metadata").is_none());
}

#[rstest]
#[case::header(None, "native", true)]
#[case::body(Some("native"), "litellm", true)]
#[case::normalized(Some("litellm"), "native", false)]
#[tokio::test]
async fn format_after_success(
    #[case] format: Option<&str>,
    #[case] header: &str,
    #[case] native: bool,
) {
    let (app, recorded, server) = provider("200 OK", OK);
    recorded
        .hooks
        .set_headers(BTreeMap::from([("x-hook".to_owned(), "kept".to_owned())]));
    let masked =
        serde_json::from_str(r#"{"model":"hook-model","pages":[{"markdown":"masked"}]}"#).unwrap();
    recorded.hooks.set_success(Ok(masked));
    let mut data: JsonValue = serde_json::from_str(DOCUMENT).unwrap();
    data["req_format"] = JsonValue::from(format);
    let mut request = input("/ocr", "application/json", &data.to_string());
    request
        .headers_mut()
        .insert("x-req-format", header.parse().unwrap());
    let (headers, body) = send(&app, request, StatusCode::OK).await;
    assert_eq!(headers["x-hook"], "kept");
    assert_eq!(headers["x-litellm-call-id"], "scan-id");
    assert_eq!(headers["content-type"], "application/json");
    assert_eq!(recorded.hooks.calls().successes, 1);
    if native {
        assert_eq!(body, serde_json::from_str::<JsonValue>(OK).unwrap());
    } else {
        assert_eq!(body["model"], "scan");
        assert_eq!(body["pages"][0]["markdown"], "masked");
    }
    assert!(capture_request(server).await.1.get("req_format").is_none());
}

#[rstest]
#[case::wire(false)]
#[case::cached(true)]
#[tokio::test]
async fn uploads_inline_pdf(#[case] cached: bool) {
    let (app, _recorded, server) = provider("200 OK", OK);
    let form = concat!(
        "--report\r\nContent-Disposition: form-data; name=\"model\"\r\n\r\nscan\r\n",
        "--report\r\nContent-Disposition: form-data; name=\"file\"; filename=\"a.pdf\"\r\nContent-Type: application/pdf\r\n\r\n%PDF-1.4\r\n--report--\r\n"
    );
    let mut request = input("/v1/ocr", MULTIPART, if cached { "" } else { form });
    if cached {
        cached_upload(&mut request);
        request.extensions_mut().insert(Markers {
            normalized: false,
            resolved: false,
            client_model: Some("requested".to_owned()),
        });
        let response = mount(Pipeline {
            step: pre_call_step(&app),
            server: app,
        })
        .oneshot(request)
        .await
        .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        let bytes = to_bytes(response.into_body(), 0x0001_0000).await.unwrap();
        let body: JsonValue = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(body["model"], "requested");
    } else {
        let (_, body) = send(&app, request, StatusCode::OK).await;
        assert_eq!(body["object"], "ocr");
        assert_eq!(body["model"], "scan");
    }
    assert_eq!(
        capture_request(server).await.1["document"]["document_url"],
        "data:application/pdf;base64,JVBERi0xLjQ="
    );
}

#[tokio::test]
async fn deployment_credentials_stay_on_the_configured_endpoint() {
    let (app, recorded) = state("http://127.0.0.1:1");
    let mut data: Object = serde_json::from_str(DOCUMENT).unwrap();
    data.insert("api_key".to_owned(), JsonValue::from("wrong"));
    data.insert(
        "api_base".to_owned(),
        JsonValue::from("https://wrong.invalid"),
    );
    let deployment = app.config.model_list.first().unwrap();
    let connection = connection_inputs(Some(&deployment.litellm_params), &data).unwrap();
    assert_eq!(
        connection.api_base.as_deref(),
        Some("http://127.0.0.1:1/v1")
    );
    assert_eq!(
        connection.api_key.as_ref().unwrap().expose_secret(),
        "deployed"
    );

    let wire = serde_json::to_string(&data).unwrap();
    let request = input("/v1/ocr", "application/json", &wire);
    let (_, body) = send(&app, request, StatusCode::UNAUTHORIZED).await;
    assert_eq!(body["error"]["type"], "auth_error");
    assert!(
        body["error"]["message"]
            .as_str()
            .unwrap()
            .contains("api_base")
    );
    assert!(recorded.hooks.calls().during.is_empty());
}

#[rstest]
#[case::missing(None, StatusCode::UNAUTHORIZED)]
#[case::unknown_without_db(Some("Bearer sk-unknown"), StatusCode::BAD_REQUEST)]
#[tokio::test]
async fn auth_before_ocr(#[case] key: Option<&str>, #[case] expected: StatusCode) {
    let (app, recorded) = state("http://127.0.0.1:1");
    let mut request = input("/ocr", "application/json", DOCUMENT);
    request.headers_mut().remove("authorization");
    if let Some(value) = key {
        request
            .headers_mut()
            .insert("authorization", value.parse().unwrap());
    }
    let (_, body) = send(&app, request, expected).await;
    assert!(body["error"].is_object());
    assert!(recorded.hooks.calls().during.is_empty());
}

#[rstest]
#[case::format(
    r#"{"model":"scan","req_format":"bad"}"#,
    StatusCode::BAD_REQUEST,
    "invalid_request_error"
)]
#[case::reducto(
    r#"{"model":"scan","document":{"type":"document_url","document_url":"reducto://foreign"}}"#,
    StatusCode::INTERNAL_SERVER_ERROR,
    "internal_server_error"
)]
#[tokio::test]
async fn parse_failure(#[case] data: &str, #[case] status: StatusCode, #[case] kind: &str) {
    let (app, recorded) = state("http://127.0.0.1:1");
    let (_, body) = send(&app, input("/ocr", "application/json", data), status).await;
    assert_eq!(body["error"]["type"], kind);
    assert_eq!(body["error"]["code"], status.as_str());
    assert!(body["error"]["param"].is_null());
    assert_eq!(recorded.hooks.calls().failures, 1);
    assert!(recorded.hooks.calls().during.is_empty());
}

#[tokio::test]
async fn provider_failure() {
    let (app, recorded, server) =
        provider("400 Bad Request", r#"{"error":{"message":"bad document"}}"#);
    let (_, body) = send(
        &app,
        input("/ocr", "application/json", DOCUMENT),
        StatusCode::BAD_REQUEST,
    )
    .await;
    assert_eq!(body["error"]["type"], "invalid_request_error");
    assert_eq!(body["error"]["code"], "400");
    assert!(body["error"]["param"].is_null());
    assert_eq!(recorded.hooks.calls().failures, 1);
    assert_eq!(recorded.hooks.calls().successes, 0);
    assert_eq!(
        capture_request(server).await.1["model"],
        "mistral-ocr-latest"
    );
}

struct Reject;

#[async_trait]
impl PreCall<UserAPIKeyAuth> for Reject {
    async fn pre_call(
        &self,
        input: PreCallInput<'_, UserAPIKeyAuth>,
    ) -> Result<PreCallOutput, PreCallError> {
        assert_eq!(input.route_type, RouteType::Ocr);
        assert!(!input.skip_guardrails);
        assert!(input.model.is_none());
        assert_eq!(input.data["document"]["type"], "document_url");
        Err(PreCallError {
            data: input.data,
            failure: PreCallFailure::Http {
                status: 403,
                detail: JsonValue::from("blocked"),
            },
        })
    }
}

#[tokio::test]
async fn rejected_before_dispatch() {
    let (server, recorded) = state("http://127.0.0.1:1");
    let app = mount(Pipeline {
        server,
        step: Arc::new(Reject),
    });
    let mut request = input("/ocr", "application/json", DOCUMENT);
    request.extensions_mut().insert(master_caller());
    request
        .extensions_mut()
        .insert(UserAPIKeyAuth::construct(AuthInput::Dict(BTreeMap::new())).unwrap());
    let response = app.oneshot(request).await.unwrap();
    assert_eq!(response.status(), StatusCode::FORBIDDEN);
    let calls = recorded.hooks.calls();
    assert_eq!(calls.failures, 1);
    assert!(calls.during.is_empty());
    assert_eq!(calls.successes, 0);
}

fn cached_upload(request: &mut Request<Body>) {
    request.extensions_mut().insert(vec![
        FormField {
            name: "model".to_owned(),
            value: FormValue::Text("scan".to_owned()),
        },
        FormField {
            name: "file".to_owned(),
            value: FormValue::File {
                filename: Some("a.pdf".to_owned()),
                content_type: Some("application/pdf".to_owned()),
                bytes: b"%PDF-1.4".to_vec(),
            },
        },
    ]);
    request.extensions_mut().insert(master_caller());
    request
        .extensions_mut()
        .insert(UserAPIKeyAuth::construct(AuthInput::Dict(BTreeMap::new())).unwrap());
}

#[rstest]
#[case::detect(
    "aws_textract/detect-document-text",
    Some("us-east-1"),
    Some("us-east-1"),
    false
)]
#[case::analyze(
    "aws_textract/analyze-document",
    Some("us-east-1"),
    Some("us-east-1"),
    false
)]
#[case::no_pin("aws_textract/detect-document-text", None, None, false)]
#[case::mistral("mistral/mistral-ocr-latest", Some("us-east-1"), None, false)]
#[case::deepseek("vertex_ai/deepseek", None, None, true)]
#[case::azure("azure_ai/mistral-ocr-latest", None, None, false)]
fn provider_options(
    #[case] model: &str,
    #[case] region: Option<&str>,
    #[case] expected_region: Option<&str>,
    #[case] generation: bool,
) {
    let data: Object = serde_json::from_str(
        r#"{"aws_region_name":"override","aws_sts_endpoint":"wrong","vertex_credentials":"wrong","max_tokens":20,"azure_ad_token":"wrong","tenant_id":"wrong","client_secret":"wrong","extra_body":{"flag":true},"max_response_bytes":512}"#,
    ).unwrap();
    let params = options(model, &data, region).unwrap();
    assert!(matches!(params.get("extra_body"), Some(Json::Object(_))));
    assert!(params.contains_key("max_response_bytes"));
    assert!(!params.contains_key("azure_ad_token"));
    assert!(!params.contains_key("tenant_id"));
    assert!(!params.contains_key("client_secret"));
    assert!(!params.contains_key("aws_sts_endpoint"));
    assert!(!params.contains_key("vertex_credentials"));
    assert_eq!(params.contains_key("max_tokens"), generation);
    assert_eq!(
        params.get("aws_region_name"),
        expected_region
            .map(|name| Json::Text(name.to_owned()))
            .as_ref()
    );
}

#[rstest]
#[case::document("/v1/ocr", "document_url")]
#[case::image("/ocr", "image_url")]
#[tokio::test]
async fn production_hooks(#[case] path: &str, #[case] field: &str) {
    let pages = r#"{"pages":[{"index":0,"markdown":"confidential"},{"index":1,"markdown":""},{"index":2,"markdown":"public"}]}"#;
    let answer = reply("200 OK", &[("content-type", "application/json")], pages);
    let server = serve(answer, Duration::ZERO).unwrap();
    let app = guarded(&format!("http://{}", server.address)).await;
    let mut data: JsonValue = serde_json::from_str(r#"{"model":"scan","document":{}}"#).unwrap();
    data["document"]["type"] = JsonValue::from(field);
    data["document"][field] = JsonValue::from("https://example.org/forbidden");
    let blocked = input(path, "application/json", &data.to_string());
    let (_, failure) = send(&app, blocked, StatusCode::BAD_REQUEST).await;
    assert!(
        failure["error"]["message"]
            .as_str()
            .unwrap()
            .contains("forbidden")
    );
    data["document"][field] = JsonValue::from("https://example.org/clean");
    let clean = input(path, "application/json", &data.to_string());
    let (_, body) = send(&app, clean, StatusCode::OK).await;
    let changed = body["pages"][0]["markdown"].as_str().unwrap();
    assert!(!changed.contains("confidential"));
    assert_eq!(body["pages"][1]["markdown"], "");
    assert_eq!(body["pages"][2]["markdown"], "public");
    assert_eq!(
        capture_request(server).await.1["document"][field],
        "https://example.org/clean"
    );
}

async fn guarded(base: &str) -> Arc<ServerState> {
    let yaml = format!(
        "general_settings: {{master_key: sk-master}}
model_list:
  - model_name: scan
    litellm_params: {{model: mistral/mistral-ocr-latest, api_base: '{base}/v1', api_key: deployed}}
guardrails:
  - guardrail_name: source-check
    litellm_params:
      guardrail: litellm_content_filter
      mode: pre_call
      default_on: true
      blocked_words: [{{keyword: forbidden, action: BLOCK}}]
  - guardrail_name: page-check
    litellm_params:
      guardrail: litellm_content_filter
      mode: post_call
      default_on: true
      blocked_words: [{{keyword: confidential, action: MASK}}]
"
    );
    let config = ConfigLoader {
        lookup: BTreeMap::new(),
    }
    .load(&yaml)
    .unwrap();
    let app = started_state(&config).await;
    start_from_config(
        &app.shared.guardrails.runtime,
        &config.sections.guardrail_params,
    )
    .await
    .unwrap();
    start(&app).await.unwrap();
    app
}

#[tokio::test]
async fn invalid_timeout_stops_dispatch() {
    let (app, recorded) = state("http://127.0.0.1:1");
    let mut data: JsonValue = serde_json::from_str(DOCUMENT).unwrap();
    data["timeout"] = JsonValue::from(-1_i32);
    let request = input("/ocr", "application/json", &data.to_string());
    let (_, body) = send(&app, request, StatusCode::BAD_REQUEST).await;
    assert_eq!(body["error"]["code"], "400");
    assert_eq!(recorded.hooks.calls().failures, 1);
}

#[tokio::test]
async fn forwards_body_and_headers() {
    let (app, _recorded, server) = provider("200 OK", OK);
    let mut data: JsonValue = serde_json::from_str(DOCUMENT).unwrap();
    data["extra_body"] = serde_json::from_str(r#"{"pages":[2],"provider_flag":"custom"}"#).unwrap();
    data["extra_headers"] = serde_json::from_str(r#"{"x-ocr-test":"forwarded"}"#).unwrap();
    let request = input("/v1/ocr", "application/json", &data.to_string());
    let (_, body) = send(&app, request, StatusCode::OK).await;
    assert_eq!(body["object"], "ocr");
    let (headers, sent) = capture_request(server).await;
    assert!(headers.contains("x-ocr-test: forwarded"));
    assert_eq!(sent["pages"], JsonValue::from([2_u32]));
    assert_eq!(sent["provider_flag"], "custom");
    assert!(sent.get("extra_body").is_none());
    assert!(sent.get("extra_headers").is_none());
}

#[rstest]
#[case::at_limit(OK.len(), StatusCode::OK)]
#[case::over_limit(OK.len().saturating_sub(1), StatusCode::INTERNAL_SERVER_ERROR)]
#[tokio::test]
async fn response_byte_limit(#[case] limit: usize, #[case] expected: StatusCode) {
    let (app, recorded, server) = provider("200 OK", OK);
    let mut data: JsonValue = serde_json::from_str(DOCUMENT).unwrap();
    data["max_response_bytes"] = JsonValue::from(limit);
    let request = input("/v1/ocr", "application/json", &data.to_string());
    let (_, body) = send(&app, request, expected).await;
    if expected.is_success() {
        assert_eq!(body["pages"][0]["markdown"], "Answer");
        assert_eq!(recorded.hooks.calls().successes, 1);
    } else {
        assert_eq!(body["error"]["type"], "internal_server_error");
        assert_eq!(recorded.hooks.calls().failures, 1);
    }
    assert!(
        capture_request(server)
            .await
            .1
            .get("max_response_bytes")
            .is_none()
    );
}

#[rstest]
#[case::zero_limit("max_response_bytes", "0")]
#[case::oversize_limit("max_response_bytes", "67108865")]
#[case::null_limit("max_response_bytes", "null")]
#[case::invalid_limit_type("max_response_bytes", r#""small""#)]
#[case::invalid_headers("extra_headers", r#"["bad"]"#)]
#[case::invalid_header_value("extra_headers", r#"{"x-test":true}"#)]
#[case::invalid_body("extra_body", "true")]
#[tokio::test]
async fn rejects_invalid_options(#[case] name: &str, #[case] value: &str) {
    let (app, recorded) = state("http://127.0.0.1:1");
    let mut data: JsonValue = serde_json::from_str(DOCUMENT).unwrap();
    data[name] = serde_json::from_str(value).unwrap();
    let request = input("/v1/ocr", "application/json", &data.to_string());
    let (_, body) = send(&app, request, StatusCode::BAD_REQUEST).await;
    assert_eq!(body["error"]["type"], "invalid_request_error");
    assert!(body["error"]["message"].as_str().unwrap().contains(name));
    assert_eq!(recorded.hooks.calls().failures, 1);
}

#[rstest]
#[case::absent("{}", None)]
#[case::null(r#"{"extra_headers":null}"#, None)]
#[case::empty(r#"{"extra_headers":{}}"#, Some(OcrInputSource::Request))]
#[case::present(r#"{"extra_headers":{"x-test":"ok"}}"#, Some(OcrInputSource::Request))]
fn extra_header_source(#[case] wire: &str, #[case] expected: Option<OcrInputSource>) {
    let data: Object = serde_json::from_str(wire).unwrap();
    let connection = connection_inputs(None, &data).unwrap();
    assert_eq!(
        connection.input_sources.get("extra_headers").copied(),
        expected
    );
}

#[tokio::test]
async fn missing_document_is_bad_input() {
    let (app, recorded) = state("http://127.0.0.1:1");
    let request = input("/v1/ocr", "application/json", r#"{"model":"scan"}"#);
    let (_, body) = send(&app, request, StatusCode::BAD_REQUEST).await;
    assert_eq!(body["error"]["type"], "invalid_request_error");
    assert_eq!(body["error"]["code"], "400");
    assert!(
        body["error"]["message"]
            .as_str()
            .unwrap()
            .contains("document")
    );
    assert_eq!(recorded.hooks.calls().failures, 1);
}

// one mistral OCR deployment whose router retries once without waiting
fn retrying(base: &str) -> Arc<ServerState> {
    let yaml = format!(
        "general_settings: {{master_key: sk-master}}\nmodel_list:\n  - model_name: scan\n    litellm_params: {{model: mistral/mistral-ocr-latest, api_key: deployed, api_base: '{base}/v1'}}\nrouter_settings: {{num_retries: 1, retry_after: 0}}\n"
    );
    let config = ConfigLoader {
        lookup: BTreeMap::new(),
    }
    .load(&yaml)
    .unwrap();
    let (executor, shared) = executor_and_shared(&config, BTreeMap::new(), None);
    let server = ServerState::new(&config, Arc::new(executor), Arc::new(shared));
    let construction = RouterConstruction::default();
    let handle = &server.shared.router;
    assert!(
        handle
            .install_from_config(&config, false, construction)
            .unwrap()
    );
    Arc::new(server)
}

fn failing_then_ok() -> Serving<Vec<Sent>> {
    let headers = [("content-type", "application/json")];
    serve_each(vec![
        reply("500 Internal Server Error", &headers, r#"{"error":"down"}"#),
        reply("200 OK", &headers, OK),
    ])
    .unwrap()
}

#[tokio::test]
async fn router_retries_an_upstream_500_and_counts_the_retry() {
    let serving = failing_then_ok();
    let app = retrying(&format!("http://{}", serving.address));
    let request = input("/v1/ocr", "application/json", DOCUMENT);
    let (headers, body) = send(&app, request, StatusCode::OK).await;
    assert_eq!(headers["x-litellm-attempted-retries"], "1");
    assert_eq!(body["pages"][0]["markdown"], "Answer");
    assert_eq!(serving.finish().unwrap().len(), 2);
}

#[tokio::test]
async fn router_multipart_retry_sends_the_same_file_bytes_both_times() {
    let serving = failing_then_ok();
    let app = retrying(&format!("http://{}", serving.address));
    let form = concat!(
        "--report\r\nContent-Disposition: form-data; name=\"model\"\r\n\r\nscan\r\n",
        "--report\r\nContent-Disposition: form-data; name=\"file\"; filename=\"a.pdf\"\r\nContent-Type: application/pdf\r\n\r\n%PDF-1.4\r\n--report--\r\n"
    );
    let request = input("/v1/ocr", MULTIPART, form);
    send(&app, request, StatusCode::OK).await;
    let sent = serving.finish().unwrap();
    assert_eq!(sent.len(), 2);
    let [first, second] = sent.as_slice() else {
        panic!("two attempts, got {}", sent.len());
    };
    assert_eq!(first.body, second.body);
    let body: JsonValue = serde_json::from_str(&first.body).unwrap();
    assert_eq!(
        body["document"]["document_url"],
        "data:application/pdf;base64,JVBERi0xLjQ="
    );
}

#[tokio::test]
async fn router_answers_not_found_for_a_model_no_deployment_names() {
    let serving = serve(reply("200 OK", &[], OK), Duration::ZERO).unwrap();
    let app = retrying(&format!("http://{}", serving.address));
    let data = DOCUMENT.replace("scan", "nobody");
    let request = input("/v1/ocr", "application/json", &data);
    let (_, body) = send(&app, request, StatusCode::BAD_REQUEST).await;
    assert!(body["error"]["message"].as_str().unwrap().contains("/ocr"));
    assert!(serving.finish().is_err());
}
