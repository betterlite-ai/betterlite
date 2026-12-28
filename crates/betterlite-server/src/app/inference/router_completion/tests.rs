#![cfg(test)]

pub(crate) mod applied_checks;
mod budget_selection;
pub(crate) mod check_loggers;
mod compaction;
pub(crate) mod cooldown_selection;
mod fallback_errors;
mod runtime_settings;

use std::collections::BTreeMap;
use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use betterlite_auth::resolved_key::auth::{AuthInput, UserAPIKeyAuth};
use betterlite_config::loader::ConfigLoader;
use betterlite_config::sections::deployment_construction::RouterConstruction;
use betterlite_context::local_ttl_cache::CacheValue;
use betterlite_context::local_ttl_cache::dual::Ttl;
use betterlite_db::budget_permission_rows::JsonData;
use betterlite_error::error::ErrorClass;
use betterlite_error::error::details::ResponseDetails;
use betterlite_models::decisions::Json;
use betterlite_models::model_registration::JsonObject;
use betterlite_router::cooldown_decisions::failure::Seconds;
use betterlite_router::cooldown_policy::direct::SetCooldown;
use betterlite_router::deployment_identity::spec::DeploymentSpec;
use betterlite_router::fallback_observations::headers::ATTEMPTED_FALLBACKS_HEADER;
use betterlite_router::request_scheduler::schedule::PRIORITIZATION_HEADER;
use betterlite_router::routing_timeouts::plan::RouterTimeouts;
use betterlite_router::routing_timeouts::seconds::Seconds as TimeoutSeconds;
use betterlite_router::static_eligibility::tokens::{TokenCountError, TokenCounter, TokenLimits};
use betterlite_router::strategy_dispatch::strategy::RoutingStrategy;
use betterlite_router_ports::completion_ports::routing::{RoutingAdapter, ToolCallViews};
use betterlite_router_ports::router_source::RouterSource;
use betterlite_sdk::call_setup::RequestMap;
use betterlite_sdk::call_setup::correlation::{CallOutcome, ChatStream};
use betterlite_sdk::call_wrapper::error::CallError;
use betterlite_sdk::call_wrapper::state::LoggingHandle;
use betterlite_sdk::call_wrapper::target::CallTarget;
use betterlite_sdk::router_completion::RouterCompletion;
use betterlite_sdk::router_completion::ports::Routing as _;
use betterlite_sdk::router_completion::types::{AsyncAnswer, RouterStream, Selection};
use betterlite_tokenizer::count::request::{Message, MessageContent};
use rand::SeedableRng as _;
use rand::rngs::StdRng;
use tokio::task::yield_now;

use super::inputs::Inputs;
use super::{RouterPortError, assemble_with_targets, proxy_seam, router_completion};
use crate::routing::retry_policy;
use crate::server::chat_setup::chat_executor;
use crate::server::shared_state::shared;
use crate::state::ServerState;

const BASE_CONFIG: &str = "model_list:\n  - model_name: chat\n    model_info:\n      id: dep-one\n    litellm_params:\n      model: openai/gpt-4o\n      api_base: http://127.0.0.1:1/v1\n      api_key: deployment-key\n      weight: 1\n  - model_name: chat\n    model_info:\n      id: dep-two\n    litellm_params:\n      model: openai/gpt-4o-mini\n      api_base: http://127.0.0.1:1/v1\n      api_key: deployment-key\n      weight: 0\nrouter_settings:\n  routing_strategy: simple-shuffle\n";
const RICH_CONFIG: &str = "model_list:\n  - model_name: chat\n    model_info:\n      id: dep-one\n    litellm_params:\n      model: openai/gpt-4o\n      api_base: http://127.0.0.1:1/v1\n      api_key: deployment-key\n      weight: 1\n  - model_name: chat\n    model_info:\n      id: dep-two\n    litellm_params:\n      model: openai/gpt-4o-mini\n      api_base: http://127.0.0.1:1/v1\n      api_key: deployment-key\n      weight: 0\nrouter_settings:\n  routing_strategy: simple-shuffle\n  num_retries: 1\n  timeout: 30\n  stream_timeout: 20\n  enable_pre_call_checks: true\n  default_priority: 7\n  cooldown_time: 12.5\n  default_max_parallel_requests: 4\n  client_ttl: 60\n  max_fallbacks: 3\n  fallbacks: [{chat: [backup]}]\n  context_window_fallbacks: [{chat: [long]}]\n  content_policy_fallbacks: [{chat: [safe]}]\n  default_litellm_params:\n    timeout: 5\n    stream_timeout: 9\n    temperature: 0.7\n    api_key: os.environ/PARAM_KEY\n    nested:\n      retries: 2\n      tags: [a, b]\n  expose_router_debug_in_errors: os.environ/DEBUG_ERRORS\nlitellm_settings:\n  drop_params: true\n";
const FALLBACK_CONFIG: &str = "model_list:\n  - model_name: chat\n    model_info:\n      id: dep-chat\n    litellm_params:\n      model: openai/gpt-4o\n      api_base: http://127.0.0.1:1/v1\n      api_key: deployment-key\n  - model_name: backup\n    model_info:\n      id: dep-backup\n    litellm_params:\n      model: openai/gpt-4o-mini\n      api_base: http://127.0.0.1:1/v1\n      api_key: deployment-key\nrouter_settings:\n  routing_strategy: simple-shuffle\n  num_retries: 0\n  default_fallbacks: [backup]\n";
const ANSWER_JSON: &str = r#"{"id":"answer","model":"gpt-4o","object":"chat.completion","created":1,"choices":[{"index":0,"message":{"role":"assistant","content":"hello"},"finish_reason":"stop"}]}"#;
const CHUNK_JSON: &str = r#"{"id":"chatcmpl-1","object":"chat.completion.chunk","created":1,"model":"gpt-4o","choices":[{"index":0,"delta":{"role":"assistant","content":"hi"},"finish_reason":null}]}"#;
const CONTENT_FILTER_RESPONSE: &str = r#"{"choices":[{"finish_reason":"content_filter"}]}"#;
const STOP_RESPONSE: &str = r#"{"choices":[{"finish_reason":"stop"}]}"#;

fn json(text: &str) -> Json {
    serde_json::from_str(text).unwrap()
}

fn json_request(text: &str) -> RequestMap {
    serde_json::from_str(text).unwrap()
}

pub(crate) fn chat_request() -> RequestMap {
    json_request(r#"{"model":"chat","messages":[{"role":"user","content":"hi"}]}"#)
}

fn stream_request() -> RequestMap {
    json_request(r#"{"model":"chat","messages":[{"role":"user","content":"hi"}],"stream":true}"#)
}

fn priority_request() -> RequestMap {
    json_request(r#"{"model":"chat","messages":[{"role":"user","content":"hi"}],"priority":7}"#)
}

fn tool_request() -> RequestMap {
    json_request(
        r#"{"model":"chat","input":[{"type":"function_call_output","call_id":"c1","output":"sunny"}]}"#,
    )
}

fn forged_tool_request() -> RequestMap {
    json_request(
        r#"{"model":"chat","metadata":{"user_api_key_auth":{"user_id":"owner"}},"input":[{"type":"function_call_output","call_id":"c1","output":"sunny"}]}"#,
    )
}

fn environment() -> BTreeMap<String, String> {
    BTreeMap::from([
        (String::from("INITIAL_RETRY_DELAY"), String::from("0")),
        (String::from("MAX_RETRY_DELAY"), String::from("0")),
        (String::from("JITTER"), String::from("0")),
        (String::from("DEBUG_ERRORS"), String::from("true")),
        (String::from("PARAM_KEY"), String::from("secret")),
        (
            String::from("OPENAI_BASE_URL"),
            String::from("http://127.0.0.1:1/v1"),
        ),
        (
            String::from("OPENAI_API_KEY"),
            String::from("deployment-key"),
        ),
    ])
}

fn server_state(source: &str, variables: &BTreeMap<String, String>) -> ServerState {
    let config = ConfigLoader {
        lookup: variables.clone(),
    }
    .load(source)
    .unwrap();
    let executor = chat_executor(&config, variables, StdRng::seed_from_u64(5)).unwrap();
    let memory = shared(
        Arc::clone(&executor.model_cost),
        executor.client.clone(),
        variables.clone(),
    )
    .unwrap();
    let state = ServerState::new(&config, Arc::new(executor), Arc::new(memory));
    assert!(state.token_limits.is_some(), "the routing runtime builds");
    state
}

pub(crate) fn state_from(source: &str, variables: &BTreeMap<String, String>) -> Arc<ServerState> {
    Arc::new(server_state(source, variables))
}

fn base_state() -> Arc<ServerState> {
    state_from(BASE_CONFIG, &environment())
}

fn rich_state() -> Arc<ServerState> {
    state_from(RICH_CONFIG, &environment())
}

fn config_with(extra: &str) -> String {
    format!("{BASE_CONFIG}{extra}")
}

fn retry_state() -> Arc<ServerState> {
    state_from(&config_with("  num_retries: 1\n"), &environment())
}

fn fallback_state() -> Arc<ServerState> {
    state_from(FALLBACK_CONFIG, &environment())
}

fn master_key_state() -> Arc<ServerState> {
    let source = format!(
        "{RICH_CONFIG}general_settings:\n  master_key: sk-master\n  disable_budget_reservation: true\n"
    );
    state_from(&source, &environment())
}

pub(crate) fn install_router(state: &Arc<ServerState>, cache_enabled: bool) -> bool {
    state
        .shared
        .router
        .install_from_config(&state.config, cache_enabled, RouterConstruction::default())
        .unwrap()
}

struct StandIn {
    requests: Mutex<Vec<RequestMap>>,
    failing: Option<String>,
    answer: Json,
    chunk: Json,
}

fn stand_in(failing: Option<&str>) -> Arc<StandIn> {
    Arc::new(StandIn {
        requests: Mutex::new(Vec::new()),
        failing: failing.map(str::to_owned),
        answer: json(ANSWER_JSON),
        chunk: json(CHUNK_JSON),
    })
}

fn model_of(request: &RequestMap) -> String {
    match request.get("model") {
        Some(Json::Text(model)) => model.clone(),
        None
        | Some(Json::Null | Json::Bool(_) | Json::Number(_) | Json::List(_) | Json::Object(_)) => {
            String::new()
        }
    }
}

#[async_trait]
impl CallTarget for StandIn {
    fn name(&self) -> &'static str {
        "acompletion"
    }

    async fn call(
        &self,
        request: RequestMap,
        _logging: Option<&LoggingHandle>,
    ) -> Result<CallOutcome, CallError> {
        let model = model_of(&request);
        let stream = matches!(request.get("stream"), Some(Json::Bool(true)));
        self.requests.lock().unwrap().push(request);
        if self.failing.as_deref() == Some(model.as_str()) {
            let details: ResponseDetails<401> = ResponseDetails::for_provider(
                String::from("upstream rejected"),
                Some(model),
                "openai",
            );
            return Err(CallError::from(ErrorClass::Authentication(Box::new(
                details,
            ))));
        }
        if stream {
            return Ok(CallOutcome::ChatStream(ChatStream {
                model_response: Json::List(vec![self.chunk.clone()]),
                json_mode: false,
                converted_from_mock: false,
                additional_headers: JsonObject::new(),
            }));
        }
        Ok(CallOutcome::Response(self.answer.clone()))
    }

    async fn retry(
        &self,
        request: RequestMap,
        logging: Option<&LoggingHandle>,
    ) -> Result<CallOutcome, CallError> {
        self.call(request, logging).await
    }
}

impl StandIn {
    fn seen_models(&self) -> Vec<String> {
        self.requests.lock().unwrap().iter().map(model_of).collect()
    }

    fn seen_requests(&self) -> Vec<RequestMap> {
        self.requests.lock().unwrap().clone()
    }
}

fn assembled(state: &Arc<ServerState>, target: &Arc<StandIn>) -> RouterCompletion {
    let seam = proxy_seam(state).unwrap();
    let async_stand_in = Arc::clone(target);
    let sync_stand_in = Arc::clone(target);
    let async_target: Arc<dyn CallTarget> = async_stand_in;
    let sync_target: Arc<dyn CallTarget> = sync_stand_in;
    assemble_with_targets(state, &seam, async_target, sync_target)
        .unwrap()
        .assembled
        .completion
}

fn response_body(answer: AsyncAnswer) -> Json {
    let AsyncAnswer::Response(body) = answer else {
        panic!("the completion answered a stream");
    };
    *body
}

fn object_fields(value: &Json) -> &JsonObject {
    let Json::Object(fields) = value else {
        panic!("the value is not an object");
    };
    fields
}

fn response_hidden(body: &Json) -> &JsonObject {
    object_fields(
        object_fields(body)
            .get("_hidden_params")
            .expect("the response carries hidden params"),
    )
}

fn response_headers(body: &Json) -> &JsonObject {
    object_fields(
        response_hidden(body)
            .get("additional_headers")
            .expect("the response carries additional headers"),
    )
}

fn hidden_model_id(body: &Json) -> Option<&str> {
    match response_hidden(body).get("model_id") {
        Some(Json::Text(id)) => Some(id.as_str()),
        None
        | Some(Json::Null | Json::Bool(_) | Json::Number(_) | Json::List(_) | Json::Object(_)) => {
            None
        }
    }
}

fn header_number(headers: &JsonObject, name: &str) -> Option<u64> {
    match headers.get(name) {
        Some(Json::Number(number)) => number.as_u64(),
        None
        | Some(Json::Null | Json::Bool(_) | Json::Text(_) | Json::List(_) | Json::Object(_)) => {
            None
        }
    }
}

fn chunk_content(chunk: &Json) -> Option<String> {
    let fields = object_fields(chunk);
    let Some(Json::List(choices)) = fields.get("choices") else {
        return None;
    };
    let choice = object_fields(choices.first()?);
    let delta = object_fields(choice.get("delta")?);
    match delta.get("content") {
        Some(Json::Text(content)) => Some(content.clone()),
        None
        | Some(Json::Null | Json::Bool(_) | Json::Number(_) | Json::List(_) | Json::Object(_)) => {
            None
        }
    }
}

#[tokio::test]
async fn acompletion_returns_the_target_answer() {
    let state = base_state();
    assert!(install_router(&state, false));
    let target = stand_in(None);
    let completion = assembled(&state, &target);
    let body = response_body(
        completion
            .acompletion(chat_request(), None, None)
            .await
            .unwrap(),
    );
    assert_eq!(
        object_fields(&body).get("id"),
        Some(&Json::Text(String::from("answer")))
    );
    assert_eq!(hidden_model_id(&body), Some("dep-one"));
    let headers = response_headers(&body);
    assert_eq!(
        header_number(headers, "x-litellm-attempted-retries"),
        Some(0)
    );
    assert_eq!(header_number(headers, "x-litellm-max-retries"), None);
    assert_eq!(header_number(headers, ATTEMPTED_FALLBACKS_HEADER), Some(0));
    assert_eq!(headers.get(PRIORITIZATION_HEADER), None);
    assert_eq!(target.seen_models(), vec![String::from("openai/gpt-4o")]);
}

#[tokio::test]
async fn failure_on_first_deployment_retries_on_the_second() {
    let state = retry_state();
    assert!(install_router(&state, false));
    let target = stand_in(Some("openai/gpt-4o"));
    let completion = assembled(&state, &target);
    let body = response_body(
        completion
            .acompletion(chat_request(), None, None)
            .await
            .unwrap(),
    );
    assert_eq!(hidden_model_id(&body), Some("dep-two"));
    let headers = response_headers(&body);
    assert_eq!(
        header_number(headers, "x-litellm-attempted-retries"),
        Some(1)
    );
    assert_eq!(header_number(headers, "x-litellm-max-retries"), Some(1));
    assert_eq!(header_number(headers, ATTEMPTED_FALLBACKS_HEADER), Some(0));
    assert_eq!(
        target.seen_models(),
        vec![
            String::from("openai/gpt-4o"),
            String::from("openai/gpt-4o-mini")
        ]
    );
}

#[tokio::test]
async fn failure_uses_the_configured_default_fallback() {
    let state = fallback_state();
    assert!(install_router(&state, false));
    let target = stand_in(Some("openai/gpt-4o"));
    let completion = assembled(&state, &target);
    let body = response_body(
        completion
            .acompletion(chat_request(), None, None)
            .await
            .unwrap(),
    );
    assert_eq!(hidden_model_id(&body), Some("dep-backup"));
    assert_eq!(
        target.seen_models(),
        vec![
            String::from("openai/gpt-4o"),
            String::from("openai/gpt-4o-mini")
        ]
    );
}

#[tokio::test]
async fn stream_request_returns_the_wrapped_stream() {
    let state = base_state();
    assert!(install_router(&state, false));
    let target = stand_in(None);
    let completion = assembled(&state, &target);
    let AsyncAnswer::Stream(stream) = completion
        .acompletion(stream_request(), None, None)
        .await
        .unwrap()
    else {
        panic!("the completion answered a response");
    };
    let mut wrapped: Box<dyn RouterStream> = stream;
    match wrapped.hidden_params().get("model_id") {
        Some(Json::Text(id)) => assert_eq!(id, "dep-one"),
        None
        | Some(Json::Null | Json::Bool(_) | Json::Number(_) | Json::List(_) | Json::Object(_)) => {
            panic!("the stream has no model id")
        }
    }
    let chunk = wrapped
        .next_chunk()
        .await
        .unwrap()
        .expect("the stream has a chunk");
    assert_eq!(chunk_content(&chunk), Some(String::from("hi")));
    assert!(wrapped.next_chunk().await.unwrap().is_none());
    wrapped.close().await;
    let seen = target.seen_requests();
    assert_eq!(seen.len(), 1);
    assert_eq!(model_of(&seen[0]), "openai/gpt-4o");
    assert_eq!(seen[0].get("stream"), Some(&Json::Bool(true)));
}

#[tokio::test]
async fn empty_router_fails_with_no_models_configured_on_proxy() {
    let state = base_state();
    let target = stand_in(None);
    let completion = assembled(&state, &target);
    let Err(error) = completion.acompletion(chat_request(), None, None).await else {
        panic!("the completion answered without a router");
    };
    assert_eq!(error.to_string(), "No models configured on proxy");
    assert!(target.seen_requests().is_empty());
}

#[test]
fn router_source_answers_the_handle_state() {
    let state = base_state();
    let source: &dyn RouterSource = state.shared.router.as_ref();
    let error = source.current().expect_err("the handle is empty");
    assert_eq!(error.to_string(), "No models configured on proxy");
    assert!(install_router(&state, false));
    let current = source.current().unwrap();
    let held = state.shared.router.get().unwrap();
    assert!(Arc::ptr_eq(&current, &held));
}

#[tokio::test]
async fn router_installed_after_assembly_is_read_on_the_next_call() {
    let state = base_state();
    let target = stand_in(None);
    let completion = assembled(&state, &target);
    let Err(error) = completion.acompletion(chat_request(), None, None).await else {
        panic!("the completion answered without a router");
    };
    assert_eq!(error.to_string(), "No models configured on proxy");
    assert!(install_router(&state, false));
    let body = response_body(
        completion
            .acompletion(chat_request(), None, None)
            .await
            .unwrap(),
    );
    assert_eq!(hidden_model_id(&body), Some("dep-one"));
    assert_eq!(target.seen_models(), vec![String::from("openai/gpt-4o")]);
}

#[tokio::test]
async fn integer_priority_runs_through_the_scheduler_queue() {
    let state = base_state();
    assert!(install_router(&state, false));
    let target = stand_in(None);
    let completion = assembled(&state, &target);
    let body = response_body(
        completion
            .acompletion(priority_request(), None, None)
            .await
            .unwrap(),
    );
    let headers = response_headers(&body);
    assert_eq!(headers.get(PRIORITIZATION_HEADER), Some(&Json::Bool(true)));
    assert_eq!(
        header_number(headers, "x-litellm-attempted-retries"),
        Some(0)
    );
    let seen = target.seen_requests();
    assert_eq!(seen.len(), 1);
    assert_eq!(seen[0].get("priority"), None);
    assert_eq!(model_of(&seen[0]), "openai/gpt-4o");
}

#[test]
fn missing_routing_runtime_is_named() {
    let mut raw_state = server_state(BASE_CONFIG, &environment());
    raw_state.token_limits = None;
    let state = Arc::new(raw_state);
    let Err(error) = router_completion(&state) else {
        panic!("the completion built without the routing runtime");
    };
    assert!(matches!(&error, RouterPortError::MissingTokenLimits));
    let text = error.to_string();
    assert!(text.contains("token_limits"), "{text}");
    assert!(text.contains("Runtime"), "{text}");
}

#[tokio::test]
async fn config_conversion_error_is_reported() {
    yield_now().await;
    let mut raw_state = server_state(BASE_CONFIG, &environment());
    raw_state.config.sections.routing_timeouts.router.timeout = Some(-1.0_f64);
    let state = Arc::new(raw_state);
    let Err(error) = router_completion(&state) else {
        panic!("the negative timeout was accepted");
    };
    assert!(matches!(&error, RouterPortError::Timeouts(_)));
    let text = error.to_string();
    assert!(text.contains("router_settings.timeout"), "{text}");
}

#[tokio::test]
async fn router_completion_builds_once_and_keeps_no_state() {
    yield_now().await;
    let state = base_state();
    assert!(install_router(&state, false));
    let first = router_completion(&state).unwrap().completion;
    assert_eq!(Arc::strong_count(&state), 1);
    assert!(Arc::weak_count(&state) >= 2);
    let second = router_completion(&state).unwrap().completion;
    assert!(Arc::ptr_eq(&first.parts, &second.parts));
    assert!(Arc::ptr_eq(&first.settings, &second.settings));
    assert!(Arc::ptr_eq(&first.counters, &second.counters));
}

#[tokio::test]
async fn base_router_settings_take_the_defaults() {
    yield_now().await;
    let state = base_state();
    assert!(install_router(&state, false));
    let completion = router_completion(&state).unwrap().completion;
    let settings = completion.settings.as_ref();
    assert!(!settings.cache_responses);
    assert_eq!(settings.default_priority, None);
    assert!(settings.default_litellm_params.is_empty());
    assert_eq!(settings.fallbacks, Json::Null);
    assert_eq!(settings.context_window_fallbacks, Json::Null);
    assert_eq!(settings.content_policy_fallbacks, Json::Null);
    assert!(!settings.expose_router_debug_in_errors);
}

fn assert_rich_default_params(params: &JsonObject) {
    assert_eq!(params.len(), 5);
    assert!(
        matches!(params.get("timeout"), Some(Json::Number(number)) if number.as_f64() == Some(5.0_f64))
    );
    assert!(
        matches!(params.get("stream_timeout"), Some(Json::Number(number)) if number.as_f64() == Some(9.0_f64))
    );
    assert!(
        matches!(params.get("temperature"), Some(Json::Number(number)) if number.as_f64() == Some(0.7_f64))
    );
    assert_eq!(
        params.get("api_key"),
        Some(&Json::Text(String::from("secret")))
    );
    assert_eq!(
        params.get("nested"),
        Some(&json(r#"{"retries":2,"tags":["a","b"]}"#))
    );
}

#[tokio::test]
async fn rich_router_settings_reach_the_completion() {
    yield_now().await;
    let state = rich_state();
    assert!(install_router(&state, true));
    let completion = router_completion(&state).unwrap().completion;
    let settings = completion.settings.as_ref();
    assert!(settings.cache_responses);
    assert_eq!(settings.default_priority, Some(7));
    assert!(settings.expose_router_debug_in_errors);
    assert_eq!(settings.fallbacks, json(r#"[{"chat":["backup"]}]"#));
    assert_eq!(
        settings.context_window_fallbacks,
        json(r#"[{"chat":["long"]}]"#)
    );
    assert_eq!(
        settings.content_policy_fallbacks,
        json(r#"[{"chat":["safe"]}]"#)
    );
    assert_rich_default_params(&settings.default_litellm_params);
}

#[test]
fn routing_config_wires_the_configured_inputs() {
    let state = rich_state();
    let runtime = state.token_limits.as_ref().unwrap();
    let inputs = Inputs::load(&state, &proxy_seam(&state).unwrap()).unwrap();
    let config = inputs.routing_config(&state.config, runtime).unwrap();
    assert!(Arc::ptr_eq(&config.services, &inputs.services));
    assert!(Arc::ptr_eq(&config.limits, &inputs.limits));
    assert!(Arc::ptr_eq(&config.params, &inputs.params));
    assert!(Arc::ptr_eq(&config.tokens, &inputs.tokens));
    assert_eq!(config.strategy, RoutingStrategy::SimpleShuffle);
    assert!(config.enable_pre_call_checks);
    assert!(config.drop_params);
    assert_eq!(config.checks.len(), 1);
    assert_eq!(config.cooldown_time, Seconds(12.5_f64));
    assert_eq!(
        config.content_policy_fallbacks,
        json(r#"[{"chat":["safe"]}]"#)
    );
    assert_eq!(config.fallback_groups, vec![String::from("chat")]);
    let cooldown_policy = Arc::clone(&runtime.cooldowns);
    let expected: Arc<dyn SetCooldown> = cooldown_policy;
    assert!(Arc::ptr_eq(&config.cooldown, &expected));
}

#[test]
fn fallbacks_config_wires_retry_and_timeouts() {
    let state = rich_state();
    let inputs = Inputs::load(&state, &proxy_seam(&state).unwrap()).unwrap();
    let config = inputs.fallbacks_config(&state, &state.config);
    let retries = retry_policy::resolve(&state.config.sections.retry_policy);
    assert_eq!(config.policies, retries.policies);
    assert_eq!(config.num_retries, retries.num_retries);
    assert_eq!(config.num_retries, 1);
    assert_eq!(config.backoff, retries.backoff);
    assert_eq!(config.max_fallbacks, 3);
    assert!(config.access.is_some());
    assert!(config.budget.is_some());
    assert!(Arc::ptr_eq(&config.services, &inputs.services));
    assert_eq!(
        config.timeouts,
        RouterTimeouts {
            timeout: TimeoutSeconds(30.0_f64),
            stream_timeout: Some(TimeoutSeconds(20.0_f64)),
            request_timeout: None,
            default_stream_timeout: Some(TimeoutSeconds(9.0_f64)),
        }
    );
}

#[test]
fn clients_and_scheduler_configs_share_their_inputs() {
    let state = rich_state();
    let inputs = Inputs::load(&state, &proxy_seam(&state).unwrap()).unwrap();
    let clients = Inputs::clients_config(&state.config);
    assert_eq!(clients.default_max_parallel_requests, Some(4));
    let scheduler = inputs.scheduler_config();
    assert_eq!(scheduler.timeouts, inputs.timeouts);
    let expected = inputs.scheduler.as_ref().expect("the queue builds");
    let kept = scheduler.scheduler.as_ref().expect("the queue is wired");
    assert!(Arc::ptr_eq(kept, expected));
}

#[test]
fn base_config_inputs_take_the_defaults() {
    let state = base_state();
    let runtime = state.token_limits.as_ref().unwrap();
    let inputs = Inputs::load(&state, &proxy_seam(&state).unwrap()).unwrap();
    let routing = inputs.routing_config(&state.config, runtime).unwrap();
    assert_eq!(routing.strategy, RoutingStrategy::SimpleShuffle);
    assert!(!routing.enable_pre_call_checks);
    assert!(!routing.drop_params);
    assert_eq!(routing.cooldown_time, Seconds(5.0_f64));
    assert_eq!(routing.content_policy_fallbacks, Json::Null);
    assert!(routing.fallback_groups.is_empty());
    let fallbacks = inputs.fallbacks_config(&state, &state.config);
    assert_eq!(fallbacks.max_fallbacks, 5);
    assert_eq!(
        fallbacks.timeouts,
        RouterTimeouts {
            timeout: TimeoutSeconds(6000.0_f64),
            stream_timeout: None,
            request_timeout: None,
            default_stream_timeout: None,
        }
    );
    let clients = Inputs::clients_config(&state.config);
    assert_eq!(clients.default_max_parallel_requests, None);
}

struct Window;

impl TokenLimits for Window {
    fn max_input_tokens(&self, _spec: &DeploymentSpec, _model: &str) -> Option<usize> {
        Some(1024)
    }
}

#[derive(Default)]
struct Recorded {
    batches: Mutex<Vec<Vec<Message>>>,
}

#[async_trait]
impl TokenCounter for Recorded {
    async fn count_messages(
        &self,
        messages: &[Message],
        _tools: &[Json],
    ) -> Result<usize, TokenCountError> {
        self.batches.lock().unwrap().push(messages.to_vec());
        Ok(messages.len())
    }
}

impl Recorded {
    fn batches(&self) -> Vec<Vec<Message>> {
        self.batches.lock().unwrap().clone()
    }
}

async fn count_for(
    state: &Arc<ServerState>,
    caller: Option<&UserAPIKeyAuth>,
    request: &RequestMap,
) -> Vec<Vec<Message>> {
    let runtime = state.token_limits.as_ref().unwrap();
    let inputs = Inputs::load(state, &proxy_seam(state).unwrap()).unwrap();
    let mut config = inputs.routing_config(&state.config, runtime).unwrap();
    let limits: Arc<dyn TokenLimits + Send + Sync> = Arc::new(Window);
    config.limits = limits;
    let counter = Arc::new(Recorded::default());
    let recorded_counter = Arc::clone(&counter);
    let tokens: Arc<dyn TokenCounter + Send + Sync> = recorded_counter;
    config.tokens = tokens;
    let router_handle = Arc::clone(&state.shared.router);
    let source: Arc<dyn RouterSource> = router_handle;
    let adapter = RoutingAdapter {
        source,
        config: Arc::new(config),
    };
    let selection = Selection("chat", &Json::Null, None, request, caller, None);
    let picked = adapter.select(&selection).await.unwrap();
    assert_eq!(picked.model_name, "chat");
    counter.batches()
}

fn cached_weather_call() -> CacheValue {
    CacheValue::Object(BTreeMap::from([
        (String::from("id"), CacheValue::Text(String::from("c1"))),
        (
            String::from("type"),
            CacheValue::Text(String::from("function")),
        ),
        (
            String::from("function"),
            CacheValue::Object(BTreeMap::from([
                (
                    String::from("name"),
                    CacheValue::Text(String::from("weather")),
                ),
                (
                    String::from("arguments"),
                    CacheValue::Text(String::from("{}")),
                ),
            ])),
        ),
    ]))
}

fn store_tool_call(state: &Arc<ServerState>, caller: Option<&UserAPIKeyAuth>) {
    let runtime = state.token_limits.as_ref().unwrap();
    let inputs = Inputs::load(state, &proxy_seam(state).unwrap()).unwrap();
    let config = inputs.routing_config(&state.config, runtime).unwrap();
    let view = ToolCallViews::view(config.tool_calls.as_ref(), caller);
    view.set("c1", cached_weather_call(), Ttl::Absent);
}

fn auth_with_user(user: &str) -> UserAPIKeyAuth {
    let fields = BTreeMap::from([(String::from("user_id"), JsonData::String(user.to_owned()))]);
    UserAPIKeyAuth::construct(AuthInput::Dict(fields)).unwrap()
}

fn assert_replayed_call(batches: &[Vec<Message>]) {
    assert_eq!(batches.len(), 1);
    let messages = &batches[0];
    assert_eq!(messages.len(), 2);
    assert_eq!(messages[0].role, "assistant");
    let calls = messages[0]
        .tool_calls
        .as_ref()
        .expect("the cached call is replayed");
    assert_eq!(calls.len(), 1);
    assert_eq!(calls[0].function.arguments, "{}");
    assert_eq!(messages[1].role, "tool");
    assert!(matches!(messages[1].tool_call_id.as_deref(), Some("c1")));
    assert!(matches!(&messages[1].content, Some(MessageContent::Text(text)) if text == "sunny"));
}

fn assert_tool_only(batches: &[Vec<Message>]) {
    assert_eq!(batches.len(), 1);
    let messages = &batches[0];
    assert_eq!(messages.len(), 1);
    assert_eq!(messages[0].role, "tool");
    assert!(messages[0].tool_calls.is_none());
    assert!(matches!(messages[0].tool_call_id.as_deref(), Some("c1")));
}

#[tokio::test]
async fn tool_call_cache_is_scoped_to_the_selection_caller() {
    let state = rich_state();
    assert!(install_router(&state, false));
    let owner = auth_with_user("owner");
    let stranger = auth_with_user("stranger");
    store_tool_call(&state, Some(&owner));
    assert_replayed_call(&count_for(&state, Some(&owner), &tool_request()).await);
    assert_tool_only(&count_for(&state, Some(&stranger), &forged_tool_request()).await);
    assert_tool_only(&count_for(&state, None, &forged_tool_request()).await);
}

#[tokio::test]
async fn unidentified_caller_shares_the_open_tool_cache() {
    let state = rich_state();
    assert!(install_router(&state, false));
    store_tool_call(&state, None);
    assert_replayed_call(&count_for(&state, None, &tool_request()).await);
}

#[tokio::test]
async fn master_key_state_keeps_unidentified_tool_calls_unshared() {
    let state = master_key_state();
    assert!(install_router(&state, false));
    store_tool_call(&state, None);
    assert_tool_only(&count_for(&state, None, &tool_request()).await);
    let owner = auth_with_user("owner");
    store_tool_call(&state, Some(&owner));
    assert_replayed_call(&count_for(&state, Some(&owner), &tool_request()).await);
}

fn routing_adapter(state: &Arc<ServerState>) -> RoutingAdapter {
    let runtime = state.token_limits.as_ref().unwrap();
    let inputs = Inputs::load(state, &proxy_seam(state).unwrap()).unwrap();
    let config = inputs.routing_config(&state.config, runtime).unwrap();
    let router_handle = Arc::clone(&state.shared.router);
    let source: Arc<dyn RouterSource> = router_handle;
    RoutingAdapter {
        source,
        config: Arc::new(config),
    }
}

#[test]
fn content_policy_fallbacks_block_content_filter() {
    let state = rich_state();
    assert!(install_router(&state, false));
    let adapter = routing_adapter(&state);
    let request = RequestMap::new();
    assert!(adapter.blocks("chat", &json(CONTENT_FILTER_RESPONSE), &request));
    assert!(!adapter.blocks("chat", &json(STOP_RESPONSE), &request));
}

#[test]
fn default_fallbacks_count_as_a_content_policy_target() {
    let state = fallback_state();
    assert!(install_router(&state, false));
    let adapter = routing_adapter(&state);
    let request = RequestMap::new();
    assert!(adapter.blocks("chat", &json(CONTENT_FILTER_RESPONSE), &request));
    let plain = base_state();
    assert!(install_router(&plain, false));
    let plain_adapter = routing_adapter(&plain);
    assert!(!plain_adapter.blocks("chat", &json(CONTENT_FILTER_RESPONSE), &request));
}

const RATE_LIMITED_CONFIG: &str = "model_list:\n  - model_name: chat\n    model_info:\n      id: dep-one\n    litellm_params:\n      model: openai/gpt-4o\n      api_base: http://127.0.0.1:1/v1\n      api_key: deployment-key\n      weight: 1\n      rpm: 1\n  - model_name: chat\n    model_info:\n      id: dep-two\n    litellm_params:\n      model: openai/gpt-4o-mini\n      api_base: http://127.0.0.1:1/v1\n      api_key: deployment-key\n      weight: 0\n      rpm: 1\nrouter_settings:\n  routing_strategy: simple-shuffle\n  allowed_fails: 0\n  cooldown_time: 7\n  optional_pre_call_checks: [enforce_model_rate_limits]\n";

// LiteLLM's refusal carries num_retries=0, so only a request's own num_retries walks on to the next deployment
#[tokio::test]
async fn rate_limited_deployment_is_cooled_and_the_retry_answers_from_the_other() {
    let state = state_from(RATE_LIMITED_CONFIG, &environment());
    assert!(install_router(&state, false));
    let target = stand_in(None);
    let completion = assembled(&state, &target);
    let request = json_request(
        r#"{"model":"chat","messages":[{"role":"user","content":"hi"}],"num_retries":1}"#,
    );
    let first = response_body(
        completion
            .acompletion(request.clone(), None, None)
            .await
            .unwrap(),
    );
    assert_eq!(hidden_model_id(&first), Some("dep-one"));
    let second = response_body(completion.acompletion(request, None, None).await.unwrap());
    assert_eq!(hidden_model_id(&second), Some("dep-two"));
    assert_eq!(
        target.seen_models(),
        vec![
            String::from("openai/gpt-4o"),
            String::from("openai/gpt-4o-mini")
        ]
    );
    let ids = vec![String::from("dep-one"), String::from("dep-two")];
    let services = Inputs::load(&state, &proxy_seam(&state).unwrap())
        .unwrap()
        .services;
    assert_eq!(
        services.cooling_deployments(&ids).await,
        vec![String::from("dep-one")]
    );
    assert_eq!(services.min_cooldown(&ids).to_bits(), 7.0_f64.to_bits());
}

#[tokio::test]
async fn metadata_keys_reach_the_assembled_answer() {
    let state = base_state();
    assert!(install_router(&state, false));
    let target = stand_in(None);
    let completion = assembled(&state, &target);
    let body = response_body(
        completion
            .acompletion(chat_request(), None, None)
            .await
            .unwrap(),
    );
    let hidden = response_hidden(&body);
    assert_eq!(
        hidden.get("litellm_model_name"),
        Some(&Json::Text(String::from("openai/gpt-4o")))
    );
    assert!(matches!(hidden.get("_response_ms"), Some(Json::Number(_))));
    assert!(matches!(
        hidden.get("callback_duration_ms"),
        Some(Json::Number(_))
    ));
    assert!(hidden.contains_key("litellm_call_id"));
    assert!(matches!(hidden.get("response_cost"), Some(Json::Number(_))));
    assert_eq!(hidden_model_id(&body), Some("dep-one"));
}

#[tokio::test]
async fn metadata_keys_reach_the_stream_seed() {
    let state = base_state();
    assert!(install_router(&state, false));
    let target = stand_in(None);
    let completion = assembled(&state, &target);
    let AsyncAnswer::Stream(stream) = completion
        .acompletion(stream_request(), None, None)
        .await
        .unwrap()
    else {
        panic!("the completion answered a response");
    };
    let hidden = stream.hidden_params();
    assert_eq!(
        hidden.get("litellm_model_name"),
        Some(&Json::Text(String::from("openai/gpt-4o")))
    );
    assert!(matches!(hidden.get("_response_ms"), Some(Json::Number(_))));
    assert!(matches!(hidden.get("response_cost"), Some(Json::Number(_))));
    assert_eq!(
        hidden.get("model_id"),
        Some(&Json::Text(String::from("dep-one")))
    );
}

// BASE_CONFIG weighs dep-one alone, so only the request's scoped weights can send a call to dep-two
#[tokio::test]
async fn scoped_weights_send_the_call_to_the_weighted_deployment() {
    let state = base_state();
    assert!(install_router(&state, false));
    let target = stand_in(None);
    let completion = assembled(&state, &target);
    let mut request = chat_request();
    request.insert(
        String::from("_router_weights"),
        json(r#"{"chat":{"dep-two":1}}"#),
    );
    let body = response_body(completion.acompletion(request, None, None).await.unwrap());
    assert_eq!(hidden_model_id(&body), Some("dep-two"));
    assert_eq!(
        target.seen_models(),
        vec![String::from("openai/gpt-4o-mini")]
    );
}
