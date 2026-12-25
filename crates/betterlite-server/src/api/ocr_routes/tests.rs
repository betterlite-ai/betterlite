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
use betterlite_config::sections::settings::JsonValue;
use betterlite_core::routes::CallType;
use betterlite_core::routes::hook_call_type::HookCallType;
use betterlite_guardrails::guardrail_startup::from_config::start_from_config;
use betterlite_http_fixture::reply::reply;
use betterlite_http_fixture::server::{Serving, serve};
use betterlite_ocr::json::{Json, Object as Options};
use betterlite_ocr::ocr_input::{LiteLLMOcrRequest, OcrDocumentInput};
use betterlite_openai::openai_base_config::Object;
use betterlite_server_base::auth_context::testing::master_caller;
use rstest::rstest;
use serde_json::json;
use tokio::task::JoinSet;
use tower::ServiceExt as _;

use super::dispatch::options;
use super::{Pipeline, mount};
use crate::api::ocr_request::{FormField, FormValue};
use crate::app::callbacks::start;
use crate::app::inference::pre_call::pre_call_step;
use crate::app::tests::started_state;
use crate::pre_call::failure::{PreCallError, PreCallFailure};
use crate::pre_call::route_type::RouteType;
use crate::pre_call::step_port::{PreCall, PreCallInput, PreCallOutput};
use crate::proxy_logging::testing::{TestProxyLogging, proxy_logging};
use crate::routes::tests::{executor_and_shared, router};
use crate::state::ServerState;

const OK: &str =
    r#"{"pages":[{"index":0,"markdown":"Answer"}],"usage_info":{"pages_processed":1}}"#;
const DOCUMENT: &str = r#"{"model":"scan","document":{"type":"document_url","document_url":"https://example.org/a.pdf"},"pages":[0],"include_image_base64":false,"api_key":"wrong","api_base":"https://wrong.invalid"}"#;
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
    let (executor, mut shared) = executor_and_shared(&config);
    let recorded = proxy_logging().unwrap();
    shared.proxy_logging = Arc::clone(&recorded.logging);
    let server = ServerState::new(&config, Arc::new(executor), Arc::new(shared));
    (Arc::new(server), recorded)
}

fn provider(status: &str, body: &str) -> (Arc<ServerState>, TestProxyLogging, Serving) {
    let answer = reply(status, &[("content-type", "application/json")], body);
    let server = serve(answer, Duration::ZERO).unwrap();
    let (app, recorded) = state(&format!("http://{}", server.address));
    (app, recorded, server)
}

async fn captured(server: Serving) -> JsonValue {
    let mut tasks = JoinSet::new();
    tasks.spawn_blocking(move || server.finish());
    let sent = tasks.join_next().await.unwrap().unwrap().unwrap();
    assert!(sent.line.starts_with("POST /v1/ocr "));
    assert!(
        sent.head
            .to_ascii_lowercase()
            .contains("authorization: bearer deployed")
    );
    serde_json::from_str(&sent.body).unwrap()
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
    let bytes = to_bytes(stream, 65_536).await.unwrap();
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
    assert_eq!(body["pages"][0]["markdown"], "Answer");
    assert_eq!(headers["content-type"], "application/json");
    assert_eq!(headers["x-litellm-call-id"], "scan-id");
    let calls = recorded.hooks.calls();
    assert_eq!(calls.during, vec![HookCallType::Known(CallType::Aocr)]);
    assert_eq!(calls.successes, 1);
    assert_eq!(calls.headers, 1);
    assert_eq!(calls.failures, 0);
    let sent = captured(server).await;
    assert_eq!(sent["model"], "mistral-ocr-latest");
    assert_eq!(sent["pages"], json!([0]));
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
    recorded
        .hooks
        .set_success(Ok(json!({"pages":[{"markdown":"masked"}]})));
    let mut data: JsonValue = serde_json::from_str(DOCUMENT).unwrap();
    data["req_format"] = json!(format);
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
        assert_eq!(body["pages"][0]["markdown"], "masked");
    }
    assert!(captured(server).await.get("req_format").is_none());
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
        let response = mount(Pipeline {
            step: pre_call_step(&app),
            server: app,
        })
        .oneshot(request)
        .await
        .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
    } else {
        let (_, body) = send(&app, request, StatusCode::OK).await;
        assert_eq!(body["object"], "ocr");
    }
    assert_eq!(
        captured(server).await["document"]["document_url"],
        "data:application/pdf;base64,JVBERi0xLjQ="
    );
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
    assert_eq!(captured(server).await["model"], "mistral-ocr-latest");
}

struct Reject;

#[async_trait]
impl PreCall<UserAPIKeyAuth> for Reject {
    async fn pre_call(
        &self,
        call: PreCallInput<'_, UserAPIKeyAuth>,
    ) -> Result<PreCallOutput, PreCallError> {
        assert_eq!(call.route_type, RouteType::Ocr);
        assert!(!call.skip_guardrails);
        assert!(call.model.is_none());
        assert_eq!(call.data["document"]["type"], "document_url");
        Err(PreCallError {
            data: call.data,
            failure: PreCallFailure::Http {
                status: 403,
                detail: json!("blocked"),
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
fn provider_options(
    #[case] model: &str,
    #[case] region: Option<&str>,
    #[case] expected_region: Option<&str>,
    #[case] generation: bool,
) {
    let file = OcrDocumentInput::Bytes {
        bytes: b"hello".to_vec(),
        file_name: None,
        mime_type: None,
    };
    let mut request = LiteLLMOcrRequest::new(model, file, None, Options::new()).unwrap();
    let data: Object = serde_json::from_str(
        r#"{"aws_region_name":"override","aws_sts_endpoint":"wrong","vertex_credentials":"wrong","max_tokens":20}"#,
    ).unwrap();
    options(&mut request, &data, region).unwrap();
    let params = request.optional_params;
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
    let mut data = json!({
        "model":"scan",
        "document":{"type":field,(field):"https://example.org/forbidden"}
    });
    let blocked = input(path, "application/json", &data.to_string());
    let (_, failure) = send(&app, blocked, StatusCode::BAD_REQUEST).await;
    assert!(
        failure["error"]["message"]
            .as_str()
            .unwrap()
            .contains("forbidden")
    );
    data["document"][field] = json!("https://example.org/clean");
    let clean = input(path, "application/json", &data.to_string());
    let (_, body) = send(&app, clean, StatusCode::OK).await;
    let changed = body["pages"][0]["markdown"].as_str().unwrap();
    assert!(!changed.contains("confidential"));
    assert_eq!(body["pages"][1]["markdown"], "");
    assert_eq!(body["pages"][2]["markdown"], "public");
    assert_eq!(
        captured(server).await["document"][field],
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
    data["timeout"] = json!(-1);
    let request = input("/ocr", "application/json", &data.to_string());
    let (_, body) = send(&app, request, StatusCode::BAD_REQUEST).await;
    assert_eq!(body["error"]["code"], "400");
    assert_eq!(recorded.hooks.calls().failures, 1);
}
