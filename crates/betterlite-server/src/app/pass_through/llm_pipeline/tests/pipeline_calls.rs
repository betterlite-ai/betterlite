use std::collections::BTreeMap;
use std::net::SocketAddr;
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

use async_trait::async_trait;
use axum::body::to_bytes;
use axum::http::{HeaderMap, Request};
use betterlite_auth::resolved_key::auth::UserAPIKeyAuth;
use betterlite_config::sections::settings::JsonValue;
use betterlite_core::routes::CallType;
use betterlite_core::routes::hook_call_type::HookCallType;
use betterlite_http_fixture::error::FixtureError;
use betterlite_sdk::router_passthrough::RouterPassthroughCalls;
use betterlite_server_passthrough::passthrough_processor::{
    BaseProcessCall, LlmRequestProcessor as _, ProcessedReply,
};
use indexmap::IndexMap;
use rstest::rstest;
use tokio::task::spawn_blocking;
use tokio::time::sleep;

use super::support::{
    JSON_HEADERS, SSE_HEADERS, budget_exception, configured, installed, key, logging_state, object,
    two_deployments, upstream,
};
use crate::api::llm_api_exception::LlmApiFailure;
use crate::app::inference::router_calls::executors::passthrough_ports;
use crate::app::inference::router_calls::router_calls;
use crate::app::inference::router_completion::tests::state_from;
use crate::app::inference::user_router::UserRouterSource;
use crate::app::pass_through::llm_pipeline::errors::PassthroughFailure;
use crate::app::pass_through::llm_pipeline::hooks::ReplyHooksAdapter;
use crate::app::pass_through::llm_pipeline::pipeline::LlmPipeline;
use crate::app::pass_through::llm_pipeline::pipeline::direct::DirectParts;
use crate::app::pass_through::llm_pipeline::views::RouteViews;
use crate::auth_context::testing::caller_through_key_stage;
use crate::failure_hook::ports::RequestStatus;
use crate::pre_call::failure::{PreCallError, PreCallFailure};
use crate::pre_call::route_type::RouteType;
use crate::pre_call::step_port::{PreCall, PreCallInput, PreCallOutput};
use crate::proxy_logging::state::callbacks::{
    install_hooks_service, install_request_status_writer,
};
use crate::proxy_logging::testing::{RecordingProxyHooks, RecordingStatusWriter};
use crate::state::ServerState;

const ANSWER: &str = r#"{"id":"relayed","choices":[]}"#;
pub(super) const FRAMES: &str = "data: {\"id\":\"one\"}\n\ndata: [DONE]\n\n";
const LOGGING: &str = r#"{"model":"my-model","call_type":"allm_passthrough_route","start_time":"2026-01-01T00:00:00+00:00","litellm_call_id":"call-1","function_id":"","litellm_params":{"model_info":{"id":"logged-model"}}}"#;
// nothing listens on the discard port, so a call that reaches it fails
const DEAD_BASE: &str = "http://127.0.0.1:9/v1";

// the route type, model and version one pre-call step was handed
pub(super) type Seen = (RouteType, Option<String>, Option<String>);

// a pre-call step that waits its delay, points the call at the mock upstream and hands back a fresh logging object, or refuses
pub(super) struct FakePreCall {
    pub(super) api_base: Option<String>,
    pub(super) refusal: bool,
    pub(super) delay: Duration,
    pub(super) seen: Mutex<Vec<Seen>>,
}

#[async_trait]
impl PreCall<UserAPIKeyAuth> for FakePreCall {
    async fn pre_call(
        &self,
        input: PreCallInput<'_, UserAPIKeyAuth>,
    ) -> Result<PreCallOutput, PreCallError> {
        sleep(self.delay).await;
        let seen = (
            input.route_type,
            input.model.map(str::to_owned),
            input.version.map(str::to_owned),
        );
        self.seen
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .push(seen);
        let mut data = input.data;
        if let Some(base) = &self.api_base {
            data.insert("api_base".to_owned(), JsonValue::from(base.as_str()));
        }
        if self.refusal {
            data.insert(
                "litellm_call_id".to_owned(),
                JsonValue::from("call-refused"),
            );
            return Err(PreCallError {
                failure: PreCallFailure::Proxy(Box::new(budget_exception())),
                data,
            });
        }
        Ok(PreCallOutput {
            data,
            logging: logging_state(LOGGING),
        })
    }
}

pub(super) fn pre_call(api_base: Option<String>, refusal: bool) -> Arc<FakePreCall> {
    Arc::new(FakePreCall {
        api_base,
        refusal,
        delay: Duration::ZERO,
        seen: Mutex::new(Vec::new()),
    })
}

pub(super) fn pipeline(state: &Arc<ServerState>, step: &Arc<FakePreCall>) -> LlmPipeline {
    let calls = router_calls(state).unwrap();
    LlmPipeline {
        state: Arc::clone(state),
        pre_call: Arc::<FakePreCall>::clone(step),
        router: Arc::new(RouterPassthroughCalls {
            generic: calls.generic,
        }),
        views: Arc::new(RouteViews {
            views: Arc::clone(&state.shared.router_views),
        }),
        direct: Arc::new(DirectParts {
            http: state.shared.http.clone(),
            environment: BTreeMap::new(),
            ports: passthrough_ports(state).unwrap(),
            success: None,
        }),
        hooks: Arc::new(ReplyHooksAdapter {
            proxy_logging: Arc::clone(&state.shared.proxy_logging),
        }),
        users: Arc::new(UserRouterSource {
            state: Arc::clone(state),
        }),
    }
}

// a configured server with no router installed, so the route goes to the SDK call
fn direct_state() -> Arc<ServerState> {
    let dead = SocketAddr::from(([127, 0, 0, 1], 9));
    configured(&two_deployments(dead, dead))
}

fn record(text: &str) -> IndexMap<String, JsonValue> {
    object(text).into_iter().collect()
}

// a vLLM pass-through call the pre-call step has to point at the upstream
pub(super) fn direct_record(stream: bool) -> IndexMap<String, JsonValue> {
    let mut fields = record(
        r#"{
            "method": "POST",
            "endpoint": "chat/completions",
            "model": "my-model",
            "custom_llm_provider": "vllm",
            "json": {"messages": []}
        }"#,
    );
    fields.insert(
        "api_base".to_owned(),
        JsonValue::String(DEAD_BASE.to_owned()),
    );
    fields.insert("stream".to_owned(), JsonValue::Bool(stream));
    fields
}

pub(super) async fn processed(
    pipeline: &LlmPipeline,
    fields: &IndexMap<String, JsonValue>,
    model: Option<&str>,
) -> Result<ProcessedReply, PassthroughFailure> {
    processed_for(pipeline, fields, model, &key()).await
}

async fn processed_for(
    pipeline: &LlmPipeline,
    fields: &IndexMap<String, JsonValue>,
    model: Option<&str>,
    caller: &UserAPIKeyAuth,
) -> Result<ProcessedReply, PassthroughFailure> {
    let (request, ()) = Request::builder()
        .uri("/vllm/chat/completions")
        .body(())
        .unwrap()
        .into_parts();
    let response_headers = HeaderMap::new();
    let router: Option<&()> = None;
    let call = BaseProcessCall {
        record: fields,
        request: &request,
        response_headers: &response_headers,
        key: caller,
        router,
        model,
        route_type: "allm_passthrough_route",
    };
    pipeline.base_process_llm_request(call).await
}

#[tokio::test]
async fn pipeline_runs_the_pre_call_step_first_and_routes_on_its_data() {
    let served = upstream("200 OK", &JSON_HEADERS, ANSWER);
    let state = direct_state();
    let hooks = Arc::new(RecordingProxyHooks::default());
    let proxy_logging = &state.shared.proxy_logging;
    install_hooks_service(proxy_logging, Arc::<RecordingProxyHooks>::clone(&hooks));
    let statuses = Arc::new(RecordingStatusWriter::default());
    let writer = Arc::<RecordingStatusWriter>::clone(&statuses);
    install_request_status_writer(proxy_logging, writer);
    let step = pre_call(Some(format!("http://{}/v1", served.address)), false);
    let built = pipeline(&state, &step);
    let reply = processed(&built, &direct_record(false), Some("separate-model")).await;
    let Ok(ProcessedReply::Upstream(answer)) = reply else {
        panic!("a plain JSON reply with no guardrail is no upstream reply");
    };
    assert_eq!(answer.status, 200);
    assert_eq!(answer.body, ANSWER.as_bytes());
    assert_eq!(answer.headers["x-litellm-call-id"], "call-1");
    let version = env!("CARGO_PKG_VERSION").to_owned();
    let handed = (
        RouteType::LlmPassthroughRoute,
        Some("separate-model".to_owned()),
        Some(version),
    );
    assert_eq!(*step.seen.lock().unwrap(), vec![handed]);
    let calls = hooks.calls();
    let during = vec![HookCallType::Known(CallType::AllmPassthroughRoute)];
    assert_eq!(calls.during, during);
    assert_eq!((calls.successes, calls.headers), (1, 1));
    let success = ("call-1".to_owned(), RequestStatus::Success);
    assert_eq!(statuses.statuses(), vec![success]);
    let sent = served.finish().unwrap();
    assert!(
        sent.line.starts_with("POST /v1/chat/completions"),
        "{}",
        sent.line
    );
}

#[tokio::test]
async fn pipeline_a_streaming_request_answers_the_relayed_stream() {
    let served = upstream("200 OK", &SSE_HEADERS, FRAMES);
    let state = direct_state();
    let step = pre_call(Some(format!("http://{}/v1", served.address)), false);
    let reply = processed(&pipeline(&state, &step), &direct_record(true), None).await;
    let Ok(ProcessedReply::Streaming(answer)) = reply else {
        panic!("a streaming request is no streaming reply");
    };
    assert_eq!(answer.headers()["x-litellm-call-id"], "call-1");
    let body = to_bytes(answer.into_body(), usize::MAX).await.unwrap();
    assert_eq!(body, FRAMES.as_bytes());
}

#[tokio::test]
async fn pipeline_user_config_refusal_reaches_no_upstream() {
    let primary = upstream("200 OK", &JSON_HEADERS, ANSWER);
    let backup = upstream("200 OK", &JSON_HEADERS, ANSWER);
    let state = installed(&two_deployments(primary.address, backup.address));
    let step = pre_call(None, false);
    let fields = record(
        r#"{
            "method": "POST",
            "endpoint": "chat/completions",
            "model": "primary",
            "json": {"model": "primary", "messages": []},
            "user_config": []
        }"#,
    );
    let Err(failure) = processed(&pipeline(&state, &step), &fields, None).await else {
        panic!("a user_config that is no object is refused");
    };
    let LlmApiFailure::Other(plain) = failure.kind else {
        panic!("the refusal is a plain failure");
    };
    assert_eq!(plain.status, Some(400));
    assert_eq!(plain.param.as_deref(), Some("user_config"));
    let answered = spawn_blocking(move || (primary.finish(), backup.finish()))
        .await
        .unwrap();
    assert!(matches!(answered.0, Err(FixtureError::NoRequest)));
    assert!(matches!(answered.1, Err(FixtureError::NoRequest)));
}

#[tokio::test]
async fn pipeline_reaches_the_router_while_one_is_installed() {
    let primary = upstream("200 OK", &JSON_HEADERS, ANSWER);
    let backup = upstream("200 OK", &JSON_HEADERS, ANSWER);
    let state = installed(&two_deployments(primary.address, backup.address));
    let step = pre_call(None, false);
    let fields = record(
        r#"{
            "method": "POST",
            "endpoint": "chat/completions",
            "model": "primary",
            "json": {"model": "primary", "messages": []}
        }"#,
    );
    let reply = processed(&pipeline(&state, &step), &fields, None).await;
    let Ok(ProcessedReply::Upstream(answer)) = reply else {
        panic!("the router's whole reply is no upstream reply");
    };
    assert_eq!(answer.status, 200);
    assert_eq!(answer.body, ANSWER.as_bytes());
    let sent = primary.finish().unwrap();
    assert!(sent.body.contains("primary-model"), "{}", sent.body);
}

#[tokio::test]
async fn pipeline_a_refused_pre_call_fails_with_the_data_it_reached() {
    let state = direct_state();
    let step = pre_call(None, true);
    let reply = processed(&pipeline(&state, &step), &direct_record(false), None).await;
    let Err(failure) = reply else {
        panic!("a refused pre-call step answered");
    };
    assert!(matches!(failure.kind, LlmApiFailure::Proxy(_)));
    let context = failure.context;
    assert_eq!(context.call_id.as_deref(), Some("call-refused"));
    assert_eq!(
        context.data.get("model"),
        Some(&JsonValue::String("my-model".to_owned()))
    );
    assert_eq!(context.model_id, None);
}

#[tokio::test]
async fn pipeline_an_upstream_error_carries_the_call_id_model_id_and_version() {
    let served = upstream(
        "429 Too Many Requests",
        &JSON_HEADERS,
        r#"{"error":"slow down"}"#,
    );
    let state = direct_state();
    let step = pre_call(Some(format!("http://{}/v1", served.address)), false);
    let reply = processed(&pipeline(&state, &step), &direct_record(false), None).await;
    let Err(failure) = reply else {
        panic!("an upstream 429 answered");
    };
    let LlmApiFailure::Upstream { status, .. } = failure.kind else {
        panic!("an upstream status is no upstream failure");
    };
    assert_eq!(status, 429);
    let context = failure.context;
    assert_eq!(context.call_id.as_deref(), Some("call-1"));
    assert_eq!(context.model_id.as_deref(), Some("logged-model"));
    assert_eq!(context.version.as_deref(), Some(env!("CARGO_PKG_VERSION")));
}

fn gigachat_record() -> IndexMap<String, JsonValue> {
    let config = r#"{"num_retries":0,"fallbacks":[{"primary":["backup"]}],"model_list":[
        {"model_name":"primary","litellm_params":{"model":"gigachat/GigaChat-2"}},
        {"model_name":"backup","litellm_params":{"model":"hosted_vllm/second","api_key":"backup-only"}}
    ]}"#;
    record(&format!(
        r#"{{
        "method":"POST","endpoint":"chat/completions","model":"primary","custom_llm_provider":"gigachat",
        "user_config":{config},"json":{{"model":"primary","messages":[],"user_config":{config}}}
    }}"#
    ))
}

#[rstest]
#[case::denied(
    "enforce_fallback_model_access: true, enforce_fallback_budget: false",
    r#"{"api_key":"fixture","models":["primary"]}"#,
    false
)]
#[case::spent(
    "enforce_fallback_budget: true",
    r#"{"api_key":"fixture","max_budget":1,"spend":2}"#,
    false
)]
#[case::allowed(
    "enforce_fallback_model_access: true",
    r#"{"api_key":"fixture","models":["primary","backup"]}"#,
    true
)]
#[tokio::test]
async fn gigachat_protects_fallback(
    #[case] settings: &str,
    #[case] auth: &str,
    #[case] allowed: bool,
) {
    let primary = upstream("500 fixture", &JSON_HEADERS, r#"{"error":"unavailable"}"#);
    let backup = upstream("200 OK", &JSON_HEADERS, ANSWER);
    let state = gigachat_state(settings, primary.address, backup.address);
    let built = pipeline(&state, &pre_call(None, false));
    let caller = caller_through_key_stage(auth)
        .principal
        .source_key
        .0
        .unwrap();
    let result = processed_for(&built, &gigachat_record(), None, &caller).await;
    let (first, second) = spawn_blocking(move || (primary.finish(), backup.finish()))
        .await
        .unwrap();
    assert_public_config(&first.unwrap().body);
    if allowed {
        assert!(matches!(result, Ok(ProcessedReply::Upstream(_))));
        assert!(
            second
                .unwrap()
                .head
                .to_ascii_lowercase()
                .contains("bearer backup-only")
        );
    } else {
        assert!(result.is_err());
        assert!(matches!(second, Err(FixtureError::NoRequest)));
    }
}

fn gigachat_state(settings: &str, primary: SocketAddr, backup: SocketAddr) -> Arc<ServerState> {
    let variables = BTreeMap::from([
        ("GIGACHAT_API_BASE".to_owned(), format!("http://{primary}")),
        ("GIGACHAT_ACCESS_TOKEN".to_owned(), "fixture".to_owned()),
        (
            "HOSTED_VLLM_API_BASE".to_owned(),
            format!("http://{backup}/v1"),
        ),
    ]);
    state_from(&format!("general_settings: {{{settings}}}"), &variables)
}

fn assert_public_config(body: &str) {
    assert!(!body.contains("backup-only"));
    let wire: JsonValue = serde_json::from_str(body).unwrap();
    let params = wire
        .pointer("/user_config/model_list/1/litellm_params")
        .unwrap();
    assert!(params.get("api_key").is_none());
    assert_eq!(
        params.get("model").and_then(JsonValue::as_str),
        Some("hosted_vllm/second")
    );
}
