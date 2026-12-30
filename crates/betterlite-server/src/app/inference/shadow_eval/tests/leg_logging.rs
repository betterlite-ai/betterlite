#![cfg(test)]

use std::mem;
use std::sync::{Arc, Mutex, PoisonError};

use async_trait::async_trait;
use axum::http::StatusCode;
use betterlite_logging::callback_logger::CallbackLogger;
use betterlite_logging::callback_logger::error::LoggerError;
use betterlite_logging::callback_logger::event::{LoggerEvent, SuccessCall};
use betterlite_logging::logging_privacy::internal::{Forwarding, Origin, forward};
use betterlite_logging::registry::Registration;
use betterlite_logging::registry::identity::CallbackIdentity;
use betterlite_logging::registry::phases::CallbackList;
use betterlite_logging::registry::sink::CallbackSink;
use betterlite_models::decisions::Json;
use betterlite_server_inference::judge_targets::call::JudgeCall;
use betterlite_server_inference::judge_targets::sdk::JudgeSdk as _;
use betterlite_server_inference::shadow_calls::{
    ShadowRouter, ShadowRouterError, ShadowRouterProvider as _,
};
use indexmap::IndexMap;
use rstest::rstest;
use rust_decimal::Decimal;
use tracing::Level;
use uuid::Uuid;

use super::support::{
    ANSWER, CHUNKS, KEY_FAILURE, Reply, SDK_BASES, SERVER_FAILURE, STREAM_TYPE, bare_state, json,
    json_reply, routed_state, upstream,
};
use super::{UNUSED_BASE, judge_call, judge_sdk, shadow_call};
use crate::app::inference::shadow_eval::judges::JudgeBase;
use crate::app::inference::shadow_eval::shadow_routers;
use crate::health_readiness::tests::support::capture_logs;
use crate::routes::chat::call_hooks::tests::drain_tasks;
use crate::state::ServerState;

const BUDGET_RESERVATION: &str = "user_api_key_budget_reservation";
const PUBLIC_MODEL: &str = "openai/gpt-4o";
const BILLED: &str = r#"{"id":"answer","model":"gpt-4o","created":1,"object":"chat.completion","choices":[{"index":0,"message":{"role":"assistant","content":"Hello"},"finish_reason":"stop"}],"usage":{"prompt_tokens":1000,"completion_tokens":500,"total_tokens":1500}}"#;
const LIMITED: &str = r#"{"error":{"message":"Rate limit reached","type":"rate_limit_error"}}"#;

#[derive(Debug)]
struct SuccessDetails {
    call_id: Option<Json>,
    parameter_id: Option<Json>,
    acompletion: Option<Json>,
    api_base: Option<Json>,
    drop_params: Option<Json>,
}

#[derive(Debug)]
enum Delivery {
    Success(Arc<LoggerEvent>, Box<SuccessDetails>),
    Failure(Arc<LoggerEvent>),
    SyncFailure(Arc<LoggerEvent>),
}

#[derive(Default)]
struct Recorder(Mutex<Vec<Delivery>>);

#[async_trait]
impl CallbackLogger for Recorder {
    fn callback_name(&self) -> &'static str {
        "shadow_events"
    }

    fn reads_call_details(&self) -> bool {
        true
    }

    async fn async_log_success_call(
        &self,
        event: Arc<LoggerEvent>,
        call: Arc<SuccessCall>,
    ) -> Result<(), LoggerError> {
        let Some(Json::Object(params)) = call.call_details.get("litellm_params") else {
            panic!("missing callback parameters");
        };
        let details = Box::new(SuccessDetails {
            call_id: call.call_details.get("litellm_call_id").cloned(),
            parameter_id: params.get("litellm_call_id").cloned(),
            acompletion: params.get("acompletion").cloned(),
            api_base: params.get("api_base").cloned(),
            drop_params: params.get("drop_params").cloned(),
        });
        self.0
            .lock()
            .unwrap()
            .push(Delivery::Success(event, details));
        Ok(())
    }

    async fn async_log_failure_event(&self, event: Arc<LoggerEvent>) -> Result<(), LoggerError> {
        self.0.lock().unwrap().push(Delivery::Failure(event));
        Ok(())
    }

    fn log_failure_event(&self, event: &LoggerEvent) -> Result<(), LoggerError> {
        self.0
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .push(Delivery::SyncFailure(Arc::new(event.clone())));
        Ok(())
    }
}

impl Recorder {
    async fn drained(&self, state: &ServerState) -> Vec<Delivery> {
        drain_tasks(state).await;
        mem::take(&mut *self.0.lock().unwrap())
    }
}

// The success wiring and the failure runtime both read the server's registry.
fn record(state: &ServerState) -> Arc<Recorder> {
    let seen = Arc::new(Recorder::default());
    let identity = CallbackIdentity {
        class_name: seen.callback_name().to_owned(),
        attributes: IndexMap::new(),
    };
    let logger: Arc<dyn CallbackLogger> = Arc::<Recorder>::clone(&seen);
    let registration = state.shared.callbacks.write().unwrap().register(
        identity,
        CallbackSink::Logger(logger),
        CallbackList::Callbacks,
    );
    assert_eq!(registration, Registration::Registered);
    seen
}

// the parent request's identity as auth stamped it, with the reservation a detached leg never carries
fn parent_metadata() -> IndexMap<String, Json> {
    IndexMap::from([
        (
            String::from("user_api_key_hash"),
            Json::Text(String::from("hash-parent")),
        ),
        (
            String::from("user_api_key_team_id"),
            Json::Text(String::from("team-a")),
        ),
        (
            String::from("user_api_key_org_id"),
            Json::Text(String::from("org-a")),
        ),
        (
            String::from("user_api_key_user_id"),
            Json::Text(String::from("user-a")),
        ),
        (
            String::from(BUDGET_RESERVATION),
            json(r#"{"reservation_id":"held-parent"}"#),
        ),
    ])
}

fn leg_metadata(origin: Origin) -> IndexMap<String, Json> {
    forward(&parent_metadata(), origin, Forwarding::Detached).unwrap()
}

fn recorded_state(base: &str) -> (Arc<ServerState>, Arc<Recorder>) {
    let state = routed_state(base);
    let seen = record(&state);
    (state, seen)
}

async fn shadow_leg(shadow: &dyn ShadowRouter, model: &str) -> Result<Json, ShadowRouterError> {
    let mut metadata = leg_metadata(Origin::ShadowEvalRouter);
    let mut call = shadow_call(&mut metadata, IndexMap::new());
    call.model = model;
    shadow.acompletion(call).await
}

fn judge_leg(model: &str, fallbacks: Option<Vec<Json>>) -> JudgeCall {
    let mut call = judge_call(model, fallbacks);
    let metadata = leg_metadata(Origin::ShadowEvalJudge);
    call.params
        .insert(String::from("metadata"), Json::Object(metadata));
    call
}

fn assert_forwarded_identity(logged: &LoggerEvent, origin: &str) {
    let payload = &logged.payload;
    assert_eq!(payload.call_type, "acompletion");
    assert!(payload.start_time > Decimal::ZERO);
    assert!(payload.end_time >= payload.start_time);
    let id = Uuid::parse_str(payload.litellm_call_id.as_deref().unwrap()).unwrap();
    assert_eq!(id.get_version_num(), 4_usize);
    let metadata = &logged.litellm_metadata;
    assert_eq!(
        metadata.get("user_api_key_hash"),
        Some(&Json::Text(String::from("hash-parent")))
    );
    assert_eq!(
        metadata.get("user_api_key_team_id"),
        Some(&Json::Text(String::from("team-a")))
    );
    assert_eq!(
        metadata.get("user_api_key_org_id"),
        Some(&Json::Text(String::from("org-a")))
    );
    assert_eq!(
        metadata.get("user_api_key_user_id"),
        Some(&Json::Text(String::from("user-a")))
    );
    assert_eq!(
        metadata.get("internal_call_origin"),
        Some(&Json::Text(origin.to_owned()))
    );
    assert!(!metadata.contains_key(BUDGET_RESERVATION));
}

fn assert_billed<'event>(
    events: &'event [Delivery],
    origin: &str,
    body: &Json,
    dispatch: &str,
) -> &'event SuccessDetails {
    let [Delivery::Success(logged, details)] = events else {
        panic!("expected exactly one success, got {events:?}");
    };
    assert_forwarded_identity(logged, origin);
    assert_eq!(logged.payload.total_tokens, 1500_i64);
    assert!(logged.payload.response_cost > Decimal::ZERO);
    let Json::Object(fields) = body else {
        panic!("expected a chat response");
    };
    let Some(Json::Object(hidden)) = fields.get("_hidden_params") else {
        panic!("the answer must identify the call that was billed");
    };
    let id = logged.payload.litellm_call_id.as_deref().unwrap();
    let expected = Json::Text(id.to_owned());
    assert_eq!(details.acompletion, Some(Json::Bool(true)));
    assert_eq!(details.call_id.as_ref(), Some(&expected));
    assert_eq!(details.parameter_id.as_ref(), Some(&expected));
    assert_eq!(hidden.get("litellm_call_id"), Some(&expected));
    assert!(
        dispatch
            .lines()
            .any(|line| line.contains("call finished") && line.contains(id)),
        "the dispatch log must identify the billed call {id}"
    );
    details
}

fn assert_failed<'event>(events: &'event [Delivery], origin: &str) -> &'event LoggerEvent {
    let [Delivery::Failure(failed)] = events else {
        panic!("expected exactly one asynchronous failure, got {events:?}");
    };
    assert_forwarded_identity(failed, origin);
    failed
}

#[tokio::test]
async fn shared_logging_start_preserves_the_request_and_dispatch_stamps_a_fresh_id() {
    let state = bare_state(&SDK_BASES, UNUSED_BASE);
    let routers = shadow_routers(&state).unwrap();
    let parent = Json::Text("parent-call".to_owned());
    let mut call = judge_leg(PUBLIC_MODEL, None);
    call.params
        .insert("litellm_call_id".to_owned(), parent.clone());
    let request = call.arguments().unwrap();

    let shared = routers.logging.start(&request).unwrap();
    let first = shared.state.lock().unwrap().litellm_call_id.clone();
    assert_eq!(Uuid::parse_str(&first).unwrap().get_version_num(), 4_usize);
    assert_eq!(request.get("litellm_call_id"), Some(&parent));

    let mut detached = request;
    let handle = routers.logging.start_dispatch(&mut detached).unwrap();
    let logged = handle.state.lock().unwrap();
    assert_ne!(logged.litellm_call_id, first);
    let own = Json::Text(logged.litellm_call_id.clone());
    assert_ne!(own, parent);
    assert_eq!(detached.get("litellm_call_id"), Some(&own));
    assert_eq!(logged.litellm_params.get("litellm_call_id"), Some(&own));
}

#[tokio::test]
async fn leg_logging_served_shadow_leg_logs_once_with_the_forwarded_identity() {
    let provider = upstream(json_reply(StatusCode::OK, BILLED)).await;
    let (state, seen) = recorded_state(&provider.base);
    let shadow = shadow_routers(&state).unwrap().shadow_router().unwrap();
    let (dispatch, guard) = capture_logs(Level::DEBUG);
    let body = shadow_leg(shadow.as_ref(), "chat").await.unwrap();
    drop(guard);
    let events = seen.drained(&state).await;
    assert_billed(&events, "shadow_eval_router", &body, &dispatch.contents());
    assert_eq!(provider.requests().await.len(), 1);
}

#[tokio::test]
async fn leg_logging_each_shadow_leg_gets_a_call_id_of_its_own() {
    let provider = upstream(json_reply(StatusCode::OK, ANSWER)).await;
    let (state, seen) = recorded_state(&provider.base);
    let shadow = shadow_routers(&state).unwrap().shadow_router().unwrap();
    shadow_leg(shadow.as_ref(), "chat").await.unwrap();
    shadow_leg(shadow.as_ref(), "chat").await.unwrap();
    let events = seen.drained(&state).await;
    let [Delivery::Success(first, _), Delivery::Success(second, _)] = events.as_slice() else {
        panic!("expected two successes, got {events:?}");
    };
    assert_forwarded_identity(first, "shadow_eval_router");
    assert_forwarded_identity(second, "shadow_eval_router");
    assert_ne!(
        first.payload.litellm_call_id,
        second.payload.litellm_call_id
    );
}

#[tokio::test]
async fn leg_logging_router_judge_logs_once_with_its_origin() {
    let provider = upstream(json_reply(StatusCode::OK, ANSWER)).await;
    let (state, seen) = recorded_state(&provider.base);
    let judge = shadow_routers(&state).unwrap().judge_router().unwrap();
    judge
        .acompletion(judge_leg("chat", Some(Vec::new())))
        .await
        .unwrap();
    let events = seen.drained(&state).await;
    let [Delivery::Success(logged, _)] = events.as_slice() else {
        panic!("expected one judge success, got {events:?}");
    };
    assert_forwarded_identity(logged, "shadow_eval_judge");
}

#[tokio::test]
async fn shadow_attempt_logs_one_failure_for_the_picked_deployment() {
    let provider = upstream(json_reply(
        StatusCode::INTERNAL_SERVER_ERROR,
        SERVER_FAILURE,
    ))
    .await;
    let (state, seen) = recorded_state(&provider.base);
    let shadow = shadow_routers(&state).unwrap().shadow_router().unwrap();
    let error = shadow_leg(shadow.as_ref(), "chat").await.unwrap_err();
    let events = seen.drained(&state).await;
    let failed = assert_failed(&events, "shadow_eval_router");
    assert_eq!(failed.payload.model_id.as_deref(), Some("dep-one"));
    let info = failed.payload.error_information.as_ref().unwrap();
    assert_eq!(
        info.error_class.as_ref().unwrap().as_ref(),
        Some(&error.class)
    );
    assert_eq!(provider.requests().await.len(), 1);
}

#[tokio::test]
async fn leg_logging_shadow_leg_no_deployment_serves_logs_nothing() {
    let provider = upstream(json_reply(StatusCode::OK, ANSWER)).await;
    let (state, seen) = recorded_state(&provider.base);
    let shadow = shadow_routers(&state).unwrap().shadow_router().unwrap();
    let error = shadow_leg(shadow.as_ref(), "unserved-shadow")
        .await
        .unwrap_err();
    assert!(!error.message.is_empty());
    assert!(seen.drained(&state).await.is_empty());
    assert!(provider.requests().await.is_empty());
}

#[tokio::test]
async fn sdk_judge_bills_usage_once_without_an_installed_router() {
    let provider = upstream(json_reply(StatusCode::OK, BILLED)).await;
    let state = bare_state(&SDK_BASES, &provider.base);
    let seen = record(&state);
    let judge = judge_sdk(&state).unwrap();
    let (dispatch, guard) = capture_logs(Level::DEBUG);
    let body = judge
        .acompletion(judge_leg(PUBLIC_MODEL, None))
        .await
        .unwrap();
    drop(guard);
    let events = seen.drained(&state).await;
    let details = assert_billed(&events, "shadow_eval_judge", &body, &dispatch.contents());
    assert_eq!(
        details.api_base,
        Some(Json::Text(format!("{}/", provider.base)))
    );
    assert_eq!(details.drop_params, Some(Json::Bool(true)));
    let requests = provider.requests().await;
    assert_eq!(requests.len(), 1);
    assert_eq!(requests[0].authorization, "Bearer fixture-key");
    assert_eq!(requests[0].body["model"], Json::Text("gpt-4o".to_owned()));
    assert!(!requests[0].body.contains_key("litellm_call_id"));
}

#[rstest]
#[case::region("?region=us", "?region=us/", "?region=us")]
#[case::path_slash("/", "/", "")]
#[case::query_slash("?region=us/", "?region=us/", "?region=us")]
#[case::repeated("/?tag=a%2Fb&tag=c", "/?tag=a%2Fb&tag=c/", "/?tag=a%2Fb&tag=c")]
#[case::credential_last(
    "?region=us&api_key=fixture",
    "?region=us&api_key=*****",
    "?region=us&api_key=*****"
)]
#[case::fragment("?region=us#part", "?region=us/#part", "?region=us/#part")]
#[case::apostrophe("?tag=O'Reilly", "?tag=O'Reilly/", "?tag=O'Reilly")]
#[case::escaped_apostrophe("?tag=O%27Reilly", "?tag=O%27Reilly/", "?tag=O%27Reilly")]
#[case::mixed(
    "?tag=O'Reilly&tag=O%27Reilly&region=us",
    "?tag=O'Reilly&tag=O%27Reilly&region=us/",
    "?tag=O'Reilly&tag=O%27Reilly&region=us"
)]
#[tokio::test]
async fn sdk_judge_logs_the_openai_client_base(
    #[case] configured: &str,
    #[case] callback: &str,
    #[case] payload: &str,
) {
    let provider = upstream(json_reply(StatusCode::OK, ANSWER)).await;
    let state = bare_state(&SDK_BASES, &format!("{}{configured}", provider.base));
    let seen = record(&state);
    let judge = judge_sdk(&state).unwrap();
    judge
        .acompletion(judge_leg(PUBLIC_MODEL, None))
        .await
        .unwrap();
    let events = seen.drained(&state).await;
    let [Delivery::Success(logged, details)] = events.as_slice() else {
        panic!("expected one SDK success, got {events:?}");
    };
    assert_eq!(
        details.api_base,
        Some(Json::Text(format!("{}{callback}", provider.base)))
    );
    assert_eq!(
        logged.payload.api_base,
        format!("{}{payload}", provider.base)
    );
    assert_eq!(provider.requests().await.len(), 1);
}

#[rstest]
#[case::host("", "")]
#[case::host_query("?region=us", "/?region=us/")]
#[case::already_normalized("?region=us/", "?region=us/")]
fn sdk_judge_base_uses_httpx_raw_path_only_for_openai(#[case] suffix: &str, #[case] logged: &str) {
    let host = "https://example.invalid";
    let defaults = [format!("{host}{suffix}")];
    let openai = JudgeBase::OpenAi(&defaults);
    assert_eq!(openai.logged(None), format!("{host}{logged}"));
    let other = JudgeBase::Other(host.to_owned());
    assert_eq!(other.logged(Some(&defaults[0])), host);
}

#[rstest]
#[case::configured(
    &["", "https://first.invalid/v1?tag=O'Reilly", "https://last.invalid/v1?tag=O%27Reilly"],
    Some(""),
    "https://first.invalid/v1?tag=O'Reilly/"
)]
#[case::default_base(&[], None, "https://api.openai.com/v1/")]
#[case::invalid_httpx_url(&[], Some("https://host.invalid/v1?token=bad\tvalue"), "https://host.invalid/v1?token=*****")]
fn sdk_judge_uses_the_first_nonempty_openai_base_in_resolution_order(
    #[case] configured: &[&str],
    #[case] prepared: Option<&str>,
    #[case] logged: &str,
) {
    let defaults: Vec<String> = configured.iter().map(|base| (*base).to_owned()).collect();
    assert_eq!(JudgeBase::OpenAi(&defaults).logged(prepared), logged);
}

#[tokio::test]
async fn sdk_judge_logs_the_sanitized_override_and_explicit_false() {
    let provider = upstream(json_reply(StatusCode::OK, ANSWER)).await;
    let state = bare_state(&SDK_BASES, &format!("{}/fallback", provider.base));
    let seen = record(&state);
    let judge = judge_sdk(&state).unwrap();
    let mut call = judge_leg(PUBLIC_MODEL, None);
    call.drop_params = false;
    let base = provider
        .base
        .replacen("http://", "http://user:fixture-password@", 1);
    call.params.insert(
        "api_base".to_owned(),
        Json::Text(format!(
            "{base}?token=fixture&tag=O'Reilly&tag=O%27Reilly&region=eu"
        )),
    );
    judge.acompletion(call).await.unwrap();
    let events = seen.drained(&state).await;
    let [Delivery::Success(logged, details)] = events.as_slice() else {
        panic!("expected one SDK success, got {events:?}");
    };
    let masked = format!(
        "{}?token=*****&tag=O'Reilly&tag=O%27Reilly&region=eu",
        provider.base
    );
    assert_eq!(logged.payload.api_base, masked);
    assert_eq!(details.api_base, Some(Json::Text(format!("{masked}/"))));
    assert_eq!(details.drop_params, Some(Json::Bool(false)));
    assert_eq!(provider.requests().await.len(), 1);
}

#[rstest]
#[case::unauthorized(StatusCode::UNAUTHORIZED, KEY_FAILURE, "AuthenticationError", None)]
#[case::limited(
    StatusCode::TOO_MANY_REQUESTS,
    LIMITED,
    "RateLimitError",
    Some("vendor_rate_limit")
)]
#[tokio::test]
async fn sdk_judge_logs_a_provider_failure_once(
    #[case] status: StatusCode,
    #[case] reply: &'static str,
    #[case] class: &str,
    #[case] category: Option<&str>,
) {
    let provider = upstream(json_reply(status, reply)).await;
    let base = format!("{}?tag=O'Reilly&tag=O%27Reilly", provider.base);
    let state = bare_state(&SDK_BASES, &base);
    let seen = record(&state);
    let judge = judge_sdk(&state).unwrap();
    let error = judge
        .acompletion(judge_leg(PUBLIC_MODEL, None))
        .await
        .unwrap_err();
    assert!(!error.message.contains("fixture-key"));
    let events = seen.drained(&state).await;
    let failed = assert_failed(&events, "shadow_eval_judge");
    assert_eq!(failed.payload.api_base, base);
    let info = failed.payload.error_information.as_ref().unwrap();
    assert_eq!(info.error_class.as_ref().unwrap().as_deref(), Some(class));
    assert_eq!(
        info.llm_provider.as_ref().unwrap().as_deref(),
        Some("openai")
    );
    assert_eq!(
        info.error_rate_limit_category.as_ref().unwrap().as_deref(),
        category
    );
    assert_eq!(provider.requests().await.len(), 1);
}

#[rstest]
#[case::configured(None)]
#[case::override_base(Some("?token=fixture&region=us"))]
#[tokio::test]
async fn sdk_judge_logs_a_resolution_error_before_dispatch(#[case] suffix: Option<&str>) {
    let provider = upstream(json_reply(StatusCode::OK, ANSWER)).await;
    let state = bare_state(&SDK_BASES, &provider.base);
    let seen = record(&state);
    let judge = judge_sdk(&state).unwrap();
    let mut call = judge_leg("unresolvable-judge", None);
    if let Some(query) = suffix {
        call.params.insert(
            "api_base".to_owned(),
            Json::Text(format!("{}{query}", provider.base)),
        );
    }
    let error = judge.acompletion(call).await.unwrap_err();
    assert!(!error.message.is_empty());
    let events = seen.drained(&state).await;
    let [Delivery::SyncFailure(sync), Delivery::Failure(failed)] = events.as_slice() else {
        panic!("expected both failure hooks exactly once, got {events:?}");
    };
    assert_forwarded_identity(sync, "shadow_eval_judge");
    assert_forwarded_identity(failed, "shadow_eval_judge");
    assert_eq!(sync.payload.api_base, "");
    assert_eq!(failed.payload.api_base, "");
    assert_eq!(sync.payload.litellm_call_id, failed.payload.litellm_call_id);
    let info = failed.payload.error_information.as_ref().unwrap();
    assert_eq!(
        info.error_class.as_ref().unwrap().as_deref(),
        Some("BadRequestError")
    );
    assert!(provider.requests().await.is_empty());
}

#[tokio::test]
async fn sdk_judge_logs_an_unexpected_stream_as_a_failure() {
    let provider = upstream(Reply {
        status: StatusCode::OK,
        content_type: STREAM_TYPE,
        body: CHUNKS,
    })
    .await;
    let state = bare_state(&SDK_BASES, &provider.base);
    let seen = record(&state);
    let judge = judge_sdk(&state).unwrap();
    let mut call = judge_leg(PUBLIC_MODEL, None);
    call.params.insert("stream".to_owned(), Json::Bool(true));
    let error = judge.acompletion(call).await.unwrap_err();
    assert_eq!(error.message, "the judge SDK call answered a stream");
    let events = seen.drained(&state).await;
    let failed = assert_failed(&events, "shadow_eval_judge");
    let info = failed.payload.error_information.as_ref().unwrap();
    assert_eq!(
        info.error_class.as_ref().unwrap().as_deref(),
        Some("Exception")
    );
    assert_eq!(provider.requests().await.len(), 1);
}

#[tokio::test]
async fn setup_errors_fail_the_leg_before_any_callback_or_provider_call() {
    let provider = upstream(json_reply(StatusCode::OK, ANSWER)).await;
    let (state, seen) = recorded_state(&provider.base);
    let shadow = shadow_routers(&state).unwrap().shadow_router().unwrap();
    let mut metadata = leg_metadata(Origin::ShadowEvalRouter);
    let invalid = IndexMap::from([("litellm_session_id".to_owned(), json("5"))]);
    let error = shadow
        .acompletion(shadow_call(&mut metadata, invalid.clone()))
        .await
        .unwrap_err();
    assert!(error.message.contains("litellm_session_id"));
    let judge = judge_sdk(&state).unwrap();
    let mut call = judge_leg(PUBLIC_MODEL, None);
    call.params.extend(invalid);
    let failure = judge.acompletion(call).await.unwrap_err();
    assert_eq!(failure.message, error.message);
    assert!(seen.drained(&state).await.is_empty());
    assert!(provider.requests().await.is_empty());
}
