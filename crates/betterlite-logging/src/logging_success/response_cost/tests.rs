#![cfg(test)]

use std::future::pending;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, RwLock};
use std::time::Duration;

use async_trait::async_trait;
use betterlite_config::sections::logging_privacy::Settings;
use betterlite_models::decisions::Json;
use betterlite_redact::secret::Redactor;
use chrono::{DateTime, FixedOffset};
use indexmap::IndexMap;
use rust_decimal::Decimal;

use crate::fields::payload::StandardLoggingPayload;
use crate::logging_state::correlation::{
    CorrelationContext, CorrelationSettings, CorrelationSetup,
};
use crate::logging_state::types::{CallbackPolicy, DynamicCallbacks, RequestLoggingFlags};
use crate::logging_state::{LoggingInit, LoggingState};
use crate::logging_success::handler::{SuccessHandler, async_success_handler, success_handler};
use crate::logging_success::ports::{
    StandardPayloadBuilder, StreamAssembler, SuccessClock, SuccessCost,
};
use crate::logging_success::types::{SuccessMode, SuccessRequest, SuccessResult};
use crate::registry::CallbackRegistry;

fn time(text: &str) -> DateTime<FixedOffset> {
    DateTime::parse_from_rfc3339(text).unwrap()
}

fn json(text: &str) -> Json {
    serde_json::from_str(text).unwrap()
}

fn state() -> LoggingState {
    let mut context = CorrelationContext::default();
    let settings = CorrelationSettings::default();
    LoggingState::new(
        LoggingInit {
            model: "gpt-4o".to_owned(),
            call_type: "completion".to_owned(),
            start_time: time("2024-01-01T00:00:00+00:00"),
            litellm_call_id: "call-1".to_owned(),
            function_id: "function-1".to_owned(),
            messages: None,
            stream: Some(false),
            litellm_trace_id: Some("trace-1".to_owned()),
            kwargs: IndexMap::new(),
            litellm_params: IndexMap::new(),
            callback_dynamic_params: IndexMap::new(),
            trusted_callback_vars: Vec::new(),
            standard_built_in_tools_params: IndexMap::new(),
            dynamic_callbacks: DynamicCallbacks::default(),
            applied_guardrails: None,
            request_logging: RequestLoggingFlags::default(),
            callback_policy: CallbackPolicy::default(),
        },
        CorrelationSetup {
            context: &mut context,
            settings,
        },
        &Redactor::new(16).unwrap(),
        || "generated-trace".to_owned(),
        || Duration::ZERO,
    )
    .unwrap()
}

fn request(result: SuccessResult) -> SuccessRequest {
    SuccessRequest {
        result,
        start_time: Some(time("2024-01-01T00:00:00+00:00")),
        end_time: Some(time("2024-01-01T00:00:01+00:00")),
        cache_hit: Some(false),
        prefer_async_handlers: false,
        standard_logging_object: None,
        guardrail_snapshot: None,
    }
}

fn chat(hidden: Option<Json>) -> SuccessResult {
    let mut fields = IndexMap::new();
    fields.insert("id".to_owned(), Json::Text("chatcmpl-1".to_owned()));
    fields.insert(
        "object".to_owned(),
        Json::Text("chat.completion".to_owned()),
    );
    if let Some(params) = hidden {
        fields.insert("_hidden_params".to_owned(), params);
    }
    SuccessResult::Chat(Json::Object(fields))
}

fn set_metadata(state: &mut LoggingState, value: Json) {
    state
        .litellm_params
        .insert("metadata".to_owned(), value.clone());
    if let Some(Json::Object(params)) = state.model_call_details.get_mut("litellm_params") {
        params.insert("metadata".to_owned(), value);
    }
}

fn details_metadata(state: &LoggingState) -> Option<&Json> {
    match state.model_call_details.get("litellm_params") {
        Some(Json::Object(params)) => params.get("metadata"),
        Some(Json::Null | Json::Bool(_) | Json::Number(_) | Json::Text(_) | Json::List(_))
        | None => None,
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct Observed {
    response_cost: Option<Json>,
    response_headers: Option<Json>,
    metadata: Option<Json>,
}

#[derive(Default)]
struct ObservedBuilder {
    calls: Mutex<Vec<Observed>>,
}

impl ObservedBuilder {
    fn calls(&self) -> Vec<Observed> {
        self.calls.lock().unwrap().clone()
    }
}

impl StandardPayloadBuilder for ObservedBuilder {
    fn build(
        &self,
        state: &LoggingState,
        _response: &Json,
        _start_time: DateTime<FixedOffset>,
        _end_time: DateTime<FixedOffset>,
    ) -> Option<StandardLoggingPayload> {
        self.calls.lock().unwrap().push(Observed {
            response_cost: state.model_call_details.get("response_cost").cloned(),
            response_headers: state.model_call_details.get("response_headers").cloned(),
            metadata: state.litellm_params.get("metadata").cloned(),
        });
        None
    }
}

struct FixedAssembler {
    complete: Option<Json>,
}

impl StreamAssembler for FixedAssembler {
    fn assemble(
        &self,
        _state: &LoggingState,
        _result: &SuccessResult,
        _mode: SuccessMode,
    ) -> Option<Json> {
        self.complete.clone()
    }
}

struct FixedClock {
    now: DateTime<FixedOffset>,
}

impl SuccessClock for FixedClock {
    fn now(&self) -> DateTime<FixedOffset> {
        self.now
    }
}

struct Harness {
    registry: RwLock<CallbackRegistry>,
    builder: ObservedBuilder,
    assembler: FixedAssembler,
    clock: FixedClock,
    known: Box<dyn Fn(&str) -> bool + Send + Sync>,
}

impl Harness {
    fn assembling(complete: Option<Json>) -> Self {
        Self {
            registry: RwLock::new(CallbackRegistry::new(16)),
            builder: ObservedBuilder::default(),
            assembler: FixedAssembler { complete },
            clock: FixedClock {
                now: time("2024-01-01T00:00:02+00:00"),
            },
            known: Box::new(|_name: &str| false),
        }
    }

    fn handler(&self, cost: Option<Arc<dyn SuccessCost>>) -> SuccessHandler<'_> {
        SuccessHandler {
            registry: &self.registry,
            payload_builder: &self.builder,
            stream_assembler: &self.assembler,
            clock: &self.clock,
            excluded_fields: &[],
            known_callback: self.known.as_ref(),
            privacy: Settings::default(),
            cost,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct SeenState {
    response_headers: Option<Json>,
    metadata: Option<Json>,
}

struct RecordingCost {
    answer: Option<Decimal>,
    pending: bool,
    response_calls: AtomicUsize,
    hidden_costs: Mutex<Vec<Decimal>>,
    seen: Mutex<Vec<SeenState>>,
}

impl RecordingCost {
    fn build(answer: Option<Decimal>, pending: bool) -> Arc<Self> {
        Arc::new(Self {
            answer,
            pending,
            response_calls: AtomicUsize::new(0),
            hidden_costs: Mutex::new(Vec::new()),
            seen: Mutex::new(Vec::new()),
        })
    }

    fn answering(answer: Decimal) -> Arc<Self> {
        Self::build(Some(answer), false)
    }

    fn without_answer() -> Arc<Self> {
        Self::build(None, false)
    }

    fn pending() -> Arc<Self> {
        Self::build(Some(Decimal::new(1, 1)), true)
    }

    fn response_calls(&self) -> usize {
        self.response_calls.load(Ordering::SeqCst)
    }

    fn hidden_costs(&self) -> Vec<Decimal> {
        self.hidden_costs.lock().unwrap().clone()
    }

    fn seen(&self) -> Vec<SeenState> {
        self.seen.lock().unwrap().clone()
    }
}

#[async_trait]
impl SuccessCost for RecordingCost {
    async fn response_cost(
        &self,
        state: &mut LoggingState,
        _result: &SuccessResult,
    ) -> Option<Decimal> {
        self.response_calls.fetch_add(1, Ordering::SeqCst);
        self.seen.lock().unwrap().push(SeenState {
            response_headers: state.model_call_details.get("response_headers").cloned(),
            metadata: state.litellm_params.get("metadata").cloned(),
        });
        if self.pending {
            pending::<()>().await;
        }
        self.answer
    }

    fn hidden_cost(&self, _state: &mut LoggingState, _result: &SuccessResult, cost: Decimal) {
        self.hidden_costs.lock().unwrap().push(cost);
    }
}

async fn run_async(
    harness: &Harness,
    state: &mut LoggingState,
    request: &SuccessRequest,
    cost: Option<Arc<dyn SuccessCost>>,
) {
    let handler = harness.handler(cost);
    let mut correlation = CorrelationContext::default();
    async_success_handler(&handler, state, &mut correlation, request).await;
}

#[tokio::test]
async fn success_cost_cache_hit_writes_zero_and_skips_port() {
    let harness = Harness::assembling(None);
    let recording = RecordingCost::answering(Decimal::new(9, 1));
    let port: Arc<dyn SuccessCost> = Arc::<RecordingCost>::clone(&recording);
    let mut state = state();
    let mut call = request(chat(Some(json(r#"{"response_cost": 0.42}"#))));
    call.cache_hit = Some(true);
    run_async(&harness, &mut state, &call, Some(port)).await;
    assert_eq!(recording.response_calls(), 0);
    assert!(recording.hidden_costs().is_empty());
    assert_eq!(
        state.model_call_details.get("response_cost"),
        Some(&json("0.0"))
    );
}

#[tokio::test]
async fn success_cost_hidden_cost_wins_and_runs_hidden_cost() {
    let harness = Harness::assembling(None);
    let recording = RecordingCost::answering(Decimal::new(9, 1));
    let port: Arc<dyn SuccessCost> = Arc::<RecordingCost>::clone(&recording);
    let mut state = state();
    let call = request(chat(Some(json(r#"{"response_cost": 0.42}"#))));
    run_async(&harness, &mut state, &call, Some(port)).await;
    assert_eq!(recording.response_calls(), 0);
    assert_eq!(recording.hidden_costs(), vec![Decimal::new(42, 2)]);
    assert_eq!(
        state.model_call_details.get("response_cost"),
        Some(&json("0.42"))
    );
}

#[tokio::test]
async fn success_cost_hidden_null_writes_null_without_calculator() {
    let harness = Harness::assembling(None);
    let recording = RecordingCost::answering(Decimal::new(9, 1));
    let port: Arc<dyn SuccessCost> = Arc::<RecordingCost>::clone(&recording);
    let mut state = state();
    let call = request(chat(Some(json(r#"{"response_cost": null}"#))));
    run_async(&harness, &mut state, &call, Some(port)).await;
    assert_eq!(recording.response_calls(), 0);
    assert!(recording.hidden_costs().is_empty());
    assert_eq!(
        state.model_call_details.get("response_cost"),
        Some(&Json::Null)
    );
}

#[tokio::test]
async fn success_cost_existing_nonzero_is_kept() {
    let harness = Harness::assembling(None);
    let recording = RecordingCost::answering(Decimal::new(9, 1));
    let port: Arc<dyn SuccessCost> = Arc::<RecordingCost>::clone(&recording);
    let mut state = state();
    state
        .model_call_details
        .insert("response_cost".to_owned(), json("0.25"));
    let call = request(chat(None));
    run_async(&harness, &mut state, &call, Some(port)).await;
    assert_eq!(recording.response_calls(), 0);
    assert_eq!(
        state.model_call_details.get("response_cost"),
        Some(&json("0.25"))
    );
}

#[tokio::test]
async fn success_cost_existing_zero_is_priced_again() {
    let harness = Harness::assembling(None);
    let recording = RecordingCost::answering(Decimal::new(75, 2));
    let port: Arc<dyn SuccessCost> = Arc::<RecordingCost>::clone(&recording);
    let mut state = state();
    state
        .model_call_details
        .insert("response_cost".to_owned(), json("0"));
    let call = request(chat(None));
    run_async(&harness, &mut state, &call, Some(port)).await;
    assert_eq!(recording.response_calls(), 1);
    assert_eq!(
        state.model_call_details.get("response_cost"),
        Some(&json("0.75"))
    );
}

#[tokio::test]
async fn success_cost_existing_null_is_priced_again() {
    let harness = Harness::assembling(None);
    let recording = RecordingCost::answering(Decimal::new(5, 1));
    let port: Arc<dyn SuccessCost> = Arc::<RecordingCost>::clone(&recording);
    let mut state = state();
    state
        .model_call_details
        .insert("response_cost".to_owned(), Json::Null);
    let call = request(chat(None));
    run_async(&harness, &mut state, &call, Some(port)).await;
    assert_eq!(recording.response_calls(), 1);
    assert_eq!(
        state.model_call_details.get("response_cost"),
        Some(&json("0.5"))
    );
}

#[tokio::test]
async fn success_cost_chat_result_without_key_calls_port() {
    let harness = Harness::assembling(None);
    let recording = RecordingCost::answering(Decimal::new(5, 1));
    let port: Arc<dyn SuccessCost> = Arc::<RecordingCost>::clone(&recording);
    let mut state = state();
    let call = request(chat(None));
    run_async(&harness, &mut state, &call, Some(port)).await;
    assert_eq!(recording.response_calls(), 1);
    assert!(recording.hidden_costs().is_empty());
    assert_eq!(
        state.model_call_details.get("response_cost"),
        Some(&json("0.5"))
    );
}

#[tokio::test]
async fn success_cost_embeddings_result_uses_hidden_params() {
    let harness = Harness::assembling(None);
    let recording = RecordingCost::answering(Decimal::new(9, 1));
    let port: Arc<dyn SuccessCost> = Arc::<RecordingCost>::clone(&recording);
    let mut state = state();
    let result = SuccessResult::Embeddings(json(r#"{"_hidden_params": {"response_cost": 0.3}}"#));
    let call = request(result);
    run_async(&harness, &mut state, &call, Some(port)).await;
    assert_eq!(recording.response_calls(), 0);
    assert_eq!(recording.hidden_costs(), vec![Decimal::new(3, 1)]);
    assert_eq!(
        state.model_call_details.get("response_cost"),
        Some(&json("0.3"))
    );
}

#[tokio::test]
async fn success_cost_other_result_with_hidden_key_calls_port() {
    let harness = Harness::assembling(None);
    let recording = RecordingCost::answering(Decimal::new(6, 1));
    let port: Arc<dyn SuccessCost> = Arc::<RecordingCost>::clone(&recording);
    let mut state = state();
    let result = SuccessResult::Other(json(
        r#"{"_hidden_params": {"response_cost": 0.42, "headers": {"x-one": "1"}}}"#,
    ));
    let call = request(result);
    run_async(&harness, &mut state, &call, Some(port)).await;
    assert_eq!(recording.response_calls(), 1);
    assert!(recording.hidden_costs().is_empty());
    assert_eq!(
        state.model_call_details.get("response_cost"),
        Some(&json("0.6"))
    );
    assert_eq!(state.model_call_details.get("response_headers"), None);
    assert_eq!(state.litellm_params.get("metadata"), None);
}

#[tokio::test]
async fn success_cost_provider_headers_surface() {
    let harness = Harness::assembling(None);
    let port: Arc<dyn SuccessCost> = RecordingCost::answering(Decimal::new(1, 1));
    let mut state = state();
    let call = request(chat(Some(json(
        r#"{"headers": {"x-one": "a", "x-two": "b"}}"#,
    ))));
    run_async(&harness, &mut state, &call, Some(port)).await;
    assert_eq!(
        state.model_call_details.get("response_headers"),
        Some(&json(r#"{"x-one": "a", "x-two": "b"}"#))
    );
}

#[tokio::test]
async fn success_cost_existing_response_headers_are_kept() {
    let harness = Harness::assembling(None);
    let mut state = state();
    state
        .model_call_details
        .insert("response_headers".to_owned(), json(r#"{"x-own": "mine"}"#));
    let call = request(chat(Some(json(r#"{"headers": {"x-one": "a"}}"#))));
    run_async(&harness, &mut state, &call, None).await;
    assert_eq!(
        state.model_call_details.get("response_headers"),
        Some(&json(r#"{"x-own": "mine"}"#))
    );
}

#[tokio::test]
async fn success_cost_null_response_headers_are_replaced() {
    let harness = Harness::assembling(None);
    let mut state = state();
    state
        .model_call_details
        .insert("response_headers".to_owned(), Json::Null);
    let call = request(chat(Some(json(r#"{"headers": {"x-one": "a"}}"#))));
    run_async(&harness, &mut state, &call, None).await;
    assert_eq!(
        state.model_call_details.get("response_headers"),
        Some(&json(r#"{"x-one": "a"}"#))
    );
}

#[tokio::test]
async fn success_cost_non_string_header_leaves_headers_unset() {
    let harness = Harness::assembling(None);
    let mut state = state();
    let call = request(chat(Some(json(
        r#"{"headers": {"x-one": "a", "x-two": 2}}"#,
    ))));
    run_async(&harness, &mut state, &call, None).await;
    assert_eq!(state.model_call_details.get("response_headers"), None);
}

#[tokio::test]
async fn success_cost_empty_headers_surface_empty_object() {
    let harness = Harness::assembling(None);
    let mut state = state();
    let call = request(chat(Some(json(r#"{"headers": {}}"#))));
    run_async(&harness, &mut state, &call, None).await;
    assert_eq!(
        state.model_call_details.get("response_headers"),
        Some(&Json::Object(IndexMap::new()))
    );
}

#[tokio::test]
async fn success_cost_metadata_hidden_params_created_when_null() {
    let harness = Harness::assembling(None);
    let mut state = state();
    set_metadata(&mut state, Json::Null);
    let hidden = json(r#"{"custom": "yes"}"#);
    let call = request(chat(Some(hidden)));
    run_async(&harness, &mut state, &call, None).await;
    let expected = json(r#"{"hidden_params": {"custom": "yes"}}"#);
    assert_eq!(state.litellm_params.get("metadata"), Some(&expected));
    assert_eq!(details_metadata(&state), Some(&expected));
}

#[tokio::test]
async fn success_cost_metadata_hidden_params_created_when_absent() {
    let harness = Harness::assembling(None);
    let mut state = state();
    let hidden = json(r#"{"custom": "yes"}"#);
    let call = request(chat(Some(hidden)));
    run_async(&harness, &mut state, &call, None).await;
    let expected = json(r#"{"hidden_params": {"custom": "yes"}}"#);
    assert_eq!(state.litellm_params.get("metadata"), Some(&expected));
    assert_eq!(details_metadata(&state), Some(&expected));
}

#[tokio::test]
async fn success_cost_metadata_existing_values_are_kept() {
    let harness = Harness::assembling(None);
    let mut state = state();
    set_metadata(&mut state, json(r#"{"team": "x"}"#));
    let hidden = json(r#"{"custom": "yes"}"#);
    let call = request(chat(Some(hidden)));
    run_async(&harness, &mut state, &call, None).await;
    let expected = json(r#"{"team": "x", "hidden_params": {"custom": "yes"}}"#);
    assert_eq!(state.litellm_params.get("metadata"), Some(&expected));
}

#[tokio::test]
async fn success_cost_empty_hidden_params_leave_metadata_untouched() {
    let harness = Harness::assembling(None);
    let mut state = state();
    set_metadata(&mut state, Json::Null);
    let call = request(chat(Some(json("{}"))));
    run_async(&harness, &mut state, &call, None).await;
    assert_eq!(state.litellm_params.get("metadata"), Some(&Json::Null));
    assert_eq!(details_metadata(&state), Some(&Json::Null));
}

#[tokio::test]
async fn success_cost_missing_litellm_params_skips_metadata() {
    let harness = Harness::assembling(None);
    let mut state = state();
    state
        .model_call_details
        .insert("litellm_params".to_owned(), Json::Null);
    let hidden = json(r#"{"custom": "yes"}"#);
    let call = request(chat(Some(hidden)));
    run_async(&harness, &mut state, &call, None).await;
    assert_eq!(state.litellm_params.get("metadata"), None);
    assert_eq!(
        state.model_call_details.get("litellm_params"),
        Some(&Json::Null)
    );
}

#[tokio::test]
async fn success_cost_port_runs_after_headers_and_metadata() {
    let harness = Harness::assembling(None);
    let recording = RecordingCost::answering(Decimal::new(5, 1));
    let port: Arc<dyn SuccessCost> = Arc::<RecordingCost>::clone(&recording);
    let mut state = state();
    let call = request(chat(Some(json(
        r#"{"headers": {"x-one": "a"}, "custom": "yes"}"#,
    ))));
    run_async(&harness, &mut state, &call, Some(port)).await;
    let seen = recording.seen();
    assert_eq!(seen.len(), 1);
    let Some(first) = seen.first() else {
        panic!("the cost port ran once");
    };
    assert_eq!(first.response_headers, Some(json(r#"{"x-one": "a"}"#)));
    assert_eq!(
        first.metadata,
        Some(json(
            r#"{"hidden_params": {"headers": {"x-one": "a"}, "custom": "yes"}}"#
        ))
    );
}

#[tokio::test]
async fn success_cost_step_runs_before_payload_build() {
    let harness = Harness::assembling(None);
    let port: Arc<dyn SuccessCost> = RecordingCost::answering(Decimal::new(5, 1));
    let mut state = state();
    let call = request(chat(Some(json(r#"{"headers": {"x-one": "a"}}"#))));
    run_async(&harness, &mut state, &call, Some(port)).await;
    let builds = harness.builder.calls();
    assert_eq!(builds.len(), 1);
    let Some(first) = builds.first() else {
        panic!("the payload builder ran once");
    };
    assert_eq!(first.response_cost, Some(json("0.5")));
    assert_eq!(first.response_headers, Some(json(r#"{"x-one": "a"}"#)));
}

#[tokio::test]
async fn success_cost_none_port_cache_hit_writes_zero() {
    let harness = Harness::assembling(None);
    let mut state = state();
    let mut call = request(chat(None));
    call.cache_hit = Some(true);
    run_async(&harness, &mut state, &call, None).await;
    assert_eq!(
        state.model_call_details.get("response_cost"),
        Some(&json("0.0"))
    );
}

#[tokio::test]
async fn success_cost_none_port_hidden_cost_written() {
    let harness = Harness::assembling(None);
    let mut state = state();
    let call = request(chat(Some(json(r#"{"response_cost": 0.42}"#))));
    run_async(&harness, &mut state, &call, None).await;
    assert_eq!(
        state.model_call_details.get("response_cost"),
        Some(&json("0.42"))
    );
}

#[tokio::test]
async fn success_cost_none_port_seeds_null() {
    let harness = Harness::assembling(None);
    let mut state = state();
    let call = request(chat(None));
    run_async(&harness, &mut state, &call, None).await;
    assert_eq!(
        state.model_call_details.get("response_cost"),
        Some(&Json::Null)
    );
}

#[tokio::test]
async fn success_cost_none_port_keeps_existing_cost() {
    let harness = Harness::assembling(None);
    let mut state = state();
    state
        .model_call_details
        .insert("response_cost".to_owned(), json("0"));
    let call = request(chat(None));
    run_async(&harness, &mut state, &call, None).await;
    assert_eq!(
        state.model_call_details.get("response_cost"),
        Some(&json("0"))
    );
}

#[tokio::test]
async fn success_cost_port_without_answer_writes_null() {
    let harness = Harness::assembling(None);
    let recording = RecordingCost::without_answer();
    let port: Arc<dyn SuccessCost> = Arc::<RecordingCost>::clone(&recording);
    let mut state = state();
    state
        .model_call_details
        .insert("response_cost".to_owned(), json("0"));
    let call = request(chat(None));
    run_async(&harness, &mut state, &call, Some(port)).await;
    assert_eq!(recording.response_calls(), 1);
    assert_eq!(
        state.model_call_details.get("response_cost"),
        Some(&Json::Null)
    );
}

#[tokio::test]
async fn success_cost_computed_zero_is_written_with_fraction() {
    let harness = Harness::assembling(None);
    let port: Arc<dyn SuccessCost> = RecordingCost::answering(Decimal::ZERO);
    let mut state = state();
    let call = request(chat(None));
    run_async(&harness, &mut state, &call, Some(port)).await;
    assert_eq!(
        state.model_call_details.get("response_cost"),
        Some(&json("0.0"))
    );
}

#[test]
fn success_cost_sync_path_takes_ready_answer() {
    let harness = Harness::assembling(None);
    let recording = RecordingCost::answering(Decimal::new(5, 1));
    let port: Arc<dyn SuccessCost> = Arc::<RecordingCost>::clone(&recording);
    let mut state = state();
    let call = request(chat(None));
    let handler = harness.handler(Some(port));
    let mut correlation = CorrelationContext::default();
    success_handler(&handler, &mut state, &mut correlation, &call);
    assert_eq!(recording.response_calls(), 1);
    assert_eq!(
        state.model_call_details.get("response_cost"),
        Some(&json("0.5"))
    );
    let builds = harness.builder.calls();
    assert_eq!(builds.len(), 1);
    let Some(first) = builds.first() else {
        panic!("the payload builder ran once");
    };
    assert_eq!(first.response_cost, Some(json("0.5")));
}

#[test]
fn success_cost_sync_path_keeps_stored_cost_while_pending() {
    let harness = Harness::assembling(None);
    let recording = RecordingCost::pending();
    let port: Arc<dyn SuccessCost> = Arc::<RecordingCost>::clone(&recording);
    let mut state = state();
    state
        .model_call_details
        .insert("response_cost".to_owned(), json("0"));
    let call = request(chat(None));
    let handler = harness.handler(Some(port));
    let mut correlation = CorrelationContext::default();
    success_handler(&handler, &mut state, &mut correlation, &call);
    assert_eq!(recording.response_calls(), 1);
    assert_eq!(
        state.model_call_details.get("response_cost"),
        Some(&json("0"))
    );
}

#[test]
fn success_cost_sync_pending_without_stored_cost_seeds_null() {
    let harness = Harness::assembling(None);
    let recording = RecordingCost::pending();
    let port: Arc<dyn SuccessCost> = Arc::<RecordingCost>::clone(&recording);
    let mut state = state();
    let call = request(chat(None));
    let handler = harness.handler(Some(port));
    let mut correlation = CorrelationContext::default();
    success_handler(&handler, &mut state, &mut correlation, &call);
    assert_eq!(recording.response_calls(), 1);
    assert_eq!(
        state.model_call_details.get("response_cost"),
        Some(&Json::Null)
    );
}

fn streaming_state() -> LoggingState {
    let mut streaming = state();
    streaming.stream = Some(true);
    streaming
}

fn assembled(hidden: &str) -> Json {
    json(&format!(
        r#"{{"id": "chatcmpl-1", "object": "chat.completion", "_hidden_params": {hidden}}}"#
    ))
}

fn hidden_metadata(state: &LoggingState) -> Option<Json> {
    match state.litellm_params.get("metadata") {
        Some(Json::Object(metadata)) => metadata.get("hidden_params").cloned(),
        Some(Json::Null | Json::Bool(_) | Json::Number(_) | Json::Text(_) | Json::List(_))
        | None => None,
    }
}

fn run_sync(harness: &Harness, state: &mut LoggingState, cost: Option<Arc<dyn SuccessCost>>) {
    let handler = harness.handler(cost);
    let mut correlation = CorrelationContext::default();
    success_handler(&handler, state, &mut correlation, &request(chat(None)));
}

#[tokio::test]
async fn success_cost_stream_async_prices_the_assembled_response() {
    let harness = Harness::assembling(Some(assembled(r#"{"headers": {"x-one": "a"}}"#)));
    let recording = RecordingCost::answering(Decimal::new(5, 1));
    let port: Arc<dyn SuccessCost> = Arc::<RecordingCost>::clone(&recording);
    let mut state = streaming_state();
    run_async(&harness, &mut state, &request(chat(None)), Some(port)).await;
    assert_eq!(recording.response_calls(), 1);
    assert_eq!(
        recording.seen(),
        vec![SeenState {
            response_headers: Some(json(r#"{"x-one": "a"}"#)),
            metadata: None,
        }]
    );
    assert_eq!(
        state.model_call_details.get("response_cost"),
        Some(&json("0.5"))
    );
    let builds = harness.builder.calls();
    let Some(last) = builds.last() else {
        panic!("the payload builder ran");
    };
    assert_eq!(last.response_cost, Some(json("0.5")));
}

#[test]
fn success_cost_stream_sync_prices_the_assembled_response() {
    let harness = Harness::assembling(Some(assembled("{}")));
    let recording = RecordingCost::answering(Decimal::new(5, 1));
    let port: Arc<dyn SuccessCost> = Arc::<RecordingCost>::clone(&recording);
    let mut state = streaming_state();
    run_sync(&harness, &mut state, Some(port));
    assert_eq!(recording.response_calls(), 1);
    assert_eq!(
        state.model_call_details.get("response_cost"),
        Some(&json("0.5"))
    );
}

#[test]
fn success_cost_stream_sync_pending_port_keeps_the_seeded_null() {
    let harness = Harness::assembling(Some(assembled("{}")));
    let recording = RecordingCost::pending();
    let port: Arc<dyn SuccessCost> = Arc::<RecordingCost>::clone(&recording);
    let mut state = streaming_state();
    run_sync(&harness, &mut state, Some(port));
    assert_eq!(recording.response_calls(), 1);
    assert_eq!(
        state.model_call_details.get("response_cost"),
        Some(&Json::Null)
    );
}

#[tokio::test]
async fn success_cost_stream_cache_hit_writes_zero_without_the_port() {
    let harness = Harness::assembling(Some(assembled("{}")));
    let mut state = streaming_state();
    let mut call = request(chat(None));
    call.cache_hit = Some(true);
    run_async(&harness, &mut state, &call, None).await;
    assert_eq!(
        state.model_call_details.get("response_cost"),
        Some(&json("0.0"))
    );
}

#[tokio::test]
async fn success_cost_stream_cache_hit_skips_the_port() {
    let harness = Harness::assembling(Some(assembled("{}")));
    let recording = RecordingCost::answering(Decimal::new(5, 1));
    let port: Arc<dyn SuccessCost> = Arc::<RecordingCost>::clone(&recording);
    let mut state = streaming_state();
    let mut call = request(chat(None));
    call.cache_hit = Some(true);
    run_async(&harness, &mut state, &call, Some(port)).await;
    assert_eq!(recording.response_calls(), 0);
    assert_eq!(
        state.model_call_details.get("response_cost"),
        Some(&json("0.0"))
    );
}

#[tokio::test]
async fn success_cost_stream_port_without_answer_stores_null() {
    let harness = Harness::assembling(Some(assembled("{}")));
    let recording = RecordingCost::without_answer();
    let port: Arc<dyn SuccessCost> = Arc::<RecordingCost>::clone(&recording);
    let mut state = streaming_state();
    state
        .model_call_details
        .insert("response_cost".to_owned(), json("0.25"));
    run_async(&harness, &mut state, &request(chat(None)), Some(port)).await;
    assert_eq!(recording.response_calls(), 1);
    assert_eq!(
        state.model_call_details.get("response_cost"),
        Some(&Json::Null)
    );
}

#[tokio::test]
async fn success_cost_stream_merge_fills_the_logged_cost_into_a_null_one() {
    let harness = Harness::assembling(Some(assembled(
        r#"{"model_id": "m1", "response_cost": null}"#,
    )));
    let port: Arc<dyn SuccessCost> = RecordingCost::answering(Decimal::new(5, 1));
    let mut state = streaming_state();
    run_async(&harness, &mut state, &request(chat(None)), Some(port)).await;
    assert_eq!(
        hidden_metadata(&state),
        Some(json(r#"{"model_id": "m1", "response_cost": 0.5}"#))
    );
    assert_eq!(
        state
            .model_call_details
            .get("async_complete_streaming_response"),
        Some(&assembled(r#"{"model_id": "m1", "response_cost": null}"#))
    );
}

#[tokio::test]
async fn success_cost_stream_merge_keeps_the_response_own_cost() {
    let harness = Harness::assembling(Some(assembled(r#"{"response_cost": 0.3}"#)));
    let port: Arc<dyn SuccessCost> = RecordingCost::answering(Decimal::new(5, 1));
    let mut state = streaming_state();
    run_async(&harness, &mut state, &request(chat(None)), Some(port)).await;
    assert_eq!(
        hidden_metadata(&state),
        Some(json(r#"{"response_cost": 0.3}"#))
    );
}

#[tokio::test]
async fn success_cost_stream_merge_skips_empty_hidden_params() {
    let harness = Harness::assembling(Some(assembled("{}")));
    let port: Arc<dyn SuccessCost> = RecordingCost::answering(Decimal::new(5, 1));
    let mut state = streaming_state();
    run_async(&harness, &mut state, &request(chat(None)), Some(port)).await;
    assert_eq!(state.litellm_params.get("metadata"), None);
}

#[tokio::test]
async fn success_cost_stream_merge_without_a_logged_cost_keeps_the_null() {
    let harness = Harness::assembling(Some(assembled(r#"{"response_cost": null}"#)));
    let port: Arc<dyn SuccessCost> = RecordingCost::without_answer();
    let mut state = streaming_state();
    run_async(&harness, &mut state, &request(chat(None)), Some(port)).await;
    assert_eq!(
        hidden_metadata(&state),
        Some(json(r#"{"response_cost": null}"#))
    );
}

#[test]
fn success_cost_stream_sync_delegates_cache_hits_and_merges_before_the_payload() {
    let response = assembled(r#"{"headers":{"x-id":"id"}}"#);
    let harness = Harness::assembling(Some(response.clone()));
    let recording = RecordingCost::answering(Decimal::ZERO);
    let port: Arc<dyn SuccessCost> = Arc::<RecordingCost>::clone(&recording);
    let mut state = streaming_state();
    set_metadata(
        &mut state,
        json(r#"{"team":"one","hidden_params":{"old":true}}"#),
    );
    let mut call = request(chat(None));
    call.cache_hit = Some(true);
    success_handler(
        &harness.handler(Some(port)),
        &mut state,
        &mut CorrelationContext::default(),
        &call,
    );
    assert_eq!(recording.response_calls(), 1);
    assert_eq!(
        state.model_call_details.get("complete_streaming_response"),
        Some(&response)
    );
    let merged =
        json(r#"{"team":"one","hidden_params":{"headers":{"x-id":"id"},"response_cost":0.0}}"#);
    assert_eq!(details_metadata(&state), Some(&merged));
    assert_eq!(state.litellm_params.get("metadata"), Some(&merged));
    let builds = harness.builder.calls();
    let payload = builds.last().unwrap();
    assert_eq!(payload.metadata, Some(merged));
    assert_eq!(payload.response_headers, Some(json(r#"{"x-id":"id"}"#)));
    assert_eq!(payload.response_cost, Some(json("0.0")));
}

#[tokio::test]
async fn success_cost_stream_missing_litellm_params_skips_only_the_merge() {
    let harness = Harness::assembling(Some(assembled(r#"{"model_id":"m"}"#)));
    let mut state = streaming_state();
    state
        .model_call_details
        .insert("litellm_params".to_owned(), Json::Null);
    let port: Arc<dyn SuccessCost> = RecordingCost::answering(Decimal::ONE);
    run_async(&harness, &mut state, &request(chat(None)), Some(port)).await;
    assert_eq!(
        state.model_call_details.get("litellm_params"),
        Some(&Json::Null)
    );
    assert_eq!(hidden_metadata(&state), None);
    assert_eq!(
        state.model_call_details.get("response_cost"),
        Some(&json("1.0"))
    );
}
