use std::net::SocketAddr;
use std::sync::Arc;
use std::sync::atomic::Ordering;
use std::time::Duration;

use axum::Router;
use axum::http::{Method, StatusCode};
use betterlite_config::sections::settings::JsonValue;
use betterlite_core::api::request_destination::model::ModelDefaults;
use betterlite_core::api::response_id_codecs::response::build_response_id;
use betterlite_http_fixture::reply::reply;
use betterlite_http_fixture::request::Request as SentRequest;
use betterlite_http_fixture::server::{Serving, serve, serve_each};
use betterlite_openai::openai_base_config::Object as JsonMap;
use betterlite_server_base::auth_context::testing::caller_through_key_stage;
use rstest::rstest;
use scopeguard::guard;
use tokio::sync::Notify;
use tokio::task::yield_now;
use tokio::time::{sleep, timeout};

use super::harness::{
    Answer, CANCEL_BODY, DELETE_REJECTED, GET_BODY, PROVIDER_BUSY, config, error_member,
    no_cache_store, provider_request, read_state, routed_state, router_for, send,
};
use super::hook_cases::{Stall, StalledHooks, install_v3_limiter, refusal, register_logger};
use crate::api::responses_read_routes::processor::{ResponsesProcessor, ServerProcessor};
use crate::app::inference::handler_hooks::tests::{PausedFailure, WritingHooks};
use crate::app::inference::success_logging::tests::scripted::ScriptedHooks;
use crate::auth::auth_identity::AuthContext;
use crate::auth::auth_key_lookup::tests::master_caller;
use crate::guardrails::callback_caps::errors::ProxyHookError;
use crate::proxy_logging::state::callbacks::install_hooks_service;
use crate::proxy_logging::testing::RecordingProxyHooks;
use crate::routes::chat::call_hooks::tests::drain_tasks;
use crate::state::ServerState;

// the provider's own header and a rate limit header, each with a value no other fixture uses
const PROVIDER_HEADERS: [(&str, &str); 3] = [
    ("content-type", "application/json"),
    ("x-request-id", "req-upstream"),
    ("x-ratelimit-remaining-requests", "3"),
];
const FAILED: &str =
    r#"{"error":{"message":"upstream broke","type":"server_error","param":null,"code":null}}"#;
const SERVED_BODY: &str = r#"{"id":"resp_plain","model":"served-model","object":"response","created_at":3,"status":"completed","output":[]}"#;
const BACKGROUND_BODY: &str = r#"{"id":"resp_bg","model":"gpt-4o-mini","object":"response","created_at":4,"status":"completed","background":true,"output":[],"usage":{"input_tokens":1000,"output_tokens":500,"total_tokens":1500}}"#;
const NO_RETRIES: &str = "  num_retries: 0\n";

// two groups, each with one gpt-4o-mini deployment at its own upstream, under the router settings the case names
fn groups(first: SocketAddr, second: SocketAddr, settings: &str) -> String {
    format!(
        "model_list:\n  - model_name: first-group\n    litellm_params: {{model: openai/gpt-4o-mini, api_base: 'http://{first}/v1', api_key: sk-first}}\n    model_info: {{id: dep-a}}\n  - model_name: second-group\n    litellm_params: {{model: openai/gpt-4o-mini, api_base: 'http://{second}/v1', api_key: sk-second}}\n    model_info: {{id: dep-b}}\ngeneral_settings:\n  master_key: sk-master\n  allow_unmanaged_response_ids: true\nrouter_settings:\n{settings}"
    )
}

// the read routes over an installed router, with no completion_model, so only the body or the id names a model
fn routed(first: SocketAddr, second: SocketAddr, settings: &str) -> (Arc<ServerState>, Router) {
    let server = routed_state(&config(&groups(first, second, settings)));
    let processor: Arc<dyn ResponsesProcessor> = Arc::new(ServerProcessor {
        state: Arc::clone(&server),
    });
    let (state, _recorder) = read_state(
        &server,
        ModelDefaults::default(),
        processor,
        no_cache_store(),
    );
    (server, router_for(state))
}

fn rig(
    first: &Serving<Vec<SentRequest>>,
    second: &Serving<Vec<SentRequest>>,
    settings: &str,
) -> Router {
    routed(first.address, second.address, settings).1
}

fn upstream(answers: &[(&str, &[(&str, &str)], &str)]) -> Serving<Vec<SentRequest>> {
    serve_each(
        answers
            .iter()
            .map(|(status, headers, body)| reply(status, headers, body))
            .collect(),
    )
    .unwrap()
}

fn second_id() -> String {
    build_response_id(Some("openai"), Some("dep-b"), "resp_upstream")
}

async fn read(
    router: &Router,
    method: Method,
    path: &str,
    body: &str,
    caller: &AuthContext,
) -> Answer {
    send(
        router,
        provider_request(method, path, body, caller, "routed-call"),
    )
    .await
}

fn answer_text(answer: &Answer, member: &str) -> Option<String> {
    answer
        .json()
        .get(member)
        .and_then(JsonValue::as_str)
        .map(str::to_owned)
}

// _handle_llm_api_exception answers the provider's headers projected under llm_provider-, the bare rate limit header, and the class's type, null param and status code
#[rstest]
#[case::get(Method::GET, "429 fixture", PROVIDER_BUSY, 429, "throttling_error")]
#[case::delete(
    Method::DELETE,
    "400 fixture",
    DELETE_REJECTED,
    400,
    "invalid_request_error"
)]
#[tokio::test]
async fn router_read_failure_projects_the_provider_headers(
    #[case] method: Method,
    #[case] status_line: &str,
    #[case] body: &str,
    #[case] status: u16,
    #[case] error_type: &str,
) {
    let first = upstream(&[]);
    let second = upstream(&[(status_line, &PROVIDER_HEADERS[..], body)]);
    let router = rig(&first, &second, NO_RETRIES);
    let path = format!("/v1/responses/{}", second_id());
    let answer = read(&router, method.clone(), &path, "{}", &master_caller()).await;
    assert_eq!(answer.status.as_u16(), status);
    let envelope = answer.json();
    assert_eq!(
        error_member(&envelope, "type"),
        JsonValue::String(error_type.to_owned())
    );
    assert_eq!(error_member(&envelope, "param"), JsonValue::Null);
    assert_eq!(
        error_member(&envelope, "code"),
        JsonValue::String(status.to_string())
    );
    assert_eq!(
        answer.header("llm_provider-x-request-id").as_deref(),
        Some("req-upstream")
    );
    assert_eq!(
        answer.header("x-ratelimit-remaining-requests").as_deref(),
        Some("3")
    );
    assert_eq!(
        answer.header("x-litellm-call-id").as_deref(),
        Some("routed-call")
    );
    let sent = second.finish().unwrap();
    let [only] = sent.as_slice() else {
        panic!("the provider saw {} requests", sent.len());
    };
    assert!(only.line.starts_with(method.as_str()), "{}", only.line);
    assert!(first.finish().unwrap().is_empty());
}

// a routed GET or cancel answers the provider's processed headers through get_custom_headers
#[rstest]
#[case::get(Method::GET, "", GET_BODY)]
#[case::cancel(Method::POST, "/cancel", CANCEL_BODY)]
#[tokio::test]
async fn router_read_success_carries_the_provider_headers(
    #[case] method: Method,
    #[case] suffix: &str,
    #[case] body: &str,
) {
    let first = upstream(&[]);
    let second = upstream(&[("200 fixture", &PROVIDER_HEADERS[..], body)]);
    let router = rig(&first, &second, NO_RETRIES);
    let path = format!("/v1/responses/{}{suffix}", second_id());
    let answer = read(&router, method, &path, "{}", &master_caller()).await;
    assert_eq!(answer.status, StatusCode::OK);
    assert_eq!(
        answer.header("llm_provider-x-request-id").as_deref(),
        Some("req-upstream")
    );
    assert_eq!(
        answer.header("x-ratelimit-remaining-requests").as_deref(),
        Some("3")
    );
    assert_eq!(
        answer.header("x-litellm-model-id").as_deref(),
        Some("dep-b")
    );
    assert_eq!(second.finish().unwrap().len(), 1);
    assert!(first.finish().unwrap().is_empty());
}

// the id a routed GET returns names its deployment again, so a follow-up GET without a model reaches the same one
#[tokio::test]
async fn router_returned_id_routes_the_next_read() {
    let first = upstream(&[]);
    let json: &[(&str, &str)] = &[("content-type", "application/json")];
    let second = upstream(&[
        ("200 fixture", json, GET_BODY),
        ("200 fixture", json, GET_BODY),
    ]);
    let router = rig(&first, &second, NO_RETRIES);
    let caller = master_caller();
    let path = format!("/v1/responses/{}", second_id());
    let answered = read(&router, Method::GET, &path, "{}", &caller).await;
    assert_eq!(answered.status, StatusCode::OK);
    let returned = answer_text(&answered, "id").expect("the answer has an id");
    let again = read(
        &router,
        Method::GET,
        &format!("/v1/responses/{returned}"),
        "{}",
        &caller,
    )
    .await;
    assert_eq!(again.status, StatusCode::OK);
    assert_eq!(again.header("x-litellm-model-id").as_deref(), Some("dep-b"));
    let sent = second.finish().unwrap();
    let [_first_read, follow_up] = sent.as_slice() else {
        panic!("the provider saw {} requests", sent.len());
    };
    assert!(
        follow_up.line.starts_with("GET /v1/responses/resp_ok "),
        "{}",
        follow_up.line
    );
    assert!(first.finish().unwrap().is_empty());
}

// num_retries 1 runs the client's group twice, the fallback group retries once and serves, and the served model stays on the answer
#[tokio::test]
async fn router_read_retries_then_falls_back_and_keeps_the_served_model() {
    let json: &[(&str, &str)] = &[("content-type", "application/json")];
    let first = upstream(&[("500 fixture", json, FAILED), ("500 fixture", json, FAILED)]);
    let second = upstream(&[
        ("500 fixture", json, FAILED),
        ("200 fixture", json, SERVED_BODY),
    ]);
    let settings = "  num_retries: 1\n  fallbacks: [{first-group: [second-group]}]\n";
    let router = rig(&first, &second, settings);
    let body = r#"{"model":"first-group"}"#;
    let answer = read(
        &router,
        Method::GET,
        "/v1/responses/resp_plain",
        body,
        &master_caller(),
    )
    .await;
    assert_eq!(answer.status, StatusCode::OK);
    assert_eq!(
        answer_text(&answer, "model").as_deref(),
        Some("served-model")
    );
    assert_eq!(
        answer.header("x-litellm-model-id").as_deref(),
        Some("dep-b")
    );
    assert_eq!(
        answer.header("x-litellm-attempted-fallbacks").as_deref(),
        Some("1")
    );
    assert_eq!(
        answer.header("x-litellm-attempted-retries").as_deref(),
        Some("1")
    );
    assert_eq!(answer.header("x-litellm-max-retries").as_deref(), Some("1"));
    assert_eq!(first.finish().unwrap().len(), 2);
    assert_eq!(second.finish().unwrap().len(), 2);
}

// the during-call hook refuses while the provider still holds the request, so the dropped call hands the route's own logging object back
#[tokio::test]
async fn router_read_refused_mid_call_hands_the_failure_hook_the_routes_logging_state() {
    let first = upstream(&[]);
    let json: &[(&str, &str)] = &[("content-type", "application/json")];
    let held = serve(reply("200 fixture", json, GET_BODY), Duration::from_secs(2)).unwrap();
    let (server, router) = routed(first.address, held.address, NO_RETRIES);
    let hooks = Arc::new(RecordingProxyHooks::default());
    hooks.set_during(Err(ProxyHookError::Http {
        status: 403,
        detail: String::from("refused mid call"),
    }));
    let slow = ScriptedHooks {
        inner: Arc::clone(&hooks),
        during_delay: Duration::from_millis(300),
        guardrail_entry: None,
    };
    install_hooks_service(&server.shared.proxy_logging, Arc::new(slow));
    let path = format!("/v1/responses/{}", second_id());
    let answer = read(&router, Method::GET, &path, "{}", &master_caller()).await;
    assert_eq!(answer.status, StatusCode::FORBIDDEN);
    drain_tasks(&server).await;
    let handed = hooks.failure_logging();
    assert_eq!(handed.len(), 1);
    let details = handed[0].details();
    assert!(details.start_time.is_some());
    // the provider's pre_call stamped the first handoff on the route's state, which the executor's placeholder never had
    assert!(details.first_api_call_start_time.is_some());
    assert!(first.finish().unwrap().is_empty());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn read_hooks_a_refusal_during_attempt_logging_stays_cancellable() {
    let first = upstream(&[]);
    let second = upstream(&[("404 fixture", &PROVIDER_HEADERS, FAILED)]);
    let (server, router) = routed(first.address, second.address, NO_RETRIES);
    let logger = Arc::new(PausedFailure::default());
    register_logger(&server, &logger);
    let _limiter_hook = install_v3_limiter(&server);
    let logging = &server.shared.proxy_logging;
    let limiter = logging.limiter.get().unwrap();
    let _claimed = limiter.stashes.claim(Some("routed-call"));
    let _dynamic = logging.dynamic_stashes.claim(Some("routed-call"));
    let hooks = Arc::new(RecordingProxyHooks::default());
    hooks.set_during(Err(refusal()));
    let writing = WritingHooks {
        inner: Arc::clone(&hooks),
        wait_for_log: Some(Arc::clone(&logger.entered)),
        metadata: JsonMap::new(),
    };
    install_hooks_service(logging, Arc::new(writing));
    let release = guard(&logger.release, Notify::notify_one);
    let request = server.shared.http.tracker.spawn(async move {
        let path = format!("/v1/responses/{}", second_id());
        read(&router, Method::GET, &path, "{}", &master_caller()).await
    });
    timeout(Duration::from_secs(10), async {
        while hooks.calls().during.is_empty() {
            yield_now().await;
        }
        assert!(!logging.dynamic_stashes.is_empty());
        request.abort();
        assert!(matches!(request.await, Err(error) if error.is_cancelled()));
        while !limiter.stashes.is_empty() || !logging.dynamic_stashes.is_empty() {
            yield_now().await;
        }
    })
    .await
    .unwrap();
    drop(release);
    drain_tasks(&server).await;
}

// the refusal comes ready while the provider's 404 holds the proxy failure hook, and the released hook still runs once and answers the 404
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn read_hooks_a_provider_404_beside_a_slow_refusal_logs_one_failure() {
    let first = upstream(&[]);
    let second = upstream(&[("404 fixture", &PROVIDER_HEADERS, FAILED)]);
    let (server, router) = routed(first.address, second.address, NO_RETRIES);
    let logger = Arc::new(PausedFailure::default());
    register_logger(&server, &logger);
    // one release lets the first failure event through, and a second event would stall the drain below
    logger.release.notify_one();
    let hooks = Arc::new(RecordingProxyHooks::default());
    hooks.set_during(Err(refusal()));
    let slow = ScriptedHooks {
        inner: Arc::clone(&hooks),
        during_delay: Duration::from_millis(100),
        guardrail_entry: None,
    };
    let (reached, release) = (Arc::new(Notify::new()), Arc::new(Notify::new()));
    let paused = StalledHooks {
        inner: Arc::new(slow),
        stall: Stall::Failure,
        reached: Arc::clone(&reached),
        release: Arc::clone(&release),
    };
    install_hooks_service(&server.shared.proxy_logging, Arc::new(paused));
    let request = server.shared.http.tracker.spawn(async move {
        let path = format!("/v1/responses/{}", second_id());
        read(&router, Method::GET, &path, "{}", &master_caller()).await
    });
    let limit = Duration::from_secs(10);
    timeout(limit, reached.notified()).await.unwrap();
    // the during hook's 100ms refusal is ready long before the paused failure hook goes on
    sleep(Duration::from_millis(300)).await;
    release.notify_one();
    let answer = timeout(limit, request).await.unwrap().unwrap();
    assert_eq!(answer.status, StatusCode::NOT_FOUND);
    drain_tasks(&server).await;
    assert_eq!(hooks.calls().failures, 1);
    assert_eq!(logger.failures.load(Ordering::Acquire), 1);
    assert!(first.finish().unwrap().is_empty());
}

// an ordinary GET is a management call priced at zero, and the key's allowed region rides on the answer
#[tokio::test]
async fn router_read_answers_the_zero_cost_and_the_key_region() {
    let first = upstream(&[]);
    let json: &[(&str, &str)] = &[("content-type", "application/json")];
    let second = upstream(&[("200 fixture", json, GET_BODY)]);
    let router = rig(&first, &second, NO_RETRIES);
    let caller = caller_through_key_stage(r#"{"allowed_model_region":"eu"}"#);
    let path = format!("/v1/responses/{}", second_id());
    let answer = read(&router, Method::GET, &path, "{}", &caller).await;
    assert_eq!(answer.status, StatusCode::OK);
    assert_eq!(
        answer.header("x-litellm-response-cost").as_deref(),
        Some("0.0")
    );
    assert_eq!(
        answer.header("x-litellm-model-region").as_deref(),
        Some("eu")
    );
    assert_eq!(second.finish().unwrap().len(), 1);
    assert!(first.finish().unwrap().is_empty());
}

// a background response's GET is billed: 1000 input and 500 output gpt-4o-mini tokens cost 0.00045
#[tokio::test]
async fn router_background_read_answers_its_priced_cost() {
    let first = upstream(&[]);
    let json: &[(&str, &str)] = &[("content-type", "application/json")];
    let second = upstream(&[("200 fixture", json, BACKGROUND_BODY)]);
    let router = rig(&first, &second, NO_RETRIES);
    let path = format!("/v1/responses/{}", second_id());
    let answer = read(&router, Method::GET, &path, "{}", &master_caller()).await;
    assert_eq!(answer.status, StatusCode::OK);
    let cost: f64 = answer
        .header("x-litellm-response-cost")
        .expect("the cost header")
        .parse()
        .unwrap();
    assert!(cost > 0.000_449_f64 && cost < 0.000_451_f64, "{cost}");
    assert_eq!(second.finish().unwrap().len(), 1);
    assert!(first.finish().unwrap().is_empty());
}
