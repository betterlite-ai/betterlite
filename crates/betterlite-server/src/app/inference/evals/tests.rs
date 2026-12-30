#![cfg(test)]

use std::collections::BTreeMap;
use std::net::SocketAddr;
use std::sync::Arc;
use std::time::{Duration, SystemTime};

use async_trait::async_trait;
use axum::Router;
use axum::body::{Body, to_bytes};
use axum::http::header::{AUTHORIZATION, CONTENT_TYPE};
use axum::http::{Method, Request, StatusCode};
use axum::response::Response;
use betterlite_config::loader::ConfigLoader;
use betterlite_config::sections::deployment_construction::RouterConstruction;
use betterlite_config::sections::guardrail_params::records::GuardrailDefinitionLocation;
use betterlite_config::sections::settings::JsonValue;
use betterlite_error::error::ErrorClass;
use betterlite_error::error::details::ResponseDetails;
use betterlite_guardrails::generic_guardrail_contracts::{
    GenericGuardrailAPIRequest, GuardrailInputType,
};
use betterlite_guardrails::guardrail_base::GuardrailBase;
use betterlite_guardrails::guardrail_base::inputs::GuardrailApiInputs;
use betterlite_guardrails::guardrail_message_scope::Object;
use betterlite_guardrails::guardrail_registry::handler::locked::initialize_guardrail;
use betterlite_http_fixture::error::FixtureError;
use betterlite_http_fixture::reply::reply;
use betterlite_http_fixture::request::Request as Captured;
use betterlite_http_fixture::server::{Serving, serve};
use betterlite_openai::evals::types::UpdateEvalRequest;
use betterlite_openai::openai_base_config::Object as JsonMap;
use betterlite_redact::secret::Redactor;
use betterlite_server_guardrails::guardrail_dispatch::hook_errors::{convert, proxy_error};
use futures_util::future::BoxFuture;
use rstest::rstest;
use serde::Deserialize;
use tokio::task::JoinSet;
use tower::ServiceExt as _;

use super::exceptions::sdk_error;
use crate::app::inference;
use crate::app::inference::router_calls::router_calls;
use crate::auth::route_match::admit;
use crate::failure_hook::hook::FailureHookInput;
use crate::guardrails::callback_caps::caps::CallbackCache;
use crate::guardrails::callback_caps::errors::{HttpException, ProxyHookError};
use crate::guardrails::callback_caps::traits::{PreCallReturn, ProxyCallback};
use crate::guardrails::catalog_apply::ports::NoSpans;
use crate::guardrails::hook_execution::execute::{
    BalanceError, GuardrailBalancer, GuardrailBases, HookAnswer, HookExecution, UnifiedCall,
    UnifiedHooks,
};
use crate::guardrails::pipeline_execution::PipelineCall;
use crate::guardrails::pre_call_hook::PreCallHook;
use crate::guardrails::pre_call_hook::pipelines::PreCallPipelines;
use crate::guardrails::pre_call_hook::prompt::PromptTemplates;
use crate::guardrails::pre_call_hook::walk::ports::AlertHooks;
use crate::guardrails::unified_guardrail::apply_record::InvocationClock;
use crate::guardrails::unified_guardrail::recorder::MetadataGuardrailRecorder;
use crate::proxy_logging::ports::{DuringCall, HeadersCall, PreCall, ProxyHooks, SuccessCall};
use crate::proxy_logging::state::callbacks::install_hooks_service;
use crate::routes::key_auth::with_key_auth;
use crate::routes::tests::state_for;
use crate::state::ServerState;

const MASTER: &str = "general_settings:\n  master_key: sk-master\n";
const COLLECTION: &str = "/v1/evals";
const ITEM: &str = "/v1/evals/ev_1";
const CANCEL: &str = "/v1/evals/ev_1/cancel";
const RUNS: &str = "/v1/evals/ev_1/runs";
const CREATE: &str =
    r#"{"name":"quality","data_source_config":{"type":"logs"},"testing_criteria":[]}"#;

#[derive(Deserialize)]
struct Envelope {
    error: ErrorBody,
}

#[derive(Deserialize)]
struct ErrorBody {
    message: String,
    #[serde(rename = "type")]
    kind: String,
    param: Option<String>,
    code: String,
}

async fn read_error(response: Response, expected: StatusCode) -> ErrorBody {
    assert_eq!(response.status(), expected);
    let bytes = to_bytes(response.into_body(), 8192).await.unwrap();
    let envelope: Envelope = serde_json::from_slice(&bytes).unwrap();
    assert_eq!(envelope.error.code, expected.as_str());
    envelope.error
}

fn state(settings: &str) -> Arc<ServerState> {
    let config = ConfigLoader {
        lookup: BTreeMap::new(),
    }
    .load(&format!("{MASTER}{settings}"))
    .unwrap();
    state_for(&config)
}

// one default-on pre_call generic_guardrail_api guardrail that scans at the address
pub(crate) fn guardrail_settings(address: SocketAddr) -> String {
    format!(
        "guardrails:\n  - guardrail_name: safety\n    litellm_params:\n      guardrail: generic_guardrail_api\n      mode: pre_call\n      default_on: true\n      api_base: http://{address}\n"
    )
}

async fn guarded(mock: &Serving) -> Router {
    let server = state(&guardrail_settings(mock.address));
    install_guardrail(&server).await;
    with_key_auth(
        inference::mount(Router::new(), &server, &router_calls(&server).unwrap()),
        &server,
    )
}

// initializes the first configured guardrail and installs a pre-call hook that runs it, in the logging slot the production step reads
pub(crate) async fn install_guardrail(server: &ServerState) {
    let configured = &server.config.sections.guardrail_params.guardrails;
    let runtime = &server.shared.guardrails.runtime;
    initialize_guardrail(
        runtime.handler(),
        configured.first().unwrap().clone(),
        GuardrailDefinitionLocation::Config,
    )
    .await
    .unwrap();
    let execution = HookExecution {
        unified: Arc::new(EvalHooks),
        balancer: Arc::new(EvalHooks),
        bases: Arc::new(EvalHooks),
        recorder: Arc::new(MetadataGuardrailRecorder),
        metrics: None,
        sensitive_routing: None,
        sink: Arc::new(NoSpans),
        clock: Arc::new(EvalHooks),
    };
    let hook = PreCallHook::new(
        Arc::new(EvalHooks),
        Arc::new(execution),
        Arc::new(EvalHooks),
        None,
        Arc::new(CallbackCache::default()),
    );
    *server.shared.proxy_logging.pre_call.write().unwrap() = Some(Arc::new(hook));
}

// The in-memory server has no hook runner. Use the registry's live callback for the actual decision.
struct EvalHooks;

#[async_trait]
impl UnifiedHooks for EvalHooks {
    async fn run(&self, call: UnifiedCall<'_>) -> Result<HookAnswer, ProxyHookError> {
        let mut data: Object = convert(call.data)?;
        let inputs = GuardrailApiInputs {
            texts: Some(vec![call.context.call_type.name().to_owned()]),
            images: None,
            tools: None,
            tool_calls: None,
            structured_messages: None,
            model: None,
            stream_holdback_chars: None,
        };
        call.guardrail
            .apply_guardrail(inputs, &mut data, GuardrailInputType::Request)
            .await
            .map_err(|error| proxy_error(&error))?;
        Ok(HookAnswer::PreCall(PreCallReturn::Unchanged))
    }
}

impl GuardrailBalancer for EvalHooks {
    fn should_use_load_balancing(&self, _name: &str) -> bool {
        false
    }

    fn available_guardrail(
        &self,
        guardrail_name: &str,
    ) -> Result<Arc<dyn ProxyCallback>, BalanceError> {
        Err(BalanceError::NoCallback {
            guardrail_name: guardrail_name.to_owned(),
        })
    }
}

impl GuardrailBases for EvalHooks {
    fn base(&self, _callback: &dyn ProxyCallback) -> Option<Arc<GuardrailBase>> {
        None
    }
}

#[async_trait]
impl PreCallPipelines for EvalHooks {
    async fn execute(&self, _call: PipelineCall<'_>) -> Result<Option<JsonValue>, ProxyHookError> {
        Ok(None)
    }
}

impl AlertHooks for EvalHooks {
    fn start_hanging_request_check(&self, _data: Option<JsonMap>) {}
}

impl InvocationClock for EvalHooks {
    fn now(&self) -> SystemTime {
        SystemTime::UNIX_EPOCH
    }
}

pub(crate) async fn capture(mock: Serving) -> Result<Captured, FixtureError> {
    let mut tasks = JoinSet::new();
    tasks.spawn_blocking(move || mock.finish());
    tasks.join_next().await.unwrap().unwrap()
}

pub(crate) fn blocking_guardrail() -> Serving {
    let response = reply(
        "200 OK",
        &[("content-type", "application/json")],
        r#"{"action":"BLOCKED","blocked_reason":"eval policy denied"}"#,
    );
    serve(response, Duration::ZERO).unwrap()
}

#[tokio::test]
async fn auth_precedes_guardrails() {
    let mock = blocking_guardrail();
    let app = guarded(&mock).await;
    let request = Request::post(COLLECTION)
        .header(CONTENT_TYPE, "application/json")
        .body(Body::from(CREATE))
        .unwrap();
    let response = app.oneshot(request).await.unwrap();
    assert!(matches!(capture(mock).await, Err(FixtureError::NoRequest)));
    let error = read_error(response, StatusCode::UNAUTHORIZED).await;
    assert_eq!(error.kind, "auth_error");
    assert_eq!(error.param.as_deref(), Some("None"));
}

#[tokio::test]
async fn auth_rejects_malformed_create() {
    let malformed = "{\"generated_text\":\"hello over nlp cloud\"}\0";
    let request = Request::post("/v1/evals?model=judge")
        .header(AUTHORIZATION, "Bearer sk-master")
        .header(CONTENT_TYPE, "application/json")
        .body(Body::from(malformed))
        .unwrap();
    let response = deployed("127.0.0.1:9").oneshot(request).await.unwrap();
    let error = read_error(response, StatusCode::BAD_REQUEST).await;
    assert_eq!(error.kind, "invalid_request_error");
    assert_eq!(error.param.as_deref(), Some("request_body"));
}

#[rstest]
#[case::create(Method::POST, COLLECTION, CREATE, "acreate_eval")]
#[case::list(Method::GET, COLLECTION, "", "alist_evals")]
#[case::get(Method::GET, ITEM, "", "aget_eval")]
#[case::update(Method::POST, ITEM, r#"{"name":"updated"}"#, "aupdate_eval")]
#[case::delete(Method::DELETE, ITEM, "", "adelete_eval")]
#[case::cancel(Method::POST, CANCEL, "", "acancel_eval")]
#[case::create_run(Method::POST, RUNS, r#"{"data_source":{}}"#, "acreate_run")]
#[case::list_runs(Method::GET, RUNS, "", "alist_runs")]
#[tokio::test]
async fn production_guardrail_blocks(
    #[case] method: Method,
    #[case] path: &str,
    #[case] body: &'static str,
    #[case] operation: &str,
) {
    let mock = blocking_guardrail();
    let app = guarded(&mock).await;
    let request = Request::builder()
        .method(method)
        .uri(path)
        .header(AUTHORIZATION, "Bearer sk-master")
        .header(CONTENT_TYPE, "application/json")
        .body(Body::from(body))
        .unwrap();
    let response = app.oneshot(request).await.unwrap();
    let captured = capture(mock).await.unwrap();
    assert_eq!(
        captured.line,
        "POST /beta/litellm_basic_guardrail_api HTTP/1.1"
    );
    let scan: GenericGuardrailAPIRequest = serde_json::from_str(&captured.body).unwrap();
    assert_eq!(scan.texts.unwrap(), [operation]);
    let error = read_error(response, StatusCode::BAD_REQUEST).await;
    assert_eq!(error.kind, "invalid_request_error");
    assert_eq!(error.param, None);
    assert_eq!(error.message, "eval policy denied");
}

#[rstest]
#[case::no_version("/evals")]
#[case::neighbor("/v1/evals-other")]
#[case::missing_id("/v1/evals//runs")]
#[case::unknown_action("/v1/evals/ev_1/retry")]
#[case::unversioned_run("/evals/ev_1/runs/run_1")]
fn rejects_other_paths(#[case] path: &str) {
    admit(path, "POST").unwrap_err();
}

fn deployed(address: &str) -> Router {
    let server = state(&format!(
        "model_list:\n  - model_name: judge\n    litellm_params:\n      model: openai/gpt-4o-mini\n      api_key: sk-deployed\n      api_base: http://{address}\n"
    ));
    assert!(
        server
            .shared
            .router
            .install_from_config(&server.config, false, RouterConstruction::default())
            .unwrap()
    );
    with_key_auth(
        inference::mount(Router::new(), &server, &router_calls(&server).unwrap()),
        &server,
    )
}

#[tokio::test]
async fn update_filters_metadata() {
    let answer = reply(
        "200 OK",
        &[("content-type", "application/json")],
        r#"{"id":"ev_42","name":"revised","created_at":1700000000,"data_source_config":{"type":"logs"},"testing_criteria":[]}"#,
    );
    let mock = serve(answer, Duration::ZERO).unwrap();
    let app = deployed(&mock.address.to_string());
    let body =
        r#"{"name":"revised","metadata":{"project":"scoring","user_api_key_alias":"internal"}}"#;
    let request = Request::post("/v1/evals/ev_42?model=judge")
        .header(AUTHORIZATION, "Bearer sk-master")
        .header(CONTENT_TYPE, "application/json")
        .body(Body::from(body))
        .unwrap();
    let response = app.oneshot(request).await.unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    let upstream = capture(mock).await.unwrap();
    assert_eq!(upstream.line, "POST /v1/evals/ev_42 HTTP/1.1");
    let update: UpdateEvalRequest = serde_json::from_str(&upstream.body).unwrap();
    assert_eq!(update.name.as_deref(), Some("revised"));
    let metadata = update.metadata.unwrap();
    assert_eq!(metadata.get("project").unwrap(), "scoring");
    assert!(!metadata.contains_key("user_api_key_alias"));
    assert!(metadata.get("queue_time_seconds").unwrap().is_number());
}

#[rstest]
#[case::update(Method::POST, ITEM)]
#[case::delete(Method::DELETE, ITEM)]
#[case::cancel(Method::POST, CANCEL)]
#[tokio::test]
async fn provider_failure_headers(#[case] method: Method, #[case] path: &str) {
    let answer = reply(
        "401 Unauthorized",
        &[
            ("content-type", "application/json"),
            ("x-request-id", "failed-eval"),
            ("set-cookie", "private"),
        ],
        r#"{"error":{"message":"unauthorized"}}"#,
    );
    let mock = serve(answer, Duration::ZERO).unwrap();
    let app = deployed(&mock.address.to_string());
    let request = Request::builder()
        .method(method)
        .uri(path)
        .header(AUTHORIZATION, "Bearer sk-master")
        .header("x-litellm-call-id", "mutation-call")
        .header("x-litellm-model", "judge")
        .body(Body::empty())
        .unwrap();
    let response = app.oneshot(request).await.unwrap();
    let upstream = capture(mock).await.unwrap();
    assert!(upstream.head.contains("Bearer sk-deployed"));
    let headers = response.headers();
    assert_eq!(
        headers.get("llm_provider-x-request-id").unwrap(),
        "failed-eval"
    );
    assert!(!headers.contains_key("llm_provider-set-cookie"));
    assert_eq!(headers.get("x-litellm-call-id").unwrap(), "mutation-call");
    let error = read_error(response, StatusCode::UNAUTHORIZED).await;
    assert_eq!(error.kind, "authentication_error");
}

#[rstest]
#[case::wrong_name(r#"{"name":5}"#, "name")]
#[case::timeout(r#"{"timeout":-1}"#, "timeout")]
#[tokio::test]
async fn invalid_mutation_field(#[case] body: &'static str, #[case] field: &str) {
    let request = Request::post(ITEM)
        .header(AUTHORIZATION, "Bearer sk-master")
        .header(CONTENT_TYPE, "application/json")
        .header("x-litellm-model", "judge")
        .body(Body::from(body))
        .unwrap();
    let response = deployed("127.0.0.1:9").oneshot(request).await.unwrap();
    let error = read_error(response, StatusCode::BAD_REQUEST).await;
    assert_eq!(error.kind, "invalid_request_error");
    assert_eq!(error.param.as_deref(), Some(field));
    assert!(error.message.contains(field));
}

#[test]
fn provider_error_fields() {
    let redactor = Redactor::new(8).unwrap();
    let mut details = ResponseDetails::for_provider("invalid name".to_owned(), None, "openai");
    details.body_type = Some("invalid_eval".to_owned());
    details.body_param = Some("None".to_owned());
    details.body_code = Some("invalid_name".to_owned());
    let class = ErrorClass::BadRequest(Box::new(details));
    let error = sdk_error(&class, &redactor);
    assert_eq!(error.error_type, "invalid_eval");
    assert_eq!(error.param, None);
    assert_eq!(error.openai_code.as_deref(), Some("invalid_name"));
}

struct ReplaceFailure;

impl ProxyHooks for ReplaceFailure {
    fn pre_call_hook<'hook>(
        &'hook self,
        call: PreCall<'hook>,
    ) -> BoxFuture<'hook, Result<Option<JsonMap>, ProxyHookError>> {
        Box::pin(async move { Ok(call.data) })
    }

    fn during_call_hook<'hook>(
        &'hook self,
        _call: DuringCall<'hook>,
    ) -> BoxFuture<'hook, Result<(), ProxyHookError>> {
        Box::pin(async { Ok(()) })
    }

    fn post_call_success_hook<'hook>(
        &'hook self,
        call: SuccessCall<'hook>,
    ) -> BoxFuture<'hook, Result<JsonValue, ProxyHookError>> {
        Box::pin(async move { Ok(call.response) })
    }

    fn post_call_failure_hook<'hook>(
        &'hook self,
        input: FailureHookInput<'hook>,
    ) -> BoxFuture<'hook, Option<HttpException>> {
        assert_eq!(input.route, Some(ITEM));
        let snapshot = r#"{"headers":{"x-source":"policy"}}"#;
        input.request_data.insert(
            "proxy_server_request".to_owned(),
            serde_json::from_str(snapshot).unwrap(),
        );
        Box::pin(async {
            Some(HttpException {
                status: 429,
                detail: "retry later".to_owned(),
            })
        })
    }

    fn post_call_response_headers_hook<'hook>(
        &'hook self,
        call: HeadersCall<'hook>,
    ) -> BoxFuture<'hook, BTreeMap<String, String>> {
        let source = call
            .request_headers
            .unwrap()
            .get("x-source")
            .unwrap()
            .clone();
        Box::pin(async move {
            BTreeMap::from([
                ("x-hook".to_owned(), source),
                ("set-cookie".to_owned(), "private".to_owned()),
            ])
        })
    }

    fn set_prompt_templates(&self, _templates: Arc<dyn PromptTemplates>) {}
}

#[rstest]
#[case::unconfigured(false, StatusCode::BAD_REQUEST)]
#[case::replaced(true, StatusCode::TOO_MANY_REQUESTS)]
#[tokio::test]
async fn missing_deployment(#[case] replace: bool, #[case] status: StatusCode) {
    let server = state("");
    if replace {
        install_hooks_service(&server.shared.proxy_logging, Arc::new(ReplaceFailure));
    }
    let app = with_key_auth(
        inference::mount(Router::new(), &server, &router_calls(&server).unwrap()),
        &server,
    );
    let request = Request::delete(ITEM)
        .header(AUTHORIZATION, "Bearer sk-master")
        .header("x-litellm-model", "absent")
        .body(Body::empty())
        .unwrap();
    let response = app.oneshot(request).await.unwrap();
    let source = response.headers().get("x-hook").cloned();
    assert!(!response.headers().contains_key("set-cookie"));
    let error = read_error(response, status).await;
    assert_eq!(error.param, None);
    if replace {
        assert_eq!(source.unwrap(), "policy");
        assert_eq!(error.kind, "rate_limit_error");
        assert_eq!(error.message, "retry later");
    } else {
        assert_eq!(source, None);
        assert_eq!(error.kind, "invalid_request_error");
        assert!(error.message.contains("/evals/{eval_id}"));
        assert!(error.message.contains("model=absent"));
    }
}

#[tokio::test]
async fn run_lifecycle_requires_key() {
    let mock = blocking_guardrail();
    let app = guarded(&mock).await;
    let request = Request::get("/v1/evals/e/runs/r")
        .body(Body::empty())
        .unwrap();
    let denial = read_error(
        app.oneshot(request).await.unwrap(),
        StatusCode::UNAUTHORIZED,
    )
    .await;
    assert_eq!(denial.kind, "auth_error");
    assert_eq!(denial.param.as_deref(), Some("None"));
    assert!(matches!(capture(mock).await, Err(FixtureError::NoRequest)));
}

#[tokio::test]
async fn run_lifecycle_guardrail() {
    let mock = blocking_guardrail();
    let app = guarded(&mock).await;
    let request = Request::delete("/v1/evals/e/runs/r")
        .header(AUTHORIZATION, "Bearer sk-master")
        .body(Body::empty())
        .unwrap();
    let denial = read_error(app.oneshot(request).await.unwrap(), StatusCode::BAD_REQUEST).await;
    assert_eq!(denial.message, "eval policy denied");
    assert_eq!(denial.kind, "invalid_request_error");
    let captured = capture(mock).await.unwrap();
    let scan: GenericGuardrailAPIRequest = serde_json::from_str(&captured.body).unwrap();
    assert_eq!(scan.texts.unwrap(), ["adelete_run"]);
}

#[rstest]
#[case::suffix("/v1/evals/e/runs/r/cancel")]
#[case::unversioned("/evals/e/runs/r")]
#[case::trailing_slash("/v1/evals/e/runs/r/")]
#[tokio::test]
async fn run_lifecycle_no_alias(#[case] path: &str) {
    let mock = blocking_guardrail();
    let app = guarded(&mock).await;
    let request = Request::post(path)
        .header(AUTHORIZATION, "Bearer sk-master")
        .body(Body::empty())
        .unwrap();
    let response = app.oneshot(request).await.unwrap();
    assert_eq!(response.status(), StatusCode::NOT_FOUND);
    assert_eq!(
        to_bytes(response.into_body(), 256).await.unwrap(),
        r#"{"detail":"Not Found"}"#
    );
    assert!(matches!(capture(mock).await, Err(FixtureError::NoRequest)));
}

#[rstest]
#[case::get(Method::GET, "/evals/{eval_id}/runs/{run_id}")]
#[case::cancel(Method::POST, "/evals/{eval_id}/runs/{run_id}/cancel")]
#[tokio::test]
async fn run_lifecycle_no_router(#[case] method: Method, #[case] endpoint: &str) {
    // The oracle boots with --config, which installs a router even without a model list.
    let server = state("");
    let app = with_key_auth(
        inference::mount(Router::new(), &server, &router_calls(&server).unwrap()),
        &server,
    );
    let request = Request::builder()
        .method(method)
        .uri("/v1/evals/e/runs/r")
        .header(AUTHORIZATION, "Bearer sk-master")
        .header("x-litellm-model", "missing")
        .body(Body::empty())
        .unwrap();
    let failure = read_error(app.oneshot(request).await.unwrap(), StatusCode::BAD_REQUEST).await;
    assert_eq!(failure.kind, "invalid_request_error");
    assert_eq!(failure.param, None);
    assert_eq!(
        failure.message,
        format!(
            "{endpoint}: Invalid model name passed in model=missing. Call `/v1/models` to view available models for your key."
        )
    );
}
