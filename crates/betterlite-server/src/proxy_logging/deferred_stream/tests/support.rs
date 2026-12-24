use std::collections::{BTreeMap, BTreeSet};
use std::error::Error;
use std::future::ready;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::{Duration, SystemTime};

use async_trait::async_trait;
use betterlite_auth::resolved_key::auth::{AuthInput, UserAPIKeyAuth};
use betterlite_config::sections::guardrail_identity::item::GuardrailValue;
use betterlite_config::sections::guardrail_params::mode::LitellmParamsMode;
use betterlite_config::sections::settings::JsonValue;
use betterlite_core::api::responses_tool_results::caller_store::ToolCallStore;
use betterlite_core::cost::recording::PortFailure;
use betterlite_core::guardrails::streaming_rewrite::shapes::{RequestData, StreamItem};
use betterlite_core::guardrails::streaming_rewrite::traits::UserApiKey;
use betterlite_guardrails::guardrail_base::GuardrailBase;
use betterlite_guardrails::guardrail_base::failure::GuardrailFailure;
use betterlite_guardrails::guardrail_base::settings::GuardrailSettings;
use betterlite_guardrails::guardrail_deployment::hook_target::PreCallOutcome;
use betterlite_guardrails::guardrail_deployment::markers::PreCallToken;
use betterlite_logging::logging_state::correlation::{
    CorrelationContext, CorrelationSettings, CorrelationSetup,
};
use betterlite_logging::logging_state::types::{
    CallbackPolicy, DynamicCallbacks, RequestLoggingFlags,
};
use betterlite_logging::logging_state::{LoggingInit, LoggingState};
use betterlite_logging::logging_success::types::{SuccessError, SuccessRequest};
use betterlite_logging::passthrough_stream_lifecycle::ports::{
    StreamJobKind, StreamLoggingJob, StreamLoggingQueue,
};
use betterlite_logging::worker::Admission;
use betterlite_models::decisions::Json;
use betterlite_openai::openai_base_config::Object as JsonMap;
use betterlite_policy::pipeline::PipelineExecutionResult;
use betterlite_policy::response_retrieval::PolicyPipelines;
use betterlite_redact::secret::Redactor;
use chrono::DateTime;
use futures_util::future::BoxFuture;
use futures_util::stream;
use indexmap::IndexMap;
use rust_decimal::Decimal;
use tokio_util::task::TaskTracker;

use super::super::arming::{StreamArm, StreamProducer, arm_deferred_stream_dispatch};
use super::super::{DeferredGuardrailSource, DeferredGuardrails, DeferredSuccess, RequestParking};
use crate::guardrails::callback_caps::errors::{GuardrailGateError, ProxyHookError};
use crate::guardrails::callback_caps::traits::{
    GuardrailCallback, GuardrailEvent, HeaderHooks, HookOverrides, PostCallHooks, ProxyCallback,
    ProxyCallbackSource, RequestHooks, StreamingHooks, pass_through,
};
use crate::guardrails::catalog_apply::ports::NoSpans;
use crate::guardrails::hook_execution::execute::{
    BalanceError, GuardrailBalancer, GuardrailBases, HookAnswer, HookExecution, UnifiedCall,
    UnifiedHooks,
};
use crate::guardrails::pipeline_execution::PipelineExecution;
use crate::guardrails::pipeline_executor::executor::PipelineExecutor;
use crate::guardrails::pipeline_executor::hooks::{
    HookFuture, OwnGuardrailHooks, OwnPostCall, OwnPreCall, PipelineUnifiedHooks,
    RegisteredGuardrails, StepGuardrail,
};
use crate::guardrails::pipeline_slots::streaming::{PipelineCallbacks, StreamingSupport};
use crate::guardrails::post_call_hooks::chunk::StreamTranslation;
use crate::guardrails::proxy_stream_wrapper::env::{
    HookStream, ItemStream, IteratorCall, PipelineSource, PipelineStop, SharedRequestData,
};
use crate::guardrails::unified_guardrail::apply_record::InvocationClock;
use crate::guardrails::unified_guardrail::hooks::{
    CallResponse, GuardrailToRun, HookRequest, InputCall,
};
use crate::guardrails::unified_guardrail::recorder::MetadataGuardrailRecorder;
use crate::pass_through_logging::response_costing::{ResponseCostRequest, ResponseCostService};
use crate::pre_call::route_type::RouteType;
use crate::proxy_logging::session_hooks::fields::CallerToolCallStore;
use crate::proxy_logging::stream_guardrails::{CallbackContract, StreamParts, StreamTranslations};

pub(crate) fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

pub(crate) fn object(pairs: &[(&str, Json)]) -> Json {
    Json::Object(
        pairs
            .iter()
            .map(|(name, value)| ((*name).to_owned(), value.clone()))
            .collect(),
    )
}

pub(crate) fn text(value: &str) -> Json {
    Json::Text(value.to_owned())
}

pub(crate) fn assembled_response() -> Json {
    object(&[
        ("object", text("chat.completion")),
        ("id", text("chatcmpl-parked")),
    ])
}

pub(crate) fn stream_state() -> LoggingState {
    let init = LoggingInit {
        model: "gpt-4o".to_owned(),
        call_type: "acompletion".to_owned(),
        start_time: DateTime::parse_from_rfc3339("2026-01-01T00:00:00+00:00")
            .expect("the start time"),
        litellm_call_id: "call-deferred".to_owned(),
        function_id: "function-deferred".to_owned(),
        messages: None,
        stream: Some(true),
        litellm_trace_id: Some("trace-deferred".to_owned()),
        kwargs: IndexMap::new(),
        litellm_params: IndexMap::new(),
        callback_dynamic_params: IndexMap::new(),
        trusted_callback_vars: Vec::new(),
        standard_built_in_tools_params: IndexMap::new(),
        dynamic_callbacks: DynamicCallbacks::default(),
        applied_guardrails: None,
        request_logging: RequestLoggingFlags::default(),
        callback_policy: CallbackPolicy::default(),
    };
    let mut context = CorrelationContext::default();
    LoggingState::new(
        init,
        CorrelationSetup {
            context: &mut context,
            settings: CorrelationSettings::default(),
        },
        &Redactor::new(16).expect("the redactor"),
        || "trace-generated".to_owned(),
        || Duration::ZERO,
    )
    .expect("the logging state")
}

pub(crate) fn caller_key() -> Arc<UserAPIKeyAuth> {
    Arc::new(UserAPIKeyAuth::construct(AuthInput::Dict(BTreeMap::new())).expect("the key"))
}

// The cost the failure row is billed with; None makes the calculator refuse
pub(crate) struct FixedCost(pub(crate) Option<Decimal>);

impl ResponseCostService for FixedCost {
    fn completion_cost(&self, _request: &ResponseCostRequest<'_>) -> Result<Decimal, PortFailure> {
        self.0
            .ok_or_else(|| Box::<dyn Error + Send + Sync>::from("the model has no price"))
    }
}

// What one success dispatch received, and the logging metadata it would build the spend log from
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Dispatched {
    pub(crate) response: Json,
    pub(crate) cache_hit: Option<bool>,
    pub(crate) prefer_async_handlers: bool,
    pub(crate) timed: bool,
    pub(crate) metadata: Option<Json>,
    pub(crate) call_params: Option<Json>,
}

pub(crate) struct RecordedSuccess {
    pub(crate) state: Arc<Mutex<LoggingState>>,
    pub(crate) dispatched: Mutex<Vec<Dispatched>>,
}

impl DeferredSuccess for RecordedSuccess {
    fn dispatch_success_handlers(
        self: Arc<Self>,
        request: SuccessRequest,
    ) -> BoxFuture<'static, Result<(), SuccessError>> {
        Box::pin(async move {
            let state = lock(&self.state);
            let metadata = state.litellm_params.get("metadata").cloned();
            let call_params = state.model_call_details.get("litellm_params").cloned();
            drop(state);
            lock(&self.dispatched).push(Dispatched {
                response: request.result.response().clone(),
                cache_hit: request.cache_hit,
                prefer_async_handlers: request.prefer_async_handlers,
                timed: request.start_time.is_some() || request.end_time.is_some(),
                metadata,
                call_params,
            });
            Ok(())
        })
    }
}

#[derive(Default)]
pub(crate) struct RecordedQueue {
    pub(crate) jobs: Mutex<Vec<StreamLoggingJob>>,
}

impl StreamLoggingQueue for RecordedQueue {
    fn submit(&self, job: StreamLoggingJob) -> Admission {
        lock(&self.jobs).push(job);
        Admission::Accepted
    }
}

pub(crate) fn flagged_job(ran: &Arc<Mutex<bool>>) -> StreamLoggingJob {
    let flag = Arc::clone(ran);
    StreamLoggingJob {
        kind: StreamJobKind::Success,
        work: Box::pin(async move {
            *lock(&flag) = true;
        }),
    }
}

// What the guardrail answers to should_run_guardrail for post_call
#[derive(Clone, Copy)]
pub(crate) enum Gate {
    Run(bool),
    TagMode,
}

pub(crate) struct FakeGuard {
    pub(crate) name: &'static str,
    pub(crate) gate: Gate,
    pub(crate) asked: Mutex<Vec<(GuardrailEvent, JsonMap)>>,
}

impl FakeGuard {
    pub(crate) fn new(name: &'static str, gate: Gate) -> Self {
        Self {
            name,
            gate,
            asked: Mutex::new(Vec::new()),
        }
    }
}

impl GuardrailCallback for FakeGuard {
    fn guardrail_name(&self) -> Option<&str> {
        Some(self.name)
    }

    fn run_in_parallel(&self) -> bool {
        false
    }

    fn scan_raw_request(&self) -> bool {
        false
    }

    fn use_native_during_call_hook(&self) -> bool {
        false
    }

    fn event_hook_is_set(&self) -> bool {
        true
    }

    fn moderation_check(&self) -> Option<&str> {
        None
    }

    fn should_run_guardrail(
        &self,
        data: &JsonMap,
        event: GuardrailEvent,
    ) -> Result<bool, GuardrailGateError> {
        lock(&self.asked).push((event, data.clone()));
        match self.gate {
            Gate::Run(runs) => Ok(runs),
            Gate::TagMode => Err(GuardrailGateError::TagMode),
        }
    }

    fn mark_pre_call_hook_ran(&self, _data: &mut JsonMap) {}
}

// A callback whose post_call_success hook records what it saw and answers what the test set
pub(crate) struct Hooked {
    pub(crate) class: &'static str,
    pub(crate) hooks: HookOverrides,
    pub(crate) native: bool,
    pub(crate) guardrail: Option<FakeGuard>,
    pub(crate) answer: Result<Option<JsonValue>, ProxyHookError>,
    pub(crate) seen: Mutex<Vec<(JsonMap, JsonValue)>>,
    // the metadata bucket the hook marks as checked
    pub(crate) bucket: &'static str,
}

impl Hooked {
    pub(crate) fn named(
        class: &'static str,
        answer: Result<Option<JsonValue>, ProxyHookError>,
    ) -> Self {
        Self {
            class,
            hooks: HookOverrides::default(),
            native: false,
            guardrail: Some(FakeGuard::new(class, Gate::Run(true))),
            answer,
            seen: Mutex::new(Vec::new()),
            bucket: "metadata",
        }
    }

    pub(crate) fn calls(&self) -> usize {
        lock(&self.seen).len()
    }

    // what should_run_guardrail was asked, by event and by the request data it read
    pub(crate) fn asked(&self) -> Vec<(GuardrailEvent, JsonMap)> {
        self.guardrail
            .as_ref()
            .map(|guard| lock(&guard.asked).clone())
            .unwrap_or_default()
    }
}

#[async_trait]
impl ProxyCallback for Hooked {
    fn overrides(&self) -> HookOverrides {
        self.hooks
    }

    fn class_name(&self) -> &str {
        self.class
    }

    fn is_base_logger(&self) -> bool {
        false
    }

    fn enforces_request_content(&self) -> bool {
        false
    }

    fn use_native_lifecycle_hooks(&self) -> bool {
        self.native
    }

    fn guardrail(&self) -> Option<&dyn GuardrailCallback> {
        let guardrail: &dyn GuardrailCallback = self.guardrail.as_ref()?;
        Some(guardrail)
    }

    async fn post_call_success(
        &self,
        data: &mut JsonMap,
        _user_api_key_dict: Option<&UserAPIKeyAuth>,
        response: JsonValue,
    ) -> Result<Option<JsonValue>, ProxyHookError> {
        lock(&self.seen).push((data.clone(), response));
        data.insert(format!("{}_ran", self.class), JsonValue::Bool(true));
        let metadata = data
            .entry(self.bucket.to_owned())
            .or_insert_with(|| JsonValue::Object(JsonMap::new()));
        if let JsonValue::Object(fields) = metadata {
            fields.insert(format!("{}_checked", self.class), JsonValue::Bool(true));
        }
        self.answer.clone()
    }
}

// The guardrail callbacks startup lists beside litellm.callbacks
pub(crate) struct Listed(pub(crate) Vec<Arc<dyn ProxyCallback>>);

impl ProxyCallbackSource for Listed {
    fn callbacks(&self) -> BoxFuture<'_, Vec<Arc<dyn ProxyCallback>>> {
        let listed = self.0.clone();
        Box::pin(async move { listed })
    }
}

// the key DataWriter puts into the request data while the stream runs
pub(crate) const WRITTEN: &str = "written_during_stream";

// A plain callback with an iterator override that writes into the request data as its stage starts
pub(crate) struct DataWriter;

#[async_trait]
impl ProxyCallback for DataWriter {
    fn overrides(&self) -> HookOverrides {
        HookOverrides {
            apply_guardrail: false,
            filter_listed_models: false,
            request: RequestHooks::default(),
            post_call: PostCallHooks::default(),
            headers: HeaderHooks::default(),
            streaming: StreamingHooks {
                chunk: false,
                iterator: true,
            },
        }
    }

    fn class_name(&self) -> &'static str {
        "DataWriter"
    }

    fn is_base_logger(&self) -> bool {
        false
    }

    fn enforces_request_content(&self) -> bool {
        false
    }

    fn use_native_lifecycle_hooks(&self) -> bool {
        false
    }

    fn guardrail(&self) -> Option<&dyn GuardrailCallback> {
        None
    }

    fn iterator_hook<'stream>(
        &'stream self,
        source: ItemStream<'stream>,
        mut call: IteratorCall<'stream>,
    ) -> HookStream<'stream> {
        call.request_data
            .insert(WRITTEN.to_owned(), GuardrailValue::Boolean(true));
        pass_through(source)
    }
}

// B10309's pipeline source: it records the data the streamable pipelines are read from and merges a marker in
pub(crate) struct FakePipelines {
    gated: BTreeSet<String>,
    streamed_from: Arc<Mutex<Vec<RequestData>>>,
}

impl PipelineSource for FakePipelines {
    fn streamable_post_call_pipelines(
        &self,
        request_data: &RequestData,
        _user_api_key_dict: &UserApiKey,
    ) -> PolicyPipelines {
        lock(&self.streamed_from).push(request_data.clone());
        Vec::new()
    }

    fn gated_names(&self, _pipelines: &PolicyPipelines) -> BTreeSet<String> {
        self.gated.clone()
    }

    fn merge_model_level_guardrails(&self, request_data: &mut RequestData) {
        request_data.insert("merged".to_owned(), GuardrailValue::Boolean(true));
    }

    fn handle_pipeline_result(
        &self,
        _result: PipelineExecutionResult,
        _request_data: &mut RequestData,
        _policy_name: &str,
        _original_response: &[StreamItem],
    ) -> Option<PipelineStop> {
        None
    }
}

pub(crate) struct FakeSource {
    pub(crate) callbacks: Vec<Arc<dyn ProxyCallback>>,
    pub(crate) gated: BTreeSet<String>,
    pub(crate) streamed_from: Arc<Mutex<Vec<RequestData>>>,
    pub(crate) hooks: Option<Arc<HookExecution>>,
}

impl DeferredGuardrailSource for FakeSource {
    fn load(&self) -> BoxFuture<'_, DeferredGuardrails> {
        let pipelines = FakePipelines {
            gated: self.gated.clone(),
            streamed_from: Arc::clone(&self.streamed_from),
        };
        Box::pin(ready(DeferredGuardrails {
            callbacks: self.callbacks.clone(),
            pipelines: Box::new(pipelines),
            hooks: self.hooks.clone(),
        }))
    }
}

// Each callback's CustomGuardrail settings carry the event_hook the test names for its class
pub(crate) struct FakeBases(pub(crate) BTreeMap<&'static str, Option<LitellmParamsMode>>);

impl GuardrailBases for FakeBases {
    fn base(&self, callback: &dyn ProxyCallback) -> Option<Arc<GuardrailBase>> {
        let event_hook = self.0.get(callback.class_name())?.clone();
        let mut base = GuardrailBase::new(GuardrailSettings::default(), false).ok()?;
        base.settings.event_hook = event_hook;
        base.settings.guardrail_name = Some(callback.class_name().to_owned());
        Some(Arc::new(base))
    }
}

const UNUSED: &str = "the deferred stream tests run only a callback's own hook";

// The proxy's hook execution and stream parts, where only the bases and the record sink matter to a post_call own hook
struct OwnHooksOnly;

#[async_trait]
impl UnifiedHooks for OwnHooksOnly {
    async fn run(&self, _call: UnifiedCall<'_>) -> Result<HookAnswer, ProxyHookError> {
        Err(ProxyHookError::Other(UNUSED.to_owned()))
    }
}

impl GuardrailBalancer for OwnHooksOnly {
    fn should_use_load_balancing(&self, _guardrail_name: &str) -> bool {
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

impl InvocationClock for OwnHooksOnly {
    fn now(&self) -> SystemTime {
        SystemTime::UNIX_EPOCH
    }
}

// The pipeline side of the installed parts never runs: no request names a pipeline
impl PipelineUnifiedHooks for OwnHooksOnly {
    fn run_pre_call<'scope, 'call>(
        &'scope self,
        _call: InputCall<'call, StepGuardrail<'call>>,
    ) -> HookFuture<'call, Result<(), GuardrailFailure>>
    where
        'scope: 'call,
    {
        Box::pin(ready(Err(GuardrailFailure::Other(UNUSED.to_owned()))))
    }

    fn run_post_call_success<'scope, 'call>(
        &'scope self,
        _guardrail: Option<&'call GuardrailToRun<StepGuardrail<'call>>>,
        _request: HookRequest<'call>,
        _response: CallResponse,
    ) -> HookFuture<'call, Result<Option<GuardrailValue>, GuardrailFailure>>
    where
        'scope: 'call,
    {
        // no step reaches a registered guardrail, so an untouched response is a safe answer
        let untouched: Option<GuardrailValue> = None;
        Box::pin(async move { Ok(untouched) })
    }
}

impl OwnGuardrailHooks for OwnHooksOnly {
    fn pre_call<'hook>(
        &'hook self,
        _call: OwnPreCall<'hook>,
    ) -> HookFuture<'hook, Result<PreCallOutcome, GuardrailFailure>> {
        Box::pin(ready(Err(GuardrailFailure::Other(UNUSED.to_owned()))))
    }

    fn post_call_success<'hook>(
        &'hook self,
        _call: OwnPostCall<'hook>,
    ) -> HookFuture<'hook, Result<Option<GuardrailValue>, GuardrailFailure>> {
        Box::pin(ready(Err(GuardrailFailure::Other(UNUSED.to_owned()))))
    }
}

impl StreamTranslations for OwnHooksOnly {
    fn route_translation(&self, _request_route: Option<&str>) -> StreamTranslation {
        StreamTranslation::Absent
    }

    fn iterator_hook<'stream>(
        &'stream self,
        _guardrail: CallbackContract,
        _source: ItemStream<'stream>,
        _call: IteratorCall<'stream>,
        _request_route: Option<&'stream str>,
    ) -> HookStream<'stream> {
        Box::pin(stream::empty())
    }
}

impl PipelineCallbacks for OwnHooksOnly {
    fn find_guardrail_callback(&self, _guardrail_name: &str) -> Option<StreamingSupport> {
        None
    }
}

// What startup installs on the proxy, carrying the given hook execution
pub(crate) fn installed_parts(hooks: &Arc<HookExecution>) -> StreamParts {
    let executor = PipelineExecutor {
        lookup: Arc::new(RegisteredGuardrails(Vec::new())),
        unified: Arc::new(OwnHooksOnly),
        own_hooks: Arc::new(OwnHooksOnly),
        pre_call_token: PreCallToken("deferred".to_owned()),
        record_applied: |_data: &mut RequestData, _guardrail_name: &str| {},
    };
    StreamParts {
        pipelines: Arc::new(PipelineExecution {
            executor: Arc::new(executor),
            hooks: Arc::clone(hooks),
            tool_calls: Arc::new(CallerToolCallStore {
                store: Arc::new(ToolCallStore::new(Arc::new(|| 0.0_f64)).unwrap()),
                master_key: false,
            }),
        }),
        translations: Arc::new(OwnHooksOnly),
        deployments: None,
        pipeline_callbacks: Arc::new(OwnHooksOnly),
    }
}

pub(crate) fn hook_execution(bases: FakeBases) -> Arc<HookExecution> {
    Arc::new(HookExecution {
        unified: Arc::new(OwnHooksOnly),
        balancer: Arc::new(OwnHooksOnly),
        bases: Arc::new(bases),
        recorder: Arc::new(MetadataGuardrailRecorder),
        metrics: None,
        sensitive_routing: None,
        sink: Arc::new(NoSpans),
        clock: Arc::new(OwnHooksOnly),
    })
}

// One request armed over fakes: the parking, the request data and what the completions reach
pub(crate) struct Harness {
    pub(crate) parking: RequestParking,
    pub(crate) data: SharedRequestData,
    pub(crate) success: Arc<RecordedSuccess>,
    pub(crate) queue: Arc<RecordedQueue>,
    pub(crate) streamed_from: Arc<Mutex<Vec<RequestData>>>,
    pub(crate) hooks: Option<Arc<HookExecution>>,
}

impl Harness {
    pub(crate) fn with_cost(cost: Option<Decimal>) -> Self {
        let state = Arc::new(Mutex::new(stream_state()));
        let data = SharedRequestData(Arc::new(Mutex::new(RequestData::new())));
        Self {
            success: Arc::new(RecordedSuccess {
                state: Arc::clone(&state),
                dispatched: Mutex::new(Vec::new()),
            }),
            parking: RequestParking {
                state,
                parked_job: Mutex::new(None),
                costs: Arc::new(FixedCost(cost)),
                request_data: SharedRequestData::clone(&data),
                tasks: TaskTracker::new(),
            },
            data,
            queue: Arc::new(RecordedQueue::default()),
            streamed_from: Arc::new(Mutex::new(Vec::new())),
            hooks: None,
        }
    }

    pub(crate) fn arm(
        &self,
        producer: StreamProducer,
        route_type: RouteType,
        callbacks: Vec<Arc<dyn ProxyCallback>>,
        gated: &[&str],
    ) {
        let source = FakeSource {
            callbacks,
            gated: gated.iter().map(|name| (*name).to_owned()).collect(),
            streamed_from: Arc::clone(&self.streamed_from),
            hooks: self.hooks.clone(),
        };
        self.arm_with(producer, route_type, Arc::new(source));
    }

    pub(crate) fn arm_with(
        &self,
        producer: StreamProducer,
        route_type: RouteType,
        guardrails: Arc<dyn DeferredGuardrailSource>,
    ) {
        let success: Arc<dyn DeferredSuccess> = Arc::<RecordedSuccess>::clone(&self.success);
        arm_deferred_stream_dispatch(StreamArm {
            producer,
            route_type,
            key: caller_key(),
            request_data: Arc::new(self.data.clone()),
            guardrails,
            success,
            parking: &self.parking,
        });
    }

    pub(crate) fn park(&self, response: Json, cache_hit: Option<bool>) -> bool {
        lock(&self.parking.state).park_assembled(response, cache_hit)
    }

    pub(crate) fn armed(&self) -> bool {
        lock(&self.parking.state).parked.on_complete.is_some()
    }

    pub(crate) async fn drain(&self) {
        self.parking.tasks.close();
        self.parking.tasks.wait().await;
    }

    pub(crate) fn dispatched(&self) -> Vec<Dispatched> {
        lock(&self.success.dispatched).clone()
    }

    pub(crate) fn call_detail(&self, key: &str) -> Option<Json> {
        lock(&self.parking.state)
            .model_call_details
            .get(key)
            .cloned()
    }
}
