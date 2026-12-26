#![cfg(test)]

use std::fs;
use std::io;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use axum::Router;
use axum::body::{Body, Bytes, to_bytes};
use axum::http::{Method, Request, StatusCode, header};
use axum::response::Response;
use betterlite_auth::resolved_key::auth::UserAPIKeyAuth;
use betterlite_auth::resolved_key::auth::readers::team_id;
use betterlite_auth::session_auth::with_team_id;
use betterlite_config::sections::settings::JsonValue;
use betterlite_core::dispatch::llm_passthrough::ports::BlockedModels;
use betterlite_http_fixture::reply::reply;
use betterlite_http_fixture::request::Request as Captured;
use betterlite_http_fixture::server::serve;
use betterlite_openai::evals::types::Run;
use betterlite_openai::openai_base_config::Object;
use betterlite_redact::secret::{MINIMUM_CUSTOM_KEY_LENGTH, Redactor};
use betterlite_server_base::auth_context::testing::master_caller;
use futures_util::stream;
use rstest::rstest;
use tokio::sync::OnceCell;
use tokio::task::JoinSet;
use tower::ServiceExt as _;

use super::{RunLifecycleState, decode_run_body, routes};
use crate::api::anthropic_messages_routes::key::MessagesKey;
use crate::api::eval_call_route::{EvalCallRoute, EvalDeployments};
use crate::app::inference::route_pre_call::tests::standalone::Admission;
use crate::pre_call::failure::{PreCallError, PreCallFailure};
use crate::pre_call::step_port::{PreCall, PreCallInput, PreCallOutput};
use crate::pre_call_step::{PreCallSettings, PreCallStep};
use crate::routes::tests::{empty_config, state_for};

const PATH: &str = "/v1/evals/e/runs/r";
const OTHER: &str = r#"{"eval_id":"wrong","run_id":"wrong","model":"body","tag":42}"#;

#[rstest]
fn replays_the_eval_run_body_corpus(#[files("fuzz/corpus/eval_run_body/*")] path: PathBuf) {
    let bytes = fs::read(path).unwrap();
    assert_eq!(
        decode_run_body(&bytes).ok(),
        serde_json::from_slice::<Object>(&bytes).ok()
    );
}

#[derive(Debug)]
struct Snapshot {
    data: Object,
    model: Option<String>,
    operation: &'static str,
}

#[derive(Default)]
struct Recorder(OnceCell<Snapshot>);

#[async_trait]
impl PreCall<UserAPIKeyAuth> for Recorder {
    async fn pre_call(
        &self,
        input: PreCallInput<'_, UserAPIKeyAuth>,
    ) -> Result<PreCallOutput, PreCallError> {
        assert_eq!(input.request.uri.path(), PATH);
        assert_eq!(team_id(input.key), Some("lab"));
        assert_eq!(input.version, Some(env!("CARGO_PKG_VERSION")));
        assert!(!input.skip_guardrails);
        self.0
            .set(Snapshot {
                data: input.data.clone(),
                model: input.model.map(str::to_owned),
                operation: <&str>::from(input.route_type),
            })
            .unwrap();
        Err(PreCallError {
            data: input.data,
            failure: PreCallFailure::Http {
                status: 409,
                detail: JsonValue::from("stopped by policy"),
            },
        })
    }
}

struct Policy;

impl BlockedModels for Policy {
    fn all_blocked(&self, model: &str, team_id: Option<&str>) -> bool {
        assert_eq!(team_id, Some("lab"));
        model == "blocked"
    }
}

struct Accounts(String);

impl EvalDeployments for Accounts {
    fn credentials_for_id(&self, model_id: &str) -> Option<Object> {
        assert_eq!(model_id, "resolved");
        let mut credentials = Object::new();
        credentials.insert("api_base".to_owned(), JsonValue::from(self.0.clone()));
        credentials.insert("api_key".to_owned(), JsonValue::from("sk-run"));
        Some(credentials)
    }

    fn group_params(&self, _model_group: &str) -> Option<Object> {
        None
    }
}

fn app(
    step: Arc<dyn PreCall<UserAPIKeyAuth>>,
    deployments: Option<Arc<dyn EvalDeployments>>,
) -> Router {
    let calls = EvalCallRoute::new(deployments, Arc::new(Policy), None);
    let server = state_for(&empty_config());
    routes(RunLifecycleState::new(&server, step, Arc::new(calls)))
}

fn admitted(deployments: Option<Arc<dyn EvalDeployments>>) -> Router {
    let mut settings = PreCallSettings::default();
    settings
        .pre_call
        .model_alias_map
        .insert("alias".to_owned(), "resolved".to_owned());
    settings
        .pre_call
        .model_alias_map
        .insert("azure/model-router".to_owned(), "resolved".to_owned());
    let redactor = Arc::new(Redactor::new(MINIMUM_CUSTOM_KEY_LENGTH).unwrap());
    let step = PreCallStep::<MessagesKey>::standalone(settings, redactor);
    app(Arc::new(Admission(Arc::new(step))), deployments)
}

fn request(method: Method, query: &str, header: &str, body: &'static str) -> Request<Body> {
    let mut caller = master_caller();
    let source = caller.principal.source_key.0.as_ref().unwrap();
    caller.principal.source_key.0 = Some(with_team_id(source, "lab"));
    Request::builder()
        .method(method)
        .uri(format!("{PATH}{query}"))
        .header("x-litellm-model", header)
        .header("x-litellm-call-id", "run-call")
        .extension(caller)
        .body(Body::from(body))
        .unwrap()
}

async fn error(response: Response, expected: StatusCode) -> JsonValue {
    assert_eq!(response.status(), expected);
    let bytes = to_bytes(response.into_body(), 8192).await.unwrap();
    let mut envelope: Object = serde_json::from_slice(&bytes).unwrap();
    envelope.remove("error").unwrap()
}

#[rstest]
#[case::read(Method::GET, "?model=query", "header", OTHER, Some("header"))]
#[case::query(Method::GET, "?model=first&model=a%2Bb", "", OTHER, Some("a+b"))]
#[case::ignore(Method::GET, "?model=", "", OTHER, None)]
#[case::cancel(Method::POST, "?model=query", "header", OTHER, Some("body"))]
#[case::delete(Method::DELETE, "?model=query", "header", OTHER, Some("body"))]
#[case::cancel_query(Method::POST, "?model=query", "header", "", Some("query"))]
#[case::delete_query(
    Method::DELETE,
    "?model=query",
    "header",
    r#"{"model":""}"#,
    Some("query")
)]
#[case::cancel_header(Method::POST, "?model=", "header", r#"{"model":null}"#, Some("header"))]
#[case::delete_header(Method::DELETE, "", "header", "", Some("header"))]
#[case::empty(Method::POST, "?model=", "", "{}", None)]
#[case::preserved(Method::DELETE, "", "", r#"{"model":""}"#, Some(""))]
#[tokio::test]
async fn model_precedence(
    #[case] method: Method,
    #[case] query: &str,
    #[case] header: &str,
    #[case] body: &'static str,
    #[case] expected: Option<&str>,
) {
    let recorder = Arc::new(Recorder::default());
    let router = app(Arc::<Recorder>::clone(&recorder), None);
    let response = router
        .oneshot(request(method.clone(), query, header, body))
        .await
        .unwrap();
    let denial = error(response, StatusCode::CONFLICT).await;
    assert_eq!(denial.get("message").unwrap(), "stopped by policy");
    let seen = recorder.0.get().unwrap();
    assert_eq!(seen.model.as_deref(), expected);
    assert_eq!(
        seen.data.get("model").cloned(),
        expected.map(JsonValue::from)
    );
    assert_eq!(seen.data.get("eval_id").unwrap(), "e");
    assert_eq!(seen.data.get("run_id").unwrap(), "r");
    assert_eq!(seen.data.get("custom_llm_provider").unwrap(), "openai");
    let tag = (method != Method::GET && body == OTHER).then_some(JsonValue::from(42_i32));
    assert_eq!(seen.data.get("tag").cloned(), tag);
    let operation = match method {
        Method::GET => "aget_run",
        Method::POST => "acancel_run",
        _ => "adelete_run",
    };
    assert_eq!(seen.operation, operation);
}

#[rstest]
#[case::get(
    Method::GET,
    r#"{"custom_llm_provider":null}"#,
    JsonValue::from("azure")
)]
#[case::query(Method::DELETE, "", JsonValue::from("azure"))]
#[case::explicit(
    Method::POST,
    r#"{"custom_llm_provider":"other"}"#,
    JsonValue::from("other")
)]
#[case::null(Method::DELETE, r#"{"custom_llm_provider":null}"#, JsonValue::Null)]
#[tokio::test]
async fn provider_selection(
    #[case] method: Method,
    #[case] body: &'static str,
    #[case] expected: JsonValue,
) {
    let recorder = Arc::new(Recorder::default());
    let router = app(Arc::<Recorder>::clone(&recorder), None);
    let incoming = request(method, "?custom_llm_provider=azure", "", body);
    assert_eq!(
        router.oneshot(incoming).await.unwrap().status(),
        StatusCode::CONFLICT
    );
    let seen = recorder.0.get().unwrap();
    assert_eq!(seen.data.get("custom_llm_provider"), Some(&expected));
    assert_eq!(seen.model, None);
}

#[rstest]
#[case::invalid(Method::POST, "{", "valid JSON")]
#[case::trailing(Method::DELETE, "{}x", "valid JSON")]
#[case::array(Method::POST, "[]", "object")]
#[case::null(Method::DELETE, "null", "object")]
#[case::number(Method::POST, "0", "object")]
#[tokio::test]
async fn rejects_bad_body(
    #[case] method: Method,
    #[case] body: &'static str,
    #[case] detail: &str,
) {
    let recorder = Arc::new(Recorder::default());
    let router = app(Arc::<Recorder>::clone(&recorder), None);
    let response = router.oneshot(request(method, "", "", body)).await.unwrap();
    let failure = error(response, StatusCode::BAD_REQUEST).await;
    assert_eq!(failure.get("type").unwrap(), "invalid_request_error");
    assert_eq!(failure.get("code").unwrap(), "400");
    assert_eq!(failure.get("param").unwrap(), "request_body");
    assert!(
        failure
            .get("message")
            .unwrap()
            .as_str()
            .unwrap()
            .contains(detail)
    );
    assert!(recorder.0.get().is_none());
}

#[rstest]
#[case::get(Method::GET, StatusCode::CONFLICT)]
#[case::cancel(Method::POST, StatusCode::BAD_REQUEST)]
#[tokio::test]
async fn unreadable_stream(#[case] method: Method, #[case] expected: StatusCode) {
    let mut incoming = request(method, "", "", "");
    *incoming.body_mut() = Body::from_stream(stream::once(async {
        Err::<Bytes, _>(io::Error::other("broken"))
    }));
    let response = app(Arc::new(Recorder::default()), None)
        .oneshot(incoming)
        .await
        .unwrap();
    assert_eq!(response.status(), expected);
}

#[tokio::test]
async fn reserved_destination() {
    let recorder = Arc::new(Recorder::default());
    let router = app(Arc::<Recorder>::clone(&recorder), None);
    let incoming = request(
        Method::DELETE,
        "",
        "",
        r#"{"api_base":"https://untrusted.invalid"}"#,
    );
    let response = router.oneshot(incoming).await.unwrap();
    assert_eq!(response.status(), StatusCode::BAD_REQUEST);
    assert!(recorder.0.get().is_none());
}

#[rstest]
#[case::read(Method::GET, "/evals/{eval_id}/runs/{run_id}")]
#[case::cancel(Method::POST, "/evals/{eval_id}/runs/{run_id}/cancel")]
#[case::delete(Method::DELETE, "/evals/{eval_id}/runs/{run_id}")]
#[tokio::test]
async fn no_router(#[case] method: Method, #[case] endpoint: &str) {
    let incoming = request(method, "", "absent", "");
    let response = admitted(None).oneshot(incoming).await.unwrap();
    assert_eq!(
        response.headers().get("x-litellm-call-id").unwrap(),
        "run-call"
    );
    let failure = error(response, StatusCode::BAD_REQUEST).await;
    let message = failure.get("message").unwrap();
    assert_eq!(
        failure.pointer("/provider_specific_fields/error").unwrap(),
        message
    );
    assert!(message.as_str().unwrap().starts_with(&format!(
        "{endpoint}: Invalid model name passed in model=absent."
    )));
}

#[rstest]
#[case::blocked("blocked", "", StatusCode::FORBIDDEN, JsonValue::Null)]
#[case::provider(
    "alias",
    r#"{"custom_llm_provider":false}"#,
    StatusCode::BAD_REQUEST,
    JsonValue::from("custom_llm_provider")
)]
#[case::bad_model(
    "alias",
    r#"{"model":9}"#,
    StatusCode::BAD_REQUEST,
    JsonValue::from("model")
)]
#[tokio::test]
async fn rejects_bad_call(
    #[case] model: &str,
    #[case] body: &'static str,
    #[case] status: StatusCode,
    #[case] param: JsonValue,
) {
    let router = admitted(Some(Arc::new(Accounts(String::new()))));
    let response = router
        .oneshot(request(Method::POST, "", model, body))
        .await
        .unwrap();
    let failure = error(response, status).await;
    assert_eq!(failure.get("code").unwrap(), status.as_str());
    assert_eq!(failure.get("param").unwrap(), &param);
}

#[rstest]
#[case::cancel_negative(Method::POST, r#"{"timeout":-1}"#)]
#[case::delete_negative(Method::DELETE, r#"{"timeout":-1}"#)]
#[case::cancel_overflow(Method::POST, r#"{"timeout":1e20}"#)]
#[case::delete_overflow(Method::DELETE, r#"{"timeout":1e20}"#)]
#[tokio::test]
async fn invalid_timeout(#[case] method: Method, #[case] body: &'static str) {
    let router = admitted(Some(Arc::new(Accounts(String::new()))));
    let incoming = request(method, "", "alias", body);
    let response = router.oneshot(incoming).await.unwrap();
    let failure = error(response, StatusCode::BAD_REQUEST).await;
    assert_eq!(failure.get("type").unwrap(), "invalid_request_error");
    assert_eq!(failure.get("param").unwrap(), "timeout");
    assert_eq!(failure.get("code").unwrap(), "400");
}

async fn exchange(method: Method, query: &str, status: &str, answer: &str) -> (Response, Captured) {
    let headers = [
        ("content-type", "application/json"),
        ("x-request-id", "upstream"),
    ];
    let mock = serve(reply(status, &headers, answer), Duration::ZERO).unwrap();
    let accounts = Accounts(format!("http://{}", mock.address));
    let router = admitted(Some(Arc::new(accounts)));
    let incoming = request(
        method,
        query,
        "",
        r#"{"extra_headers":{"x-trace":"yes"},"custom_llm_provider":null}"#,
    );
    let response = router.oneshot(incoming).await.unwrap();
    let mut tasks = JoinSet::new();
    tasks.spawn_blocking(move || mock.finish());
    let captured = tasks.join_next().await.unwrap().unwrap().unwrap();
    assert!(
        captured
            .head
            .to_ascii_lowercase()
            .contains("authorization: bearer sk-run")
    );
    assert_eq!(
        response.headers().get("x-litellm-call-id").unwrap(),
        "run-call"
    );
    (response, captured)
}

#[rstest]
#[case::get(Method::GET, "GET /v1/evals/e/runs/r HTTP/1.1",
    r#"{"id":"r","status":"queued","created_at":10,"eval_id":"e","data_source":{},"other":true}"#,
    r#"{"id":"r","object":"eval.run","created_at":10,"status":"queued","data_source":{},"eval_id":"e","name":null,"started_at":null,"completed_at":null,"model":"alias","per_model_usage":null,"per_testing_criteria_results":null,"report_url":null,"result_counts":null,"shared_with_openai":null,"metadata":null,"error":null}"#)]
#[case::cancel(
    Method::POST,
    "POST /v1/evals/e/runs/r/cancel HTTP/1.1",
    r#"{"id":"r","status":"cancelled","other":true}"#,
    r#"{"id":"r","object":"eval.run","status":"cancelled"}"#
)]
#[case::delete(
    Method::DELETE,
    "DELETE /v1/evals/e/runs/r HTTP/1.1",
    r#"{"run_id":"r","other":true}"#,
    r#"{"run_id":"r","object":"eval.run.deleted","deleted":true}"#
)]
#[tokio::test]
async fn typed_replies(
    #[case] method: Method,
    #[case] line: &str,
    #[case] answer: &str,
    #[case] expected: &str,
) {
    let (response, sent) = exchange(method.clone(), "?model=alias", "200 OK", answer).await;
    assert_eq!(sent.line, line);
    assert_eq!(sent.body, if method == Method::POST { "{}" } else { "" });
    assert_eq!(
        sent.head.to_ascii_lowercase().contains("x-trace: yes"),
        method != Method::GET
    );
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(
        response.headers().get("x-litellm-version").unwrap(),
        env!("CARGO_PKG_VERSION")
    );
    assert_eq!(
        to_bytes(response.into_body(), 2048).await.unwrap(),
        expected
    );
}

#[rstest]
#[case::alias("?model=alias", "alias")]
#[case::model_router("?model=azure/model-router", "provider-model")]
#[tokio::test]
async fn returned_model(#[case] query: &str, #[case] expected: &str) {
    let answer = r#"{"id":"r","status":"queued","created_at":10,"eval_id":"e","data_source":{},"model":"provider-model"}"#;
    let (response, _sent) = exchange(Method::GET, query, "200 OK", answer).await;
    assert_eq!(response.status(), StatusCode::OK);
    let bytes = to_bytes(response.into_body(), 2048).await.unwrap();
    let run: Run = serde_json::from_slice(&bytes).unwrap();
    assert_eq!(run.model.as_deref(), Some(expected));
}

#[tokio::test]
async fn provider_failure() {
    let (response, _sent) = exchange(
        Method::DELETE,
        "?model=alias",
        "404 Not Found",
        r#"{"error":{"message":"missing"}}"#,
    )
    .await;
    assert_eq!(
        response.headers().get("llm_provider-x-request-id").unwrap(),
        "upstream"
    );
    let failure = error(response, StatusCode::NOT_FOUND).await;
    assert_eq!(failure.get("type").unwrap(), "invalid_request_error");
    assert_eq!(failure.get("code").unwrap(), "404");
    assert_eq!(failure.get("param").unwrap(), &JsonValue::Null);
}

#[rstest]
#[case::invalid_request(
    r#"{"error":{"code":null,"message":"Run missing","param":null,"type":"invalid_request_error"}}"#,
    StatusCode::BAD_REQUEST,
    "invalid_request_error"
)]
#[case::other_error(
    r#"{"error":{"type":"internal_server_error"}}"#,
    StatusCode::INTERNAL_SERVER_ERROR,
    "internal_server_error"
)]
#[case::missing_type(
    r#"{"error":{"message":"missing"}}"#,
    StatusCode::INTERNAL_SERVER_ERROR,
    "internal_server_error"
)]
#[case::invalid_key(
    r#"{"error":{"message":"Incorrect API key provided: sk-private","type":"invalid_request_error","param":null,"code":"invalid_api_key"}}"#,
    StatusCode::INTERNAL_SERVER_ERROR,
    "internal_server_error"
)]
#[case::rate_before_context(
    r#"{"error":{"message":"Rate limit and exceed context limit","type":"invalid_request_error","code":"model_not_found"}}"#,
    StatusCode::TOO_MANY_REQUESTS,
    "throttling_error"
)]
#[case::context_before_model(
    r#"{"error":{"message":"Input tokens exceed the configured limit","type":"invalid_request_error","code":"model_not_found"}}"#,
    StatusCode::BAD_REQUEST,
    "invalid_request_error"
)]
#[case::model_before_timeout(
    r#"{"error":{"message":"A timeout occurred","type":"invalid_request_error","code":"model_not_found"}}"#,
    StatusCode::NOT_FOUND,
    "invalid_request_error"
)]
#[case::timeout_before_policy(
    r#"{"error":{"message":"A timeout occurred","type":"invalid_request_error","code":"content_policy_violation"}}"#,
    StatusCode::REQUEST_TIMEOUT,
    "invalid_request_error"
)]
#[case::policy_before_key(
    r#"{"error":{"message":"Incorrect API key provided","type":"invalid_request_error","code":"content_policy_violation"}}"#,
    StatusCode::BAD_REQUEST,
    "invalid_request_error"
)]
#[case::encrypted_before_key(
    r#"{"error":{"message":"Incorrect API key provided","type":"invalid_request_error","code":"invalid_encrypted_content"}}"#,
    StatusCode::BAD_REQUEST,
    "invalid_request_error"
)]
#[case::rate_without_type(
    r#"{"error":{"message":"Rate limit exceeded"}}"#,
    StatusCode::TOO_MANY_REQUESTS,
    "throttling_error"
)]
#[case::escaped_message(
    r#"{"error":{"message":"Incorrect API\u0020key provided","type":"invalid_request_error"}}"#,
    StatusCode::INTERNAL_SERVER_ERROR,
    "internal_server_error"
)]
#[case::flat_reply(
    r#"{"message":"A timeout occurred"}"#,
    StatusCode::REQUEST_TIMEOUT,
    "invalid_request_error"
)]
#[case::request_timed_out(
    r#"{"error":{"message":"Request timed out","type":"server_error"}}"#,
    StatusCode::REQUEST_TIMEOUT,
    "invalid_request_error"
)]
#[case::timeout_before_rate_limit(
    r#"{"error":{"message":"Request Timeout Error: sk-private","type":"rate_limit_error"}}"#,
    StatusCode::REQUEST_TIMEOUT,
    "invalid_request_error"
)]
#[case::generation_timeout(
    r#"{"error":{"message":"Timed out generating response","type":"invalid_request_error"}}"#,
    StatusCode::REQUEST_TIMEOUT,
    "invalid_request_error"
)]
#[case::read_timeout(
    r#"{"error":{"message":"The read operation timed out","type":"server_error"}}"#,
    StatusCode::REQUEST_TIMEOUT,
    "invalid_request_error"
)]
#[tokio::test]
async fn get_error_body(#[case] answer: &str, #[case] status: StatusCode, #[case] kind: &str) {
    let (response, _sent) = exchange(Method::GET, "?model=alias", "404 Not Found", answer).await;
    let failure = error(response, status).await;
    assert_eq!(failure.get("type").unwrap(), kind);
    assert_eq!(failure.get("code").unwrap(), status.as_str());
    assert_eq!(failure.get("param").unwrap(), &JsonValue::Null);
    let message = failure.get("message").unwrap().as_str().unwrap();
    assert!(message.contains("Invalid eval run reply"));
    assert!(!message.contains("sk-private"));
}

#[tokio::test]
async fn get_valid_run_on_404() {
    let answer = r#"{"id":"r","status":"failed","created_at":10,"eval_id":"e","data_source":{},"error":{"type":"invalid_request_error"}}"#;
    let (response, _sent) = exchange(Method::GET, "?model=alias", "404 Not Found", answer).await;
    assert_eq!(response.status(), StatusCode::OK);
    let bytes = to_bytes(response.into_body(), 2048).await.unwrap();
    let run: Run = serde_json::from_slice(&bytes).unwrap();
    assert_eq!(
        run.error.unwrap().get("type").unwrap(),
        "invalid_request_error"
    );
}

#[rstest]
#[case::at_limit("{}", StatusCode::CONFLICT)]
#[case::over_limit("{} ", StatusCode::PAYLOAD_TOO_LARGE)]
#[tokio::test]
async fn body_limit(#[case] raw: &'static str, #[case] expected: StatusCode) {
    let mut config = empty_config();
    config.sections.request_size_limit.max_request_size_mb = Some(0.000_002_f64);
    let mut incoming = request(Method::DELETE, "", "", raw);
    incoming.extensions_mut().insert(state_for(&config));
    let recorder = Arc::new(Recorder::default());
    let router = app(Arc::<Recorder>::clone(&recorder), None);
    let response = router.oneshot(incoming).await.unwrap();
    assert_eq!(response.status(), expected);
    assert_eq!(recorder.0.get().is_some(), expected == StatusCode::CONFLICT);
}

#[tokio::test]
async fn missing_key() {
    let incoming = Request::get(PATH).body(Body::empty()).unwrap();
    let response = admitted(None).oneshot(incoming).await.unwrap();
    assert_eq!(response.status(), StatusCode::UNAUTHORIZED);
}

#[rstest]
#[case::unsupported("?custom_llm_provider=azure")]
#[case::unknown("?custom_llm_provider=invalid-name")]
#[tokio::test]
async fn provider_lookup_failure(#[case] query: &str) {
    let router = admitted(Some(Arc::new(Accounts(String::new()))));
    let response = router
        .oneshot(request(Method::GET, query, "alias", ""))
        .await
        .unwrap();
    assert_eq!(
        response.headers().get("x-litellm-call-id").unwrap(),
        "run-call"
    );
    let failure = error(response, StatusCode::INTERNAL_SERVER_ERROR).await;
    assert_eq!(failure.get("type").unwrap(), "internal_server_error");
    assert_eq!(failure.get("code").unwrap(), "500");
    assert_eq!(failure.get("param").unwrap(), &JsonValue::Null);
}

#[rstest]
#[case::head(Method::HEAD, "")]
#[case::put(Method::PUT, r#"{"detail":"Method Not Allowed"}"#)]
#[tokio::test]
async fn other_methods(#[case] method: Method, #[case] body: &str) {
    let recorder = Arc::new(Recorder::default());
    let router = app(Arc::<Recorder>::clone(&recorder), None);
    let response = router.oneshot(request(method, "", "", "")).await.unwrap();
    assert_eq!(response.status(), StatusCode::METHOD_NOT_ALLOWED);
    assert_eq!(response.headers().get(header::ALLOW).unwrap(), "GET");
    assert_eq!(to_bytes(response.into_body(), 512).await.unwrap(), body);
    assert!(recorder.0.get().is_none());
}
