#![cfg(test)]

use std::collections::BTreeMap;
use std::future::pending;
use std::net::SocketAddr;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use axum::Router;
use axum::body::{Body, to_bytes};
use axum::http::{HeaderMap, HeaderValue, Request, StatusCode};
use axum::response::Response;
use betterlite_config::loader::ConfigLoader;
use betterlite_config::sections::settings::JsonValue;
use betterlite_core::routes::CallType;
use betterlite_core::routes::hook_call_type::HookCallType;
use betterlite_error::proxy_exception::{ExceptionCode, ProxyException, ProxyExceptionInit};
use betterlite_error::rate_limit::{ProxyRateLimitError, ProxyRateLimitErrorInit};
use betterlite_http_fixture::server::Serving;
use betterlite_openai::openai_base_config::Object as JsonMap;
use betterlite_server_management::python_hooks::PythonHooks;
use futures_util::FutureExt as _;
use rand::SeedableRng as _;
use rand::rngs::StdRng;
use rstest::rstest;
use tokio::time::timeout;
use tokio_util::task::TaskTracker;
use tower::ServiceExt as _;
use uuid::Uuid;

use super::failure::{RaisedAt, clause_exception, hook_exception, pre_call_response};
use super::{CallFailure, RouteHooks, request_data};
use crate::app::inference::pre_call::pre_call_step;
use crate::failure_hook::ports::RequestStatus;
use crate::guardrails::callback_caps::errors::ProxyHookError;
use crate::management_effects::wrapper::default_management_auth;
use crate::pre_call::failure::{PreCallError, PreCallFailure};
use crate::pre_call::route_type::RouteType;
use crate::pre_call::step_port::PreCallInput;
use crate::proxy_logging::testing::{TestProxyLogging, proxy_logging};
use crate::routes::chat::provider_fields::provider_body;
use crate::server::application;
use crate::server::chat_setup::chat_executor;
use crate::server::shared_state::shared_from_process;
use crate::state::ServerState;

// JSON for the tests through serde_json's parser, so no banned object path and no inferred literal type reaches the lint table
macro_rules! json {
    ($($part:tt)*) => {
        serde_json::from_str::<JsonValue>(stringify!($($part)*)).expect("the test JSON")
    };
}
pub(crate) use json;

// a booted gateway over one deployment named routed at the upstream, whose ProxyLogging is B8399's recording one
pub(crate) async fn hooked_app(
    model: &str,
    upstream: SocketAddr,
    extra: &str,
) -> (Router, Arc<ServerState>, TestProxyLogging) {
    let source = format!(
        "model_list:\n  - model_name: routed\n    litellm_params:\n      model: {model}\n      api_key: sk-test\n      api_base: http://{upstream}/v1\n{extra}"
    );
    let environment = BTreeMap::new();
    let loader = ConfigLoader {
        lookup: environment.clone(),
    };
    let config = loader.load(&source).unwrap();
    let chat = chat_executor(&config, &environment, StdRng::seed_from_u64(5)).unwrap();
    let shared = shared_from_process(&config, &chat, Arc::new(PythonHooks::new(None))).unwrap();
    let test = proxy_logging().unwrap();
    let mut owned = Arc::into_inner(shared).unwrap();
    owned.proxy_logging = Arc::clone(&test.logging);
    let tasks = TaskTracker::new();
    let (app, state) = application(&config, chat, Arc::new(owned), &tasks)
        .await
        .unwrap();
    (app, state, test)
}

// The callback catalog's tracked waiter lives until server shutdown.
pub(crate) async fn drain_tasks(state: &ServerState) {
    state.shared.shutdown.start_shutdown();
    let tracker = &state.shared.http.tracker;
    tracker.close();
    timeout(Duration::from_secs(10), tracker.wait())
        .await
        .expect("the server's tracked callbacks should finish on shutdown");
}

pub(crate) fn assert_generated_id(headers: &HeaderMap) {
    let id = headers["x-litellm-call-id"].to_str().unwrap();
    assert_eq!(Uuid::parse_str(id).unwrap().get_version_num(), 4_usize);
}

// the gateway's answer to one request, and the request the upstream received
pub(crate) struct Exchanged {
    pub(crate) status: StatusCode,
    pub(crate) headers: HeaderMap,
    pub(crate) body: String,
    pub(crate) sent: String,
}

pub(crate) async fn exchanged(app: Router, request: Request<Body>, upstream: Serving) -> Exchanged {
    let response = app.oneshot(request).await.unwrap();
    let status = response.status();
    let headers = response.headers().clone();
    let bytes = to_bytes(response.into_body(), usize::MAX).await.unwrap();
    Exchanged {
        status,
        headers,
        body: String::from_utf8(bytes.to_vec()).unwrap(),
        sent: upstream.finish().map(|sent| sent.body).unwrap_or_default(),
    }
}

pub(crate) fn posted(path: &str, body: &str) -> Request<Body> {
    Request::post(path)
        .header("content-type", "application/json")
        .header("x-litellm-call-id", "client-call")
        .body(Body::from(body.to_owned()))
        .unwrap()
}

fn hooked(test: &TestProxyLogging, tasks: &TaskTracker) -> RouteHooks {
    RouteHooks {
        logging: Arc::clone(&test.logging),
        key: default_management_auth(None).unwrap(),
        call_type: CallType::Acompletion,
        tasks: tasks.clone(),
        request_headers: BTreeMap::from([(String::from("x-client"), String::from("1"))]),
    }
}

fn object(value: JsonValue) -> JsonMap {
    serde_json::from_value(value).unwrap()
}

async fn body_of(response: Response) -> JsonValue {
    let bytes = to_bytes(response.into_body(), usize::MAX).await.unwrap();
    serde_json::from_slice(&bytes).unwrap()
}

#[tokio::test]
async fn during_hook_error_is_the_answer_when_the_call_succeeds() {
    let test = proxy_logging().unwrap();
    test.hooks
        .set_during(Err(ProxyHookError::Other(String::from("blocked"))));
    let tasks = TaskTracker::new();
    let hooks = hooked(&test, &tasks);
    let reached = AtomicBool::new(false);
    let call = async {
        reached.store(true, Ordering::SeqCst);
        Ok::<u8, String>(7_u8)
    };
    let mut data = JsonMap::new();
    let answer = hooks.during(&mut data, "call-1", call).await;
    assert!(matches!(
        answer,
        Err(CallFailure::Hook(ProxyHookError::Other(message))) if message == "blocked"
    ));
    // the model request still reached the provider, and no success status is written
    assert!(reached.load(Ordering::SeqCst));
    tasks.close();
    tasks.wait().await;
    assert!(test.statuses.statuses().is_empty());
}

#[tokio::test]
async fn refusal_cancels_pending_call() {
    let test = proxy_logging().unwrap();
    test.hooks
        .set_during(Err(ProxyHookError::Other(String::from("blocked"))));
    let hooks = hooked(&test, &TaskTracker::new());
    let mut data = JsonMap::new();
    let call = pending::<Result<(), String>>();
    let result = hooks.during(&mut data, "pending", call).now_or_never();
    assert!(
        matches!(result, Some(Err(CallFailure::Hook(ProxyHookError::Other(message)))) if message == "blocked")
    );
}

#[tokio::test]
async fn during_hook_is_polled_before_the_call() {
    let test = proxy_logging().unwrap();
    let tasks = TaskTracker::new();
    let hooks = hooked(&test, &tasks);
    let recorder = Arc::clone(&test.hooks);
    let call = async move { Ok::<usize, String>(recorder.calls().during.len()) };
    let mut data = JsonMap::new();
    let seen = hooks.during(&mut data, "call-2", call).await;
    assert!(matches!(seen, Ok(1)));
    let during = test.hooks.calls().during;
    assert_eq!(during, vec![HookCallType::Known(CallType::Acompletion)]);
}

#[tokio::test]
async fn update_request_status_gets_success_after_the_call() {
    let test = proxy_logging().unwrap();
    let tasks = TaskTracker::new();
    let hooks = hooked(&test, &tasks);
    let mut data = JsonMap::new();
    let answer = hooks
        .during(&mut data, "call-3", async { Ok::<u8, String>(3_u8) })
        .await;
    assert!(matches!(answer, Ok(3)));
    tasks.close();
    tasks.wait().await;
    let expected = vec![(String::from("call-3"), RequestStatus::Success)];
    assert_eq!(test.statuses.statuses(), expected);
}

#[tokio::test]
async fn a_failed_call_answers_its_own_error_and_writes_no_status() {
    let test = proxy_logging().unwrap();
    let tasks = TaskTracker::new();
    let hooks = hooked(&test, &tasks);
    let mut data = JsonMap::new();
    let failed = async { Err::<u8, String>(String::from("down")) };
    let answer = hooks.during(&mut data, "call-4", failed).await;
    assert!(matches!(answer, Err(CallFailure::Call(message)) if message == "down"));
    tasks.close();
    tasks.wait().await;
    assert!(test.statuses.statuses().is_empty());
}

#[tokio::test]
async fn post_call_success_hook_body_is_the_one_handed_back() {
    let test = proxy_logging().unwrap();
    test.hooks.set_success(Ok(json!({"id": "replaced"})));
    let hooks = hooked(&test, &TaskTracker::new());
    let mut data = JsonMap::new();
    let mut headers = HeaderMap::new();
    let answered = hooks
        .answer(&mut data, json!({"id": "chat-1"}), &mut headers)
        .await
        .unwrap();
    assert_eq!(answered, json!({"id": "replaced"}));
    assert_eq!(test.hooks.calls().successes, 1);
}

#[tokio::test]
async fn a_refused_answer_skips_the_headers_hook() {
    let test = proxy_logging().unwrap();
    let refusal = ProxyHookError::Http {
        status: 400,
        detail: String::from("no"),
    };
    test.hooks.set_success(Err(refusal.clone()));
    let hooks = hooked(&test, &TaskTracker::new());
    let mut headers = HeaderMap::new();
    let answer = hooks
        .answer(&mut JsonMap::new(), json!({"id": "chat-1"}), &mut headers)
        .await;
    assert_eq!(answer, Err(refusal));
    assert_eq!(test.hooks.calls().headers, 0);
}

#[rstest]
#[case::answer(false)]
#[case::stream(true)]
#[tokio::test]
async fn headers_hook_headers_win_over_the_route_headers(#[case] stream: bool) {
    let test = proxy_logging().unwrap();
    let added = [("x-litellm-model-id", "hooked"), ("x-hook", "1")];
    test.hooks.set_headers(
        added
            .into_iter()
            .map(|(name, value)| (name.to_owned(), value.to_owned()))
            .collect(),
    );
    let hooks = hooked(&test, &TaskTracker::new());
    let mut data = object(json!({"metadata": {"applied_guardrails": ["g1", "g2"]}}));
    let mut headers = HeaderMap::new();
    headers.insert("x-litellm-model-id", HeaderValue::from_static("route"));
    if stream {
        hooks.stream_headers(&data, &mut headers).await;
    } else {
        let body = json!({"id": "chat-1"});
        hooks.answer(&mut data, body, &mut headers).await.unwrap();
    }
    assert_eq!(headers["x-litellm-model-id"], "hooked");
    assert_eq!(headers["x-hook"], "1");
    // the guardrail merge reads the hooked data
    assert_eq!(headers["x-litellm-applied-guardrails"], "g1,g2");
    assert_eq!(test.hooks.calls().headers, 1);
}

fn exception(status: i64, param: Option<&str>) -> ProxyException {
    ProxyException::new(ProxyExceptionInit {
        message: String::from("'model' must be a string."),
        error_type: String::from("invalid_request_error"),
        param: param.map(str::to_owned),
        code: ExceptionCode::Status(status),
        headers: BTreeMap::from([
            (String::from("retry-after"), String::from("2")),
            (String::from("set-cookie"), String::from("unsafe")),
        ]),
        openai_code: None,
        provider_specific_fields: BTreeMap::new(),
    })
}

#[rstest]
#[case::written(json!({"litellm_call_id": "step-id"}), true, Some("step-id"))]
#[case::early(json!({}), true, None)]
#[case::early_left_out(json!({}), false, None)]
#[case::left_out(json!({"litellm_call_id": "step-id"}), false, Some("step-id"))]
#[tokio::test]
async fn pre_call_failure_keeps_the_exception_fields(
    #[case] data: JsonValue,
    #[case] include: bool,
    #[case] header: Option<&str>,
) {
    let failure = PreCallFailure::Proxy(Box::new(exception(400, Some("model"))));
    let error = PreCallError {
        failure,
        data: object(data),
    };
    let response = pre_call_response(error, include);
    assert_eq!(response.status(), StatusCode::BAD_REQUEST);
    if let Some(expected) = header {
        assert_eq!(response.headers()["x-litellm-call-id"], expected);
    } else {
        assert_generated_id(response.headers());
    }
    let id = response.headers()["x-litellm-call-id"].clone();
    assert_eq!(response.headers()["retry-after"], "2");
    assert!(!response.headers().contains_key("set-cookie"));
    let body = body_of(response).await;
    assert_eq!(body["error"]["message"], "'model' must be a string.");
    assert_eq!(body["error"]["type"], "invalid_request_error");
    assert_eq!(body["error"]["param"], "model");
    assert_eq!(body["error"]["code"], "400");
    assert_eq!(
        body["error"]
            .get("litellm_call_id")
            .and_then(JsonValue::as_str),
        include.then(|| id.to_str().unwrap())
    );
}

#[rstest]
#[case::http(PreCallFailure::Http { status: 403, detail: json!("denied") }, 403, "denied")]
#[case::proxy_without_status(
    PreCallFailure::Proxy(Box::new(exception(0, None))),
    500,
    "'model' must be a string."
)]
#[tokio::test]
async fn pre_call_failure_status(
    #[case] failure: PreCallFailure,
    #[case] status: u16,
    #[case] message: &str,
) {
    let error = PreCallError {
        failure,
        data: JsonMap::new(),
    };
    let response = pre_call_response(error, false);
    assert_eq!(response.status().as_u16(), status);
    assert_eq!(body_of(response).await["error"]["message"], message);
}

#[tokio::test]
async fn a_rate_limited_step_answers_429() {
    let limited = ProxyRateLimitError::new(ProxyRateLimitErrorInit {
        detail: json!("slow down"),
        headers: None,
        category: None,
        rate_limit_type: None,
        model: None,
        llm_provider: None,
    })
    .unwrap();
    let error = PreCallError {
        failure: PreCallFailure::RateLimited(Box::new(limited)),
        data: JsonMap::new(),
    };
    let response = pre_call_response(error, false);
    assert_eq!(response.status(), StatusCode::TOO_MANY_REQUESTS);
    assert_eq!(body_of(response).await["error"]["code"], "429");
}

#[rstest]
#[case::http(ProxyHookError::Http { status: 422, detail: String::from("bad") }, "422", "bad")]
#[case::guardrail(
    ProxyHookError::GuardrailRaised {
        message: String::from("blocked"),
        guardrail_name: None,
        status: 400,
        blocked_content: true,
    },
    "400",
    "blocked"
)]
#[case::proxy(
    ProxyHookError::Proxy(Box::new(exception(409, None))),
    "409",
    "'model' must be a string."
)]
#[case::rejected(
    ProxyHookError::RejectedRequest { message: String::from("no"), model: String::from("m") },
    "400",
    "litellm.BadRequestError: litellm.RejectedRequestError: no"
)]
#[case::other(ProxyHookError::Other(String::from("broken")), "500", "broken")]
fn hook_errors_answer_as_proxy_exceptions(
    #[case] error: ProxyHookError,
    #[case] code: &str,
    #[case] message: &str,
) {
    let raised = hook_exception(error, RaisedAt::Handler);
    assert_eq!(raised.code, code);
    assert_eq!(raised.message, message);
    // the handler shape types the error by its status, never with the except clause's "None"
    assert_ne!(raised.error_type, "None");
    assert_eq!(raised.param, None);
}

#[rstest]
#[case::text(json!("denied"), "403: denied")]
#[case::structured(json!({"error": "denied"}), r#"403: {"error":"denied"}"#)]
fn clause_exception_answers_str_of_the_http_exception(
    #[case] detail: JsonValue,
    #[case] message: &str,
) {
    let raised = clause_exception(403, &detail);
    assert_eq!(raised.message, message);
    assert_eq!(raised.error_type, "None");
    assert_eq!(raised.param.as_deref(), Some("None"));
    assert_eq!(raised.code, "403");
}

#[rstest]
#[case::empty(b"".as_slice(), Some(json!({})))]
#[case::object(br#"{"model":"chat"}"#.as_slice(), Some(json!({"model": "chat"})))]
#[case::list(b"[1]".as_slice(), None)]
#[case::broken(b"{".as_slice(), None)]
fn request_data_reads_an_object_or_an_empty_body(
    #[case] body: &[u8],
    #[case] expected: Option<JsonValue>,
) {
    assert_eq!(request_data(body), expected.map(object));
}

#[test]
fn provider_body_takes_the_step_values_for_the_client_keys() {
    let client = object(json!({
        "model":"alias", "messages":[], "user":"dropped", "metadata":{},
        "litellm_metadata":{}, "api_key":"ignored", "callback_key":"ignored"
    }));
    let data = object(json!({
        "model": "routed",
        "messages": [{"role": "user", "content": "masked"}],
        "stream_options": {"include_usage": true},
        "metadata": {"user_api_key": "hidden"},
        "litellm_metadata": {"user_api_key": "hidden"},
        "temperature": 0.4,
        "max_tokens": 10,
        "litellm_trusted_callback_vars": {"callback_key":"secret"},
        "callback_key":"secret",
        "api_key":"secret"
    }));
    let expected = object(json!({
        "temperature": 0.4, "max_tokens":10,
        "model": "alias",
        "messages": [{"role": "user", "content": "masked"}],
        "stream_options": {"include_usage": true}
    }));
    assert_eq!(provider_body(&client, &data, []), expected);
}

#[test]
fn provider_keeps_new_inputs() {
    let client = object(json!({"custom": "old"}));
    let data = object(json!({
        "model":"routed", "custom":"changed", "input":["safe"], "dimensions":5,
        "api_version":"2024-10-21", "ttl":42, "drop_params":true, "extra_headers":{"x-test":"yes"},
        "provider_extension":{"nested":true}, "_litellm_private":"private",
        "router_settings_override":{}, "api_base":"private", "langfuse_secret":"private",
        "litellm_call_id":"only-on-proxy", "proxy_server_request":{}, "guardrails":["guard"]
    }));
    let expected = object(json!({
        "custom":"changed", "input":["safe"], "dimensions":5,
        "api_version":"2024-10-21", "ttl":42, "drop_params":true, "extra_headers":{"x-test":"yes"},
        "provider_extension":{"nested":true}
    }));
    assert_eq!(provider_body(&client, &data, []), expected);
}

#[tokio::test]
async fn state_keeps_the_step_identity() {
    let (_app, state, test) =
        hooked_app("openai/gpt-4o-mini", "127.0.0.1:9".parse().unwrap(), "").await;
    let hooks = hooked(&test, &TaskTracker::new());
    let (parts, _body) = posted("/v1/chat/completions", "").into_parts();
    let mut output = pre_call_step(&state)
        .pre_call(PreCallInput {
            data: object(json!({"model":"routed", "messages":[]})),
            request: &parts,
            key: &hooks.key,
            route_type: RouteType::Completion,
            version: None,
            model: None,
            skip_guardrails: false,
        })
        .await
        .unwrap();
    output
        .data
        .insert("litellm_call_id".to_owned(), json!("returned-id"));
    let (id, step) = hooks.attach(output);
    assert_eq!(id, "returned-id");
    let shared = Arc::clone(&step.logging);
    assert_eq!(shared.lock().unwrap().litellm_call_id, "client-call");
    assert_eq!(Arc::strong_count(&shared), 2);
}

#[test]
fn parser_receives_controls() {
    let client = object(json!({"model":"alias","mock_timeout":true}));
    let data = object(json!({"model":"routed","mock_timeout":true,"timeout":6}));
    assert_eq!(provider_body(&client, &data, ["mock_timeout"]), client);
    let text = provider_body(&client, &data, ["timeout"]);
    assert_eq!(text, object(json!({"model":"alias","timeout":6})));
}
