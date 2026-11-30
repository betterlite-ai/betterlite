#![cfg(test)]

use std::collections::{BTreeMap, VecDeque};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use async_trait::async_trait;
use betterlite_auth::resolved_key::auth::{AuthInput, UserAPIKeyAuth};
use betterlite_config::sections::guardrail_identity::item::GuardrailValue;
use betterlite_config::sections::settings::JsonValue;
use betterlite_core::routes::CallType;
use betterlite_guardrails::guardrail_base::GuardrailBase;
use betterlite_guardrails::guardrail_records::error::GuardrailSpanError;
use betterlite_guardrails::guardrail_records::record::{
    GuardrailInvocationRecord, GuardrailSpanSink,
};
use betterlite_logging::logging_state::correlation::{
    CorrelationContext, CorrelationSettings, CorrelationSetup,
};
use betterlite_logging::logging_state::types::{
    CallbackPolicy, DynamicCallbacks, RequestLoggingFlags,
};
use betterlite_logging::logging_state::{LoggingInit, LoggingState};
use betterlite_models::decisions::Json;
use betterlite_models::prompt_contracts::{PromptManagementClient, PromptParams};
use betterlite_models::prompt_spec::{PromptInfo, PromptLiteLLMParams, PromptSpec};
use betterlite_openai::openai_base_config::Object as JsonMap;
use betterlite_policy::pipeline::PipelineMode;
use betterlite_prompts::orchestration::prompt_orchestration::ChatCompletionPrompt;
use betterlite_redact::secret::{MINIMUM_CUSTOM_KEY_LENGTH, Redactor};
use chrono::DateTime;
use indexmap::IndexMap;

use crate::guardrails::callback_caps::caps::CallbackCache;
use crate::guardrails::callback_caps::errors::{
    GuardrailGateError, ProxyHookError, SensitiveRouteError,
};
use crate::guardrails::callback_caps::traits::{
    GuardrailCallback, GuardrailEvent, HeaderHooks, HookOverrides, PostCallHooks, PreCallReturn,
    ProxyCallback, RequestHooks, StreamingHooks,
};
use crate::guardrails::hook_execution::execute::{
    BalanceError, GuardrailBalancer, GuardrailBases, HookAnswer, HookExecution, UnifiedCall,
    UnifiedHooks,
};
use crate::guardrails::hook_execution::sensitive_route::SensitiveRouting;
use crate::guardrails::pipeline_execution::PipelineCall;
use crate::guardrails::pre_call_hook::PreCallHook;
use crate::guardrails::pre_call_hook::pipelines::PreCallPipelines;
use crate::guardrails::pre_call_hook::prompt::{PromptCompile, PromptTemplates};
use crate::guardrails::pre_call_hook::walk::ports::{
    AlertHooks, EndpointPreCallHook, PreCallMode, PreCallRequest, PreCallServiceEvent,
    PreCallServiceLogging,
};
use crate::guardrails::unified_guardrail::apply_record::InvocationClock;
use crate::guardrails::unified_guardrail::recorder::{
    AppliedGuardrailRecorder, MetadataGuardrailRecorder,
};
use crate::passthrough::EndpointType;

#[derive(Default)]
pub(crate) struct CallLog(Mutex<Vec<String>>);

impl CallLog {
    pub(crate) fn push(&self, entry: String) {
        self.0
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .push(entry);
    }

    pub(crate) fn entries(&self) -> Vec<String> {
        self.0
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }
}

#[derive(Debug, Clone)]
pub(crate) enum Action {
    Pass,
    Edit(&'static str),
    Replace(JsonMap),
    Text(String),
    Fail(ProxyHookError),
    Route(Box<SensitiveRouteError>),
}

#[derive(Debug, Clone, Default)]
pub(crate) enum Gate {
    #[default]
    Run,
    Skip,
    Fail,
}

pub(crate) struct Asked {
    pub(crate) event: GuardrailEvent,
    pub(crate) data: JsonMap,
}

pub(crate) struct FakeGuardrail {
    pub(crate) name: Option<&'static str>,
    pub(crate) parallel: bool,
    pub(crate) scans_raw: bool,
    pub(crate) gate: Gate,
    pub(crate) asked: Mutex<Vec<Asked>>,
    pub(crate) marks: Mutex<Vec<String>>,
}

pub(crate) fn guardrail(name: &'static str) -> FakeGuardrail {
    FakeGuardrail {
        name: Some(name),
        parallel: false,
        scans_raw: false,
        gate: Gate::Run,
        asked: Mutex::new(Vec::new()),
        marks: Mutex::new(Vec::new()),
    }
}

impl FakeGuardrail {
    pub(crate) fn asked(&self) -> Vec<(GuardrailEvent, JsonMap)> {
        self.asked
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .iter()
            .map(|entry| (entry.event, entry.data.clone()))
            .collect()
    }

    pub(crate) fn marks(&self) -> Vec<String> {
        self.marks
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }
}

impl GuardrailCallback for FakeGuardrail {
    fn guardrail_name(&self) -> Option<&str> {
        self.name
    }

    fn run_in_parallel(&self) -> bool {
        self.parallel
    }

    fn scan_raw_request(&self) -> bool {
        self.scans_raw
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
        self.asked
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .push(Asked {
                event,
                data: data.clone(),
            });
        match &self.gate {
            Gate::Run => Ok(true),
            Gate::Skip => Ok(false),
            Gate::Fail => Err(GuardrailGateError::RequestedNotList),
        }
    }

    // B3666's marker: a list in the metadata bucket
    fn mark_pre_call_hook_ran(&self, data: &mut JsonMap) {
        let marker = self.name.unwrap_or("None");
        self.marks
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .push(marker.to_owned());
        let bucket = data
            .entry("metadata")
            .or_insert_with(|| JsonValue::Object(JsonMap::new()));
        let Some(fields) = bucket.as_object_mut() else {
            return;
        };
        let list = fields
            .entry("_pre_call_executed_guardrails")
            .or_insert_with(|| JsonValue::Array(Vec::new()));
        if let Some(items) = list.as_array_mut()
            && !items.iter().any(|item| item.as_str() == Some(marker))
        {
            items.push(JsonValue::String(marker.to_owned()));
        }
    }
}

pub(crate) struct FakeCallback {
    pub(crate) class_name: &'static str,
    pub(crate) guardrail: Option<FakeGuardrail>,
    pub(crate) pre_call: bool,
    pub(crate) enforces: bool,
    pub(crate) base_logger: bool,
    pub(crate) action: Action,
    pub(crate) log: Arc<CallLog>,
    pub(crate) seen: Mutex<Vec<JsonMap>>,
}

pub(crate) fn callback(
    class_name: &'static str,
    action: Action,
    log: &Arc<CallLog>,
) -> FakeCallback {
    FakeCallback {
        class_name,
        guardrail: None,
        pre_call: true,
        enforces: false,
        base_logger: false,
        action,
        log: Arc::clone(log),
        seen: Mutex::new(Vec::new()),
    }
}

pub(crate) fn guardrail_callback(
    class_name: &'static str,
    guardrail: FakeGuardrail,
    action: Action,
    log: &Arc<CallLog>,
) -> FakeCallback {
    let mut fake = callback(class_name, action, log);
    fake.guardrail = Some(guardrail);
    fake
}

pub(crate) fn shared(fake: FakeCallback) -> (Arc<FakeCallback>, Arc<dyn ProxyCallback>) {
    let holder = Arc::new(fake);
    let proxy: Arc<dyn ProxyCallback> = Arc::clone(&holder);
    (holder, proxy)
}

pub(crate) fn request<'call>(
    mode: PreCallMode,
    call_type: CallType,
    logging: Option<&'call mut LoggingState>,
) -> PreCallRequest<'call> {
    PreCallRequest {
        call_type,
        mode,
        endpoint_type: EndpointType::OpenAi,
        logging,
    }
}

impl FakeCallback {
    pub(crate) fn seen(&self) -> Vec<JsonMap> {
        self.seen
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }

    fn act(&self, data: &mut JsonMap) -> Result<PreCallReturn, ProxyHookError> {
        self.seen
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .push(data.clone());
        self.log.push(format!("{}:pre_call", self.class_name));
        match &self.action {
            Action::Pass => Ok(PreCallReturn::Unchanged),
            Action::Edit(key) => {
                data.insert(
                    (*key).to_owned(),
                    JsonValue::String(self.class_name.to_owned()),
                );
                Ok(PreCallReturn::Unchanged)
            }
            Action::Replace(replacement) => Ok(PreCallReturn::Data(replacement.clone())),
            Action::Text(text) => Ok(PreCallReturn::Text(text.clone())),
            Action::Fail(error) => Err(error.clone()),
            Action::Route(route) => Err(ProxyHookError::SensitiveDataRoute(route.clone())),
        }
    }
}

#[async_trait]
impl ProxyCallback for FakeCallback {
    fn overrides(&self) -> HookOverrides {
        HookOverrides {
            apply_guardrail: false,
            filter_listed_models: false,
            request: RequestHooks {
                pre_call: self.pre_call,
                moderation: false,
            },
            post_call: PostCallHooks::default(),
            headers: HeaderHooks::default(),
            streaming: StreamingHooks::default(),
        }
    }

    fn class_name(&self) -> &str {
        self.class_name
    }

    fn is_base_logger(&self) -> bool {
        self.base_logger
    }

    fn enforces_request_content(&self) -> bool {
        self.enforces
    }

    fn use_native_lifecycle_hooks(&self) -> bool {
        false
    }

    fn guardrail(&self) -> Option<&dyn GuardrailCallback> {
        self.guardrail
            .as_ref()
            .map(|held| -> &dyn GuardrailCallback { held })
    }

    async fn pre_call(
        &self,
        _user_api_key_dict: &UserAPIKeyAuth,
        data: &mut JsonMap,
        _call_type: CallType,
    ) -> Result<PreCallReturn, ProxyHookError> {
        self.act(data)
    }
}

// the v3 parallel request limiter: one object reached through both of its pre-call ports
pub(crate) struct EndpointCallback {
    pub(crate) class_name: &'static str,
    pub(crate) log: Arc<CallLog>,
}

#[async_trait]
impl ProxyCallback for EndpointCallback {
    fn overrides(&self) -> HookOverrides {
        HookOverrides {
            apply_guardrail: false,
            filter_listed_models: false,
            request: RequestHooks {
                pre_call: true,
                moderation: false,
            },
            post_call: PostCallHooks::default(),
            headers: HeaderHooks::default(),
            streaming: StreamingHooks::default(),
        }
    }

    fn class_name(&self) -> &str {
        self.class_name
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

    async fn pre_call(
        &self,
        _user_api_key_dict: &UserAPIKeyAuth,
        _data: &mut JsonMap,
        _call_type: CallType,
    ) -> Result<PreCallReturn, ProxyHookError> {
        self.log.push(format!("{}:pre_call", self.class_name));
        Ok(PreCallReturn::Unchanged)
    }
}

#[async_trait]
impl EndpointPreCallHook for EndpointCallback {
    async fn pre_call_with_endpoint(
        &self,
        _user_api_key_dict: &UserAPIKeyAuth,
        data: &mut JsonMap,
        _call_type: CallType,
        endpoint_type: EndpointType,
    ) -> Result<PreCallReturn, ProxyHookError> {
        self.log
            .push(format!("{}:endpoint:{endpoint_type:?}", self.class_name));
        data.insert(
            "endpoint".to_owned(),
            JsonValue::String(format!("{endpoint_type:?}")),
        );
        Ok(PreCallReturn::Unchanged)
    }
}

pub(crate) struct PipelineSeen {
    pub(crate) mode: PipelineMode,
    pub(crate) raw: Option<JsonMap>,
    pub(crate) had_response: bool,
    pub(crate) callback_count: usize,
    pub(crate) data: JsonMap,
}

#[derive(Default)]
pub(crate) struct FakePipelines {
    pub(crate) log: Arc<CallLog>,
    pub(crate) seen: Mutex<Vec<PipelineSeen>>,
    pub(crate) insert: Option<(&'static str, JsonValue)>,
    pub(crate) error: Option<&'static str>,
}

impl FakePipelines {
    pub(crate) fn new(log: &Arc<CallLog>) -> Self {
        Self {
            log: Arc::clone(log),
            seen: Mutex::new(Vec::new()),
            insert: None,
            error: None,
        }
    }

    pub(crate) fn seen(&self) -> Vec<PipelineSeen> {
        self.seen
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .drain(..)
            .collect()
    }
}

#[async_trait]
impl PreCallPipelines for FakePipelines {
    async fn execute(&self, call: PipelineCall<'_>) -> Result<Option<JsonValue>, ProxyHookError> {
        self.log.push("pipeline".to_owned());
        self.seen
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .push(PipelineSeen {
                mode: call.event_hook,
                raw: call.raw_snapshot.cloned(),
                had_response: call.response.is_some(),
                callback_count: call.callbacks.len(),
                data: call.data.clone(),
            });
        if let Some(message) = self.error {
            return Err(ProxyHookError::Other(message.to_owned()));
        }
        if let Some((key, value)) = &self.insert {
            call.data.insert((*key).to_owned(), value.clone());
        }
        Ok(None)
    }
}

#[derive(Default)]
pub(crate) struct FakeAlerts(pub(crate) Mutex<Vec<Option<JsonMap>>>);

impl FakeAlerts {
    pub(crate) fn calls(&self) -> Vec<Option<JsonMap>> {
        self.0
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }
}

impl AlertHooks for FakeAlerts {
    fn start_hanging_request_check(&self, data: Option<JsonMap>) {
        self.0
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .push(data);
    }
}

pub(crate) struct ServiceCall {
    pub(crate) class_name: String,
    pub(crate) duration: Duration,
    pub(crate) start: SystemTime,
    pub(crate) end: SystemTime,
    pub(crate) keyed: bool,
}

#[derive(Default)]
pub(crate) struct FakeServiceLogging(pub(crate) Mutex<Vec<ServiceCall>>);

impl FakeServiceLogging {
    pub(crate) fn calls(&self) -> Vec<ServiceCall> {
        self.0
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .drain(..)
            .collect()
    }
}

#[async_trait]
impl PreCallServiceLogging for FakeServiceLogging {
    async fn async_service_success_hook(&self, event: PreCallServiceEvent<'_>) {
        self.0
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .push(ServiceCall {
                class_name: event.class_name.to_owned(),
                duration: event.duration,
                start: event.start_time,
                end: event.end_time,
                keyed: event.user_api_key_dict.is_some(),
            });
    }
}

#[derive(Default)]
pub(crate) struct RoutingLog(pub(crate) Mutex<Vec<String>>);

impl RoutingLog {
    pub(crate) fn entries(&self) -> Vec<String> {
        self.0
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }
}

#[async_trait]
impl SensitiveRouting for RoutingLog {
    async fn set_session_routing(
        &self,
        session_id: &str,
        model: &str,
        _user_api_key_dict: Option<&UserAPIKeyAuth>,
        guardrail_name: Option<&str>,
    ) {
        self.0
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .push(format!(
                "{session_id}:{model}:{}",
                guardrail_name.unwrap_or("None")
            ));
    }
}

pub(crate) struct RecordingRecorder {
    pub(crate) log: Arc<CallLog>,
}

impl AppliedGuardrailRecorder for RecordingRecorder {
    fn record(
        &self,
        request_data: &mut BTreeMap<String, GuardrailValue>,
        guardrail_name: Option<&str>,
    ) {
        if let Some(name) = guardrail_name {
            self.log.push(format!("record:{name}"));
        }
        MetadataGuardrailRecorder.record(request_data, guardrail_name);
    }
}

pub(crate) struct NoUnified;

#[async_trait]
impl UnifiedHooks for NoUnified {
    async fn run(&self, _call: UnifiedCall<'_>) -> Result<HookAnswer, ProxyHookError> {
        Ok(HookAnswer::PreCall(PreCallReturn::Unchanged))
    }
}

pub(crate) struct NoBalancer;

impl GuardrailBalancer for NoBalancer {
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

pub(crate) struct NoBases;

impl GuardrailBases for NoBases {
    fn base(&self, _callback: &dyn ProxyCallback) -> Option<Arc<GuardrailBase>> {
        None
    }
}

pub(crate) struct NoSink;

impl GuardrailSpanSink for NoSink {
    fn emit(&self, _record: &GuardrailInvocationRecord) -> Result<(), GuardrailSpanError> {
        Ok(())
    }
}

// each reading is one second after the one before
#[derive(Default)]
pub(crate) struct StepClock(AtomicU64);

impl InvocationClock for StepClock {
    fn now(&self) -> SystemTime {
        let step = self.0.fetch_add(1, Ordering::SeqCst);
        UNIX_EPOCH
            .checked_add(Duration::from_secs(step))
            .expect("a clock step fits")
    }
}

// the readings the test scripted, then the last one for every further read
pub(crate) struct ScriptClock {
    times: Mutex<VecDeque<SystemTime>>,
    fallback: SystemTime,
}

impl ScriptClock {
    pub(crate) fn new(times: Vec<SystemTime>) -> Self {
        let fallback = times.last().copied().unwrap_or(UNIX_EPOCH);
        Self {
            times: Mutex::new(VecDeque::from(times)),
            fallback,
        }
    }
}

impl InvocationClock for ScriptClock {
    fn now(&self) -> SystemTime {
        self.times
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .pop_front()
            .unwrap_or(self.fallback)
    }
}

pub(crate) struct HookParts {
    pub(crate) pipelines: Arc<dyn PreCallPipelines>,
    pub(crate) execution: Arc<HookExecution>,
    pub(crate) alerts: Arc<dyn AlertHooks>,
    pub(crate) service_logging: Option<Arc<dyn PreCallServiceLogging>>,
}

impl HookParts {
    pub(crate) fn new() -> Self {
        Self {
            pipelines: Arc::new(FakePipelines::default()),
            execution: Arc::new(plain_execution()),
            alerts: Arc::new(FakeAlerts::default()),
            service_logging: None,
        }
    }
}

pub(crate) fn hook(parts: HookParts) -> PreCallHook {
    PreCallHook::new(
        parts.pipelines,
        parts.execution,
        parts.alerts,
        parts.service_logging,
        Arc::new(CallbackCache::default()),
    )
}

pub(crate) fn plain_execution() -> HookExecution {
    HookExecution {
        unified: Arc::new(NoUnified),
        balancer: Arc::new(NoBalancer),
        bases: Arc::new(NoBases),
        recorder: Arc::new(MetadataGuardrailRecorder),
        metrics: None,
        sensitive_routing: None,
        sink: Arc::new(NoSink),
        clock: Arc::new(StepClock::default()),
    }
}

pub(crate) fn auth() -> UserAPIKeyAuth {
    UserAPIKeyAuth::construct(AuthInput::Dict(BTreeMap::new())).expect("an empty key builds")
}

pub(crate) fn map(text: &str) -> JsonMap {
    serde_json::from_str(text).expect("the test map is JSON")
}

pub(crate) fn value(text: &str) -> JsonValue {
    serde_json::from_str(text).expect("the fixture value is JSON")
}

pub(crate) fn strings(names: &[&str]) -> Vec<JsonValue> {
    names
        .iter()
        .map(|name| JsonValue::String((*name).to_owned()))
        .collect()
}

pub(crate) fn metadata_field<'data>(
    data: &'data JsonMap,
    bucket: &str,
    field: &str,
) -> Option<&'data JsonValue> {
    data.get(bucket)
        .and_then(JsonValue::as_object)
        .and_then(|fields| fields.get(field))
}

pub(crate) fn route(route_to_model: &'static str) -> Box<SensitiveRouteError> {
    Box::new(SensitiveRouteError {
        session_id: "session-1".to_owned(),
        route_to_model: route_to_model.to_owned(),
        guardrail_name: Some("pii".to_owned()),
        sticky_session_routing: true,
        detection_info: BTreeMap::new(),
    })
}

pub(crate) fn at(millis: u64) -> SystemTime {
    UNIX_EPOCH
        .checked_add(Duration::from_millis(millis))
        .expect("the fixture time fits")
}

pub(crate) struct ResolveSeen {
    pub(crate) prompt_id: String,
    pub(crate) version: Option<i64>,
    pub(crate) environment: Option<String>,
}

pub(crate) struct CompileSeen {
    pub(crate) prompt_id: Option<String>,
    pub(crate) model: String,
    pub(crate) messages: Vec<Json>,
    pub(crate) non_default_params: PromptParams,
    pub(crate) variables: Option<PromptParams>,
    pub(crate) label: Option<String>,
    pub(crate) version: Option<i64>,
    pub(crate) request_kwargs: PromptParams,
}

pub(crate) struct FakePrompts {
    pub(crate) log: Arc<CallLog>,
    pub(crate) spec: Option<PromptSpec>,
    pub(crate) callback: Option<PromptManagementClient>,
    pub(crate) model: String,
    pub(crate) messages: Vec<Json>,
    pub(crate) non_default_params: PromptParams,
    pub(crate) injects: bool,
    pub(crate) error: Option<&'static str>,
    pub(crate) resolutions: Mutex<Vec<ResolveSeen>>,
    pub(crate) compiles: Mutex<Vec<CompileSeen>>,
}

impl FakePrompts {
    pub(crate) fn new(log: &Arc<CallLog>) -> Self {
        Self {
            log: Arc::clone(log),
            spec: Some(prompt_spec()),
            callback: Some(PromptManagementClient::default()),
            model: "compiled-model".to_owned(),
            messages: Vec::new(),
            non_default_params: PromptParams::new(),
            injects: false,
            error: None,
            resolutions: Mutex::new(Vec::new()),
            compiles: Mutex::new(Vec::new()),
        }
    }

    pub(crate) fn resolutions(&self) -> Vec<ResolveSeen> {
        self.resolutions
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .drain(..)
            .collect()
    }

    pub(crate) fn compiles(&self) -> Vec<CompileSeen> {
        self.compiles
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .drain(..)
            .collect()
    }
}

#[async_trait]
impl PromptTemplates for FakePrompts {
    fn resolve_prompt_spec(
        &self,
        prompt_id: &str,
        version: Option<i64>,
        environment: Option<&str>,
    ) -> Option<PromptSpec> {
        self.log.push(format!("resolve:{prompt_id}"));
        self.resolutions
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .push(ResolveSeen {
                prompt_id: prompt_id.to_owned(),
                version,
                environment: environment.map(str::to_owned),
            });
        self.spec.clone()
    }

    fn prompt_callback(&self, _spec: &PromptSpec) -> Option<PromptManagementClient> {
        self.callback.clone()
    }

    async fn compile(
        &self,
        request: PromptCompile<'_>,
    ) -> Result<ChatCompletionPrompt, ProxyHookError> {
        self.log.push("compile".to_owned());
        self.compiles
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .push(CompileSeen {
                prompt_id: request.prompt_id.map(str::to_owned),
                model: request.model.to_owned(),
                messages: request.messages.clone(),
                non_default_params: request.non_default_params.clone(),
                variables: request.prompt_variables.cloned(),
                label: request.prompt_label.map(str::to_owned),
                version: request.prompt_version,
                request_kwargs: request.request_kwargs.clone(),
            });
        if let Some(message) = self.error {
            return Err(ProxyHookError::Other(message.to_owned()));
        }
        if self.injects {
            request
                .request_kwargs
                .insert("gateway_injected".to_owned(), Json::Bool(true));
        }
        Ok(ChatCompletionPrompt {
            model: self.model.clone(),
            messages: self.messages.clone(),
            non_default_params: self.non_default_params.clone(),
        })
    }
}

pub(crate) fn prompt_spec() -> PromptSpec {
    PromptSpec {
        prompt_id: "greeting".to_owned(),
        litellm_params: PromptLiteLLMParams {
            prompt_id: Some("greeting-v2".to_owned()),
            prompt_integration: "dotprompt".to_owned(),
            api_base: None,
            api_key: None,
            provider_specific_query_params: None,
            ignore_model: false,
            ignore_optional_params: false,
            dotprompt_content: None,
            extra: IndexMap::new(),
        },
        prompt_info: PromptInfo::default(),
        created_at: None,
        updated_at: None,
        version: Some(2),
        environment: "development".to_owned(),
        created_by: None,
    }
}

pub(crate) fn messages(text: &str) -> Vec<Json> {
    serde_json::from_str(text).expect("the fixture messages are JSON")
}

pub(crate) fn params(text: &str) -> PromptParams {
    serde_json::from_str(text).expect("the fixture params are JSON")
}

pub(crate) fn logging() -> LoggingState {
    let init = LoggingInit {
        model: "gpt-4o".to_owned(),
        call_type: "completion".to_owned(),
        start_time: DateTime::parse_from_rfc3339("2026-01-01T00:00:00+00:00")
            .expect("the fixture is RFC 3339"),
        litellm_call_id: "call-1".to_owned(),
        function_id: "fn-1".to_owned(),
        messages: None,
        stream: None,
        litellm_trace_id: None,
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
        &Redactor::new(MINIMUM_CUSTOM_KEY_LENGTH).expect("the redactor compiles"),
        || "trace-1".to_owned(),
        Duration::default,
    )
    .expect("the fixture builds")
}
