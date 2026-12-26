#![cfg(test)]

use std::collections::BTreeMap;
use std::io;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use async_trait::async_trait;
use axum::Router;
use axum::body::{Body, Bytes, to_bytes};
use axum::http::{HeaderMap, HeaderValue, Method, Request, StatusCode};
use axum::response::Response;
use betterlite_auth::resolved_key::auth::{AuthInput, UserAPIKeyAuth};
use betterlite_config::sections::settings::JsonValue;
use betterlite_core::dispatch::llm_passthrough::ports::BlockedModels;
use betterlite_db::budget_permission_rows::JsonData;
use betterlite_http_fixture::reply::reply;
use betterlite_http_fixture::request::Request as CapturedRequest;
use betterlite_http_fixture::server::serve;
use betterlite_openai::evals::types::{ListRunsResponse, Run};
use betterlite_openai::openai_base_config::Object;
use betterlite_redact::secret::{MINIMUM_CUSTOM_KEY_LENGTH, Redactor};
use betterlite_server_base::auth_context::testing::master_caller;
use futures_util::stream;
use rstest::rstest;
use tokio::task::JoinSet;
use tower::ServiceExt as _;

use super::{create_data, routes};
use crate::api::anthropic_messages_routes::key::MessagesKey;
use crate::api::eval_call_route::{EvalCallRoute, EvalDeployments};
use crate::api::vector_file_routes::tests::support::rate_limited_failure;
use crate::app::inference::route_pre_call::tests::standalone::Admission;
use crate::auth::auth_context_sources::rewrite::Markers;
use crate::guardrails::callback_caps::errors::HttpException;
use crate::pre_call::failure::{PreCallError, PreCallFailure};
use crate::pre_call::key::PreCallKey as _;
use crate::pre_call::step_port::{PreCall, PreCallInput, PreCallOutput};
use crate::pre_call_step::{PreCallSettings, PreCallStep};
use crate::proxy_logging::state::callbacks::install_hooks_service;
use crate::proxy_logging::testing::RecordingProxyHooks;
use crate::routes::tests::{empty_config, state_for};

const PATH: &str = "/v1/evals/eval_4/runs";
const CREATE: &str = r#"{"data_source":{"type":"logs"},"name":"trial"}"#;
const RUN: &str = r#"{"id":"run_9","eval_id":"eval_4","status":"queued","created_at":8,"data_source":{"type":"logs"},"name":"trial"}"#;

struct Seen {
    data: Object,
    model: Option<String>,
    route: &'static str,
}

#[derive(Default)]
struct Recorder(Mutex<Option<Seen>>, Option<PreCallFailure>);

#[async_trait]
impl PreCall<UserAPIKeyAuth> for Recorder {
    async fn pre_call(
        &self,
        input: PreCallInput<'_, UserAPIKeyAuth>,
    ) -> Result<PreCallOutput, PreCallError> {
        assert_eq!(input.version, Some(env!("CARGO_PKG_VERSION")));
        assert!(!input.skip_guardrails);
        assert_eq!(input.request.uri.path(), PATH);
        assert_eq!(input.request.headers.get("x-trace").unwrap(), "test");
        assert_eq!(
            MessagesKey::new(input.key).unwrap().team_id(),
            Some("research")
        );
        let seen = Seen {
            data: input.data.clone(),
            model: input.model.map(str::to_owned),
            route: <&'static str>::from(input.route_type),
        };
        assert!(self.0.lock().unwrap().replace(seen).is_none());
        Err(PreCallError {
            failure: self.1.clone().unwrap_or_else(|| PreCallFailure::Http {
                status: 409,
                detail: JsonValue::from("stopped by pre-call"),
            }),
            data: input.data,
        })
    }
}

struct Policy;

impl BlockedModels for Policy {
    fn all_blocked(&self, model: &str, team_id: Option<&str>) -> bool {
        model == "restricted" && team_id == Some("research")
    }
}

fn app(
    step: Arc<dyn PreCall<UserAPIKeyAuth>>,
    deployments: Option<Arc<dyn EvalDeployments>>,
) -> Router {
    let calls = EvalCallRoute::new(deployments, Arc::new(Policy), None);
    routes(&state_for(&empty_config()), step, Arc::new(calls))
}

fn request(method: Method, query: &str, body: &str, model: Option<&str>) -> Request<Body> {
    let fields = BTreeMap::from([(
        "team_id".to_owned(),
        JsonData::String("research".to_owned()),
    )]);
    let key = UserAPIKeyAuth::construct(AuthInput::Dict(fields)).unwrap();
    let mut builder = Request::builder()
        .uri(format!("{PATH}{query}"))
        .method(method)
        .extension(key)
        .header("x-trace", "test")
        .header("x-litellm-call-id", "eval-call");
    if let Some(value) = model {
        builder = builder.header("x-litellm-model", value);
    }
    builder.body(Body::from(body.to_owned())).unwrap()
}

async fn payload(response: Response, expected: StatusCode) -> JsonValue {
    let (parts, body) = response.into_parts();
    let bytes = to_bytes(body, 0x0001_0000).await.unwrap();
    assert_eq!(parts.status, expected, "{bytes:?}");
    assert_eq!(
        parts.headers.get("content-type").unwrap(),
        "application/json"
    );
    serde_json::from_slice(&bytes).unwrap()
}

async fn inspect(incoming: Request<Body>) -> Seen {
    let recorder = Arc::new(Recorder::default());
    let router = app(Arc::<Recorder>::clone(&recorder), None);
    let response = router.oneshot(incoming).await.unwrap();
    let body = payload(response, StatusCode::CONFLICT).await;
    assert_eq!(
        body.pointer("/error/message").unwrap(),
        "stopped by pre-call"
    );
    recorder.0.lock().unwrap().take().unwrap()
}

#[rstest]
#[case::post(Method::POST, PATH, StatusCode::UNAUTHORIZED)]
#[case::get(Method::GET, PATH, StatusCode::UNAUTHORIZED)]
#[case::delete(Method::DELETE, PATH, StatusCode::METHOD_NOT_ALLOWED)]
#[case::head(Method::HEAD, PATH, StatusCode::UNAUTHORIZED)]
#[case::post_slash(Method::POST, "/v1/evals/eval_4/runs/", StatusCode::NOT_FOUND)]
#[case::get_slash(Method::GET, "/v1/evals/eval_4/runs/", StatusCode::NOT_FOUND)]
#[case::unversioned(Method::POST, "/evals/test/runs", StatusCode::NOT_FOUND)]
#[case::item(Method::GET, "/v1/evals/test/runs/id", StatusCode::NOT_FOUND)]
#[tokio::test]
async fn http_routes(#[case] method: Method, #[case] path: &str, #[case] status: StatusCode) {
    let router = app(Arc::new(Recorder::default()), None);
    let incoming = Request::builder()
        .method(method)
        .uri(path)
        .body(Body::empty())
        .unwrap();
    assert_eq!(router.oneshot(incoming).await.unwrap().status(), status);
}

#[tokio::test]
async fn authenticated_head_lists_runs() {
    let recorder = Arc::new(Recorder::default());
    let router = app(Arc::<Recorder>::clone(&recorder), None);
    let incoming = request(Method::HEAD, "?limit=7", "ignored", None);
    let response = router.oneshot(incoming).await.unwrap();
    assert_eq!(response.status(), StatusCode::CONFLICT);
    assert!(to_bytes(response.into_body(), 0).await.unwrap().is_empty());
    let seen = recorder.0.lock().unwrap().take().unwrap();
    assert_eq!(seen.route, "alist_runs");
    assert_eq!(seen.data.get("limit").unwrap(), 7_i64);
}

#[rstest]
#[case::header(
    Some("header"),
    "?model=query",
    r#"{"model":"body","completion":{"model":"nested"}}"#,
    "header"
)]
#[case::query(
    None,
    "?model=first&model=the+last",
    r#"{"model":"body","completion":{"model":"nested"}}"#,
    "the last"
)]
#[case::body(
    None,
    "",
    r#"{"model":"body","completion":{"model":"nested"}}"#,
    "body"
)]
#[case::nested(None, "", r#"{"completion":{"model":"nested"}}"#, "nested")]
#[case::null_body_model(
    None,
    "",
    r#"{"model":null,"completion":{"model":"nested"}}"#,
    "nested"
)]
#[case::empty_model(None, "", r#"{"model":"","completion":{"model":"nested"}}"#, "")]
#[tokio::test]
async fn create_model_selection(
    #[case] header: Option<&str>,
    #[case] query: &str,
    #[case] body: &str,
    #[case] expected: &str,
) {
    let seen = inspect(request(Method::POST, query, body, header)).await;
    assert_eq!(seen.model.as_deref(), Some(expected));
    assert_eq!(seen.data.get("model").unwrap(), expected);
    assert_eq!(
        seen.data.get("completion").unwrap().get("model").unwrap(),
        "nested"
    );
}

#[rstest]
#[case::null("null")]
#[case::string(r#""other""#)]
#[case::array(r#"[{"model":"not-a-model"}]"#)]
#[case::other_key(r#"{"model_name":"other","params":{"model":"nested"}}"#)]
#[case::null_model(r#"{"model":null}"#)]
#[tokio::test]
async fn completion_dict_check(#[case] completion: &str) {
    let body = format!(r#"{{"completion":{completion}}}"#);
    let seen = inspect(request(Method::POST, "", &body, None)).await;
    assert_eq!(seen.model, None);
    assert!(!seen.data.contains_key("model"));
    assert_eq!(
        seen.data.get("completion"),
        Some(&serde_json::from_str::<JsonValue>(completion).unwrap())
    );
}

#[rstest]
#[case::header(Some("header"), "?model=query", Some("header"))]
#[case::query(None, "?model=first&model=query", Some("query"))]
#[case::absent(None, "", None)]
#[tokio::test]
async fn list_model_selection(
    #[case] header: Option<&str>,
    #[case] query: &str,
    #[case] expected: Option<&str>,
) {
    let body = r#"{"model":"body","completion":{"model":"nested"}}"#;
    let seen = inspect(request(Method::GET, query, body, header)).await;
    assert_eq!(seen.model.as_deref(), expected);
    assert_eq!(
        seen.data.get("model").cloned(),
        expected.map(JsonValue::from)
    );
}

#[tokio::test]
async fn create_path_id_override() {
    let incoming = request(
        Method::POST,
        "?eval_id=query",
        r#"{"eval_id":["wrong"],"name":"test","data_source":{"type":"logs"}}"#,
        None,
    );
    let seen = inspect(incoming).await;
    assert_eq!(seen.data.get("eval_id").unwrap(), "eval_4");
    assert_eq!(seen.data.get("name").unwrap(), "test");
    assert_eq!(
        seen.data.get("data_source").unwrap().get("type").unwrap(),
        "logs"
    );
}

#[tokio::test]
async fn list_no_body() {
    let polled = Arc::new(AtomicBool::new(false));
    let marker = Arc::clone(&polled);
    let mut incoming = request(Method::GET, "?eval_id=bad&unknown=x", "", None);
    *incoming.body_mut() = Body::from_stream(stream::once(async move {
        marker.store(true, Ordering::SeqCst);
        Err::<Bytes, _>(io::Error::other("body was polled"))
    }));
    let seen = inspect(incoming).await;
    assert!(!polled.load(Ordering::SeqCst));
    assert_eq!(seen.data.get("eval_id").unwrap(), "eval_4");
    assert!(!seen.data.contains_key("unknown"));
}

#[rstest]
#[case::empty_body(Method::POST, "", "", JsonValue::from("openai"))]
#[case::explicit_null(
    Method::POST,
    "?custom_llm_provider=query",
    r#"{"custom_llm_provider":null}"#,
    JsonValue::Null
)]
#[case::body(
    Method::POST,
    "?custom_llm_provider=query",
    r#"{"custom_llm_provider":"body"}"#,
    JsonValue::from("body")
)]
#[case::query(
    Method::POST,
    "?custom_llm_provider=query",
    "{}",
    JsonValue::from("query")
)]
#[case::list(
    Method::GET,
    "",
    r#"{"custom_llm_provider":null}"#,
    JsonValue::from("openai")
)]
#[case::list_query(
    Method::GET,
    "?custom_llm_provider=query",
    r#"{"custom_llm_provider":"body"}"#,
    JsonValue::from("query")
)]
#[tokio::test]
async fn provider_null_handling(
    #[case] method: Method,
    #[case] query: &str,
    #[case] body: &str,
    #[case] expected: JsonValue,
) {
    let seen = inspect(request(method, query, body, None)).await;
    assert_eq!(seen.data.get("custom_llm_provider"), Some(&expected));
}

#[rstest]
#[case::default("", r#"{"limit":20,"after":null,"before":null,"order":null}"#)]
#[case::explicit(
    "?limit=3&after=a%20b&before=c%2Bd&order=desc",
    r#"{"limit":3,"after":"a b","before":"c+d","order":"desc"}"#
)]
#[case::zero(
    "?limit=9&limit=0&after=",
    r#"{"limit":0,"after":"","before":null,"order":null}"#
)]
#[case::negative("?limit=-1", r#"{"limit":-1,"after":null,"before":null,"order":null}"#)]
#[tokio::test]
async fn list_pagination(#[case] query: &str, #[case] expected: &str) {
    let mut seen = inspect(request(Method::GET, query, r#"{"limit":8}"#, None)).await;
    assert_eq!(seen.data.remove("eval_id").unwrap(), "eval_4");
    assert_eq!(seen.data.remove("custom_llm_provider").unwrap(), "openai");
    assert_eq!(seen.data, serde_json::from_str::<Object>(expected).unwrap());
}

#[rstest]
#[case::create(Method::POST, "acreate_run")]
#[case::list(Method::GET, "alist_runs")]
#[tokio::test]
async fn processor_delegation(#[case] method: Method, #[case] route: &str) {
    let seen = inspect(request(method, "?model=chosen", CREATE, None)).await;
    assert_eq!(seen.route, route);
    assert_eq!(seen.model.as_deref(), Some("chosen"));
}

fn assert_error(body: &JsonValue, kind: &str, code: &str, param: &JsonValue) {
    assert_eq!(body.pointer("/error/type").unwrap(), kind);
    assert_eq!(body.pointer("/error/code").unwrap(), code);
    assert_eq!(body.pointer("/error/param"), Some(param));
}

#[rstest]
#[case::syntax("{", "valid JSON")]
#[case::array("[]", "object")]
#[case::null("null", "object")]
#[case::trailing("{}x", "valid JSON")]
#[tokio::test]
async fn create_malformed_body(#[case] raw: &str, #[case] detail: &str) {
    let recorder = Arc::new(Recorder::default());
    let router = app(Arc::<Recorder>::clone(&recorder), None);
    let response = router
        .oneshot(request(Method::POST, "", raw, None))
        .await
        .unwrap();
    assert!(!response.headers().contains_key("x-litellm-version"));
    let body = payload(response, StatusCode::BAD_REQUEST).await;
    assert_error(
        &body,
        "invalid_request_error",
        "400",
        &JsonValue::from("request_body"),
    );
    assert!(
        body.pointer("/error/message")
            .unwrap()
            .as_str()
            .unwrap()
            .contains(detail)
    );
    assert!(recorder.0.lock().unwrap().is_none());
}

struct Deployment(String);

impl EvalDeployments for Deployment {
    fn credentials_for_id(&self, model_id: &str) -> Option<Object> {
        (model_id == "resolved").then(|| {
            let mut fields = Object::new();
            fields.insert("api_key".to_owned(), JsonValue::from("deployment-token"));
            fields.insert("api_base".to_owned(), JsonValue::from(self.0.clone()));
            fields
        })
    }

    fn group_params(&self, _model_group: &str) -> Option<Object> {
        None
    }
}

fn admitted() -> Arc<dyn PreCall<UserAPIKeyAuth>> {
    let mut settings = PreCallSettings::default();
    settings
        .pre_call
        .model_alias_map
        .insert("alias".to_owned(), "resolved".to_owned());
    let redactor = Arc::new(Redactor::new(MINIMUM_CUSTOM_KEY_LENGTH).unwrap());
    let step = PreCallStep::<MessagesKey>::standalone(settings, redactor);
    Arc::new(Admission(Arc::new(step)))
}

async fn exchange(
    incoming: Request<Body>,
    status: &str,
    answer: &str,
) -> (Response, CapturedRequest) {
    let headers = [
        ("content-type", "application/json"),
        ("x-request-id", "provider-call"),
        ("set-cookie", "private"),
    ];
    let provider = serve(reply(status, &headers, answer), Duration::ZERO).unwrap();
    let deployment = Deployment(format!("http://{}", provider.address));
    let router = app(admitted(), Some(Arc::new(deployment)));
    let response = router.oneshot(incoming).await.unwrap();
    let mut tasks = JoinSet::new();
    tasks.spawn_blocking(move || provider.finish());
    let sent = tasks.join_next().await.unwrap().unwrap().unwrap();
    assert!(
        sent.head
            .to_ascii_lowercase()
            .contains("authorization: bearer deployment-token")
    );
    assert_eq!(
        response.headers().get("x-litellm-call-id").unwrap(),
        "eval-call"
    );
    assert_eq!(
        response.headers().get("x-litellm-version").unwrap(),
        env!("CARGO_PKG_VERSION")
    );
    (response, sent)
}

#[tokio::test]
async fn create_restores_client_model() {
    let mut incoming = request(Method::POST, "?model=alias", CREATE, None);
    incoming.extensions_mut().insert(Markers {
        normalized: false,
        resolved: false,
        client_model: Some("public-model".to_owned()),
    });
    let (response, _sent) = exchange(incoming, "200 OK", RUN).await;
    let body = payload(response, StatusCode::OK).await;
    assert_eq!(body.get("model").unwrap(), "public-model");
}

#[rstest]
#[case::create(Method::POST)]
#[case::list(Method::GET)]
#[tokio::test]
async fn response_contracts(#[case] method: Method) {
    let mut run: Run = serde_json::from_str(RUN).unwrap();
    if method == Method::POST {
        let body = r#"{"data_source":{"type":"logs"},"eval_id":"wrong","name":"trial","completion":{"model":"alias"},"custom_llm_provider":null}"#;
        let incoming = request(method, "?custom_llm_provider=unused", body, None);
        let (response, sent) = exchange(incoming, "200 OK", RUN).await;
        assert_eq!(sent.line, "POST /v1/evals/eval_4/runs HTTP/1.1");
        assert_eq!(
            serde_json::from_str::<Object>(&sent.body).unwrap(),
            serde_json::from_str::<Object>(CREATE).unwrap()
        );
        run.model = Some("alias".to_owned());
        assert_eq!(
            payload(response, StatusCode::OK).await,
            serde_json::to_value(run).unwrap()
        );
    } else {
        let mut incoming = request(
            method,
            "?model=alias&limit=5&before=old&after=new&order=asc",
            "not JSON",
            None,
        );
        incoming.extensions_mut().remove::<UserAPIKeyAuth>();
        incoming.extensions_mut().insert(master_caller());
        let reply_body = format!(r#"{{"data":[{RUN}],"last_id":"run_9","has_more":true}}"#);
        let (response, sent) = exchange(incoming, "200 OK", &reply_body).await;
        assert_query(&sent);
        let listed = ListRunsResponse {
            object: "list".to_owned(),
            data: vec![run],
            first_id: None,
            last_id: Some("run_9".to_owned()),
            has_more: true,
        };
        assert_eq!(
            payload(response, StatusCode::OK).await,
            serde_json::to_value(listed).unwrap()
        );
    }
}

#[rstest]
#[case::create(Method::POST)]
#[case::list(Method::GET)]
#[tokio::test]
async fn error_handling(#[case] method: Method) {
    let router = app(Arc::new(Recorder::default()), None);
    let response = router
        .oneshot(request(method.clone(), "", CREATE, None))
        .await
        .unwrap();
    let body = payload(response, StatusCode::CONFLICT).await;
    assert_error(&body, "invalid_request_error", "409", &JsonValue::Null);
    let production = app(admitted(), Some(Arc::new(Deployment(String::new()))));
    let blocked = production
        .clone()
        .oneshot(request(method.clone(), "?model=restricted", CREATE, None))
        .await
        .unwrap();
    let denial = payload(blocked, StatusCode::FORBIDDEN).await;
    assert_error(&denial, "permission_error", "403", &JsonValue::Null);
    let unsupported = request(method, "?custom_llm_provider=unsupported", CREATE, None);
    let rejected = production.oneshot(unsupported).await.unwrap();
    assert_eq!(
        rejected.headers().get("x-litellm-call-id").unwrap(),
        "eval-call"
    );
    let provider = payload(rejected, StatusCode::BAD_REQUEST).await;
    assert_error(&provider, "invalid_request_error", "400", &JsonValue::Null);
}

fn assert_query(sent: &CapturedRequest) {
    let query = sent
        .line
        .strip_prefix("GET /v1/evals/eval_4/runs?")
        .unwrap()
        .strip_suffix(" HTTP/1.1")
        .unwrap();
    let actual: BTreeMap<String, String> = form_urlencoded::parse(query.as_bytes())
        .into_owned()
        .collect();
    let expected = [
        ("limit", "5"),
        ("before", "old"),
        ("after", "new"),
        ("order", "asc"),
    ];
    assert_eq!(
        actual,
        expected
            .map(|(key, value)| (key.to_owned(), value.to_owned()))
            .into_iter()
            .collect()
    );
    assert!(sent.body.is_empty());
}

#[tokio::test]
async fn provider_failure() {
    let incoming = request(Method::POST, "?model=alias", CREATE, None);
    let (response, _sent) = exchange(
        incoming,
        "404 Not Found",
        r#"{"error":{"message":"unknown eval"}}"#,
    )
    .await;
    assert_eq!(
        response.headers().get("llm_provider-x-request-id").unwrap(),
        "provider-call"
    );
    assert!(!response.headers().contains_key("llm_provider-set-cookie"));
    assert!(!response.headers().contains_key("set-cookie"));
    let body = payload(response, StatusCode::NOT_FOUND).await;
    assert_error(&body, "invalid_request_error", "404", &JsonValue::Null);
}

#[tokio::test]
async fn bad_limit_before_pre_call() {
    let recorder = Arc::new(Recorder::default());
    let router = app(Arc::<Recorder>::clone(&recorder), None);
    let response = router
        .oneshot(request(Method::GET, "?limit=bad", "", None))
        .await
        .unwrap();
    let body = payload(response, StatusCode::UNPROCESSABLE_ENTITY).await;
    assert_eq!(body.pointer("/detail/0/type").unwrap(), "int_parsing");
    assert_eq!(body.pointer("/detail/0/loc/1").unwrap(), "limit");
    assert!(recorder.0.lock().unwrap().is_none());
}

#[rstest]
#[case::invalid_source(r#"{"data_source":"wrong"}"#, "data_source")]
#[case::missing_source("", "data_source")]
#[case::provider(
    r#"{"data_source":{},"custom_llm_provider":false}"#,
    "custom_llm_provider"
)]
#[case::bad_timeout(r#"{"data_source":{},"timeout":-1}"#, "timeout")]
#[case::huge_timeout(r#"{"data_source":{},"timeout":1e300}"#, "timeout")]
#[tokio::test]
async fn invalid_sdk_argument(#[case] body: &str, #[case] field: &str) {
    let router = app(admitted(), Some(Arc::new(Deployment(String::new()))));
    let response = router
        .oneshot(request(Method::POST, "", body, None))
        .await
        .unwrap();
    let error = payload(response, StatusCode::BAD_REQUEST).await;
    assert_error(
        &error,
        "invalid_request_error",
        "400",
        &JsonValue::from(field),
    );
}

#[rstest]
#[case::api_base("api_base")]
#[case::base_url("base_url")]
#[case::headers("extra_headers")]
#[case::mock("mock_response")]
#[tokio::test]
async fn caller_destination_rejected(#[case] field: &str) {
    let recorder = Arc::new(Recorder::default());
    let router = app(Arc::<Recorder>::clone(&recorder), None);
    let incoming = request(
        Method::POST,
        "",
        &format!(r#"{{"{field}":"https://untrusted.invalid"}}"#),
        None,
    );
    let response = router.oneshot(incoming).await.unwrap();
    let body = payload(response, StatusCode::BAD_REQUEST).await;
    assert!(
        body.get("detail")
            .unwrap()
            .as_str()
            .unwrap()
            .contains(field)
    );
    assert!(recorder.0.lock().unwrap().is_none());
}

#[rstest]
#[case::create(Method::POST)]
#[case::list(Method::GET)]
#[tokio::test]
async fn failure_hook_replaces_error(#[case] method: Method) {
    let server = state_for(&empty_config());
    let hooks = Arc::new(RecordingProxyHooks::default());
    hooks.set_failure(Some(HttpException {
        status: 403,
        detail: "policy".to_owned(),
    }));
    hooks.set_headers(BTreeMap::from([
        ("x-hook".to_owned(), "ran".to_owned()),
        ("content-length".to_owned(), "1".to_owned()),
    ]));
    install_hooks_service(
        &server.shared.proxy_logging,
        Arc::<RecordingProxyHooks>::clone(&hooks),
    );
    let calls = EvalCallRoute::new(None, Arc::new(Policy), None);
    let router = routes(&server, Arc::new(Recorder::default()), Arc::new(calls));
    let response = router
        .oneshot(request(method, "", CREATE, None))
        .await
        .unwrap();
    assert_eq!(hooks.calls().failures, 1);
    assert_eq!(hooks.calls().headers, 1);
    assert_eq!(response.headers().get("x-hook").unwrap(), "ran");
    assert_ne!(
        response
            .headers()
            .get("content-length")
            .and_then(|value| value.to_str().ok()),
        Some("1")
    );
    let body = payload(response, StatusCode::FORBIDDEN).await;
    assert_error(&body, "permission_error", "403", &JsonValue::Null);
    assert_eq!(body.pointer("/error/message").unwrap(), "policy");
}

#[tokio::test]
async fn bounded_post_body() {
    let mut config = empty_config();
    // The size layer truncates this fractional MiB limit to two bytes.
    config.sections.request_size_limit.max_request_size_mb = Some(0.000_002_f64);
    let state = state_for(&config);
    let recorder = Arc::new(Recorder::default());
    let calls = EvalCallRoute::new(None, Arc::new(Policy), None);
    let router = routes(&state, Arc::<Recorder>::clone(&recorder), Arc::new(calls));
    let mut over = request(Method::POST, "", "{} ", None);
    over.extensions_mut().insert(Arc::clone(&state));
    let response = router.clone().oneshot(over).await.unwrap();
    let body = payload(response, StatusCode::PAYLOAD_TOO_LARGE).await;
    assert_error(
        &body,
        "invalid_request_error",
        "request_too_large",
        &JsonValue::from("body"),
    );
    assert!(recorder.0.lock().unwrap().is_none());
    let mut at_limit = request(Method::POST, "", "{}", None);
    at_limit.extensions_mut().insert(state);
    let accepted = router.oneshot(at_limit).await.unwrap();
    assert_eq!(accepted.status(), StatusCode::CONFLICT);
    assert!(recorder.0.lock().unwrap().is_some());
    let interrupted = stream::once(async { Err::<Bytes, _>(io::Error::other("broken")) });
    let broken = create_data(Body::from_stream(interrupted), 2)
        .await
        .unwrap_err();
    assert_eq!(broken.status(), StatusCode::BAD_REQUEST);
}

#[rstest]
#[case::create(Method::POST)]
#[case::list(Method::GET)]
#[tokio::test]
async fn pre_call_rate_limit(#[case] method: Method) {
    let mut limited = rate_limited_failure("slow down");
    let mut headers = HeaderMap::new();
    headers.insert("retry-after", HeaderValue::from_static("17"));
    headers.insert("rate_limit_type", HeaderValue::from_static("requests"));
    headers.insert("x-litellm-priority", HeaderValue::from_static("2"));
    headers.insert("x-litellm-saturation", HeaderValue::from_static("1"));
    headers.insert("reset_at", HeaderValue::from_static("123"));
    limited.headers = Some(headers);
    let failure = PreCallFailure::RateLimited(limited);
    let router = app(Arc::new(Recorder(Mutex::new(None), Some(failure))), None);
    let incoming = request(method, "", CREATE, None);
    let response = router.oneshot(incoming).await.unwrap();
    assert_eq!(response.headers().get("retry-after").unwrap(), "17");
    assert_eq!(
        response.headers().get("rate_limit_type").unwrap(),
        "requests"
    );
    assert_eq!(response.headers().get("x-litellm-priority").unwrap(), "2");
    assert_eq!(response.headers().get("x-litellm-saturation").unwrap(), "1");
    assert_eq!(response.headers().get("reset_at").unwrap(), "123");
    let body = payload(response, StatusCode::TOO_MANY_REQUESTS).await;
    assert_error(&body, "throttling_error", "429", &JsonValue::Null);
    assert_eq!(body.pointer("/error/message").unwrap(), "slow down");
}

#[rstest]
#[case::create(Method::POST)]
#[case::list(Method::GET)]
#[tokio::test]
async fn deployment_lookup_failure(#[case] method: Method) {
    let router = app(admitted(), None);
    let response = router
        .oneshot(request(method, "?model=unknown", CREATE, None))
        .await
        .unwrap();
    let body = payload(response, StatusCode::BAD_REQUEST).await;
    assert_error(&body, "invalid_request_error", "400", &JsonValue::Null);
    let detail = body
        .pointer("/error/provider_specific_fields/error")
        .unwrap();
    assert_eq!(body.pointer("/error/message"), Some(detail));
    assert!(detail.as_str().unwrap().contains("/evals/{eval_id}/runs"));
}

#[tokio::test]
async fn bad_model_from_pre_call() {
    let router = app(admitted(), None);
    let incoming = request(Method::POST, "", r#"{"model":42}"#, None);
    let response = router.oneshot(incoming).await.unwrap();
    let body = payload(response, StatusCode::BAD_REQUEST).await;
    assert_eq!(body.pointer("/error/param").unwrap(), "model");
    assert_eq!(body.pointer("/error/code").unwrap(), "400");
}
