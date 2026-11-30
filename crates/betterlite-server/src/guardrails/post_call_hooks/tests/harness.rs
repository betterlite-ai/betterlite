use std::collections::{BTreeMap, BTreeSet};
use std::future::ready;
use std::io;
use std::str;
use std::sync::{Arc, Mutex, PoisonError};
use std::time::SystemTime;

use async_trait::async_trait;
use betterlite_auth::resolved_key::auth::UserAPIKeyAuth;
use betterlite_config::sections::guardrail_identity::item::GuardrailValue;
use betterlite_config::sections::settings::JsonValue;
use betterlite_core::guardrails::streaming_rewrite::shapes::RequestData;
use betterlite_core::guardrails::streaming_rewrite::traits::{
    ApplySurface, HookSurface, PostCallSurface,
};
use betterlite_core::routes::CallType;
use betterlite_guardrails::generic_guardrail_contracts::GuardrailInputType;
use betterlite_guardrails::guardrail_base::GuardrailBase;
use betterlite_guardrails::guardrail_base::failure::GuardrailFailure;
use betterlite_guardrails::guardrail_base::inputs::{GuardrailApiInputs, GuardrailLogTarget};
use betterlite_guardrails::guardrail_base::settings::{GuardrailSettings, GuardrailSwitches};
use betterlite_guardrails::guardrail_deployment::hook_target::PreCallOutcome;
use betterlite_guardrails::guardrail_deployment::markers::PreCallToken;
use betterlite_guardrails::guardrail_records::error::GuardrailSpanError;
use betterlite_guardrails::guardrail_records::record::{
    GuardrailInvocationRecord, GuardrailSpanSink,
};
use betterlite_logging::prometheus_latency::guardrail_series::{
    GuardrailObservation, GuardrailStatus,
};
use betterlite_models::model_registration::JsonObject;
use betterlite_openai::openai_base_config::Object as JsonMap;
use rust_decimal::Decimal;
use tracing::Level;
use tracing::subscriber::{DefaultGuard, set_default};
use tracing_subscriber::fmt::{MakeWriter, fmt};

use super::super::PostCallServices;
use super::super::chunk::{A2aText, StreamTranslation, StreamTranslationSource};
use super::support::CallLog;
use crate::guardrails::callback_caps::errors::ProxyHookError;
use crate::guardrails::callback_caps::traits::ProxyCallback;
use crate::guardrails::hook_execution::execute::{
    BalanceError, GuardrailBalancer, GuardrailBases, GuardrailHook, HookAnswer, HookExecution,
    UnifiedCall, UnifiedHooks,
};
use crate::guardrails::hook_execution::metrics::GuardrailMetrics;
use crate::guardrails::pipeline_execution::PipelineExecution;
use crate::guardrails::pipeline_executor::executor::PipelineExecutor;
use crate::guardrails::pipeline_executor::hooks::{
    HookFuture, OwnGuardrailHooks, OwnPostCall, OwnPreCall, PipelineGuardrail,
    PipelineUnifiedHooks, RegisteredEntry, RegisteredGuardrails, StepGuardrail,
};
use crate::guardrails::pipeline_slots::deferral::DeferralContext;
use crate::guardrails::pipeline_slots::model_guardrails::{Deployment, DeploymentGuardrails};
use crate::guardrails::pipeline_slots::streaming::{PipelineCallbacks, StreamingSupport};
use crate::guardrails::unified_guardrail::apply_record::InvocationClock;
use crate::guardrails::unified_guardrail::hooks::{
    CallResponse, GuardrailToRun, HookRequest, InputCall,
};
use crate::guardrails::unified_guardrail::recorder::MetadataGuardrailRecorder;

#[derive(Clone)]
pub(crate) struct UnifiedSeen {
    pub(crate) class_name: String,
    pub(crate) call_type: CallType,
    pub(crate) response: JsonValue,
}

#[derive(Debug, Clone, Default, PartialEq)]
pub(crate) enum UnifiedAnswer {
    // returns the response it was given
    #[default]
    Echo,
    Nothing,
    Replace(JsonValue),
    Fail(ProxyHookError),
}

pub(crate) struct FakeUnified {
    pub(crate) log: Arc<CallLog>,
    pub(crate) seen: Mutex<Vec<UnifiedSeen>>,
    answer: Mutex<UnifiedAnswer>,
}

impl FakeUnified {
    pub(crate) fn set_answer(&self, answer: UnifiedAnswer) {
        *self.answer.lock().unwrap_or_else(PoisonError::into_inner) = answer;
    }

    pub(crate) fn seen(&self) -> Vec<UnifiedSeen> {
        self.seen
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }
}

#[async_trait]
impl UnifiedHooks for FakeUnified {
    async fn run(&self, call: UnifiedCall<'_>) -> Result<HookAnswer, ProxyHookError> {
        let response = match &call.hook {
            GuardrailHook::PostCall(response) => response.clone(),
            GuardrailHook::PreCall | GuardrailHook::DuringCall => JsonValue::Null,
        };
        self.seen
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .push(UnifiedSeen {
                class_name: call.guardrail.class_name().to_owned(),
                call_type: call.context.call_type,
                response: response.clone(),
            });
        self.log
            .push(format!("{}:unified", call.guardrail.class_name()));
        match &*self.answer.lock().unwrap_or_else(PoisonError::into_inner) {
            UnifiedAnswer::Echo => Ok(HookAnswer::PostCall(Some(response))),
            UnifiedAnswer::Nothing => Ok(HookAnswer::PostCall(None)),
            UnifiedAnswer::Replace(replacement) => {
                Ok(HookAnswer::PostCall(Some(replacement.clone())))
            }
            UnifiedAnswer::Fail(error) => Err(error.clone()),
        }
    }
}

impl PipelineUnifiedHooks for FakeUnified {
    fn run_pre_call<'scope, 'call>(
        &'scope self,
        _call: InputCall<'call, StepGuardrail<'call>>,
    ) -> HookFuture<'call, Result<(), GuardrailFailure>>
    where
        'scope: 'call,
    {
        Box::pin(ready(Ok(())))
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
        Box::pin(ready(Ok(None)))
    }
}

#[derive(Clone)]
pub(crate) struct RecordedPost {
    pub(crate) name: String,
    pub(crate) response: Option<GuardrailValue>,
}

#[derive(Debug, Clone, Default, PartialEq)]
pub(crate) enum PostScript {
    #[default]
    Nothing,
    Replace(GuardrailValue),
    Mutate(GuardrailValue),
}

#[derive(Default)]
pub(crate) struct FakeOwnHooks {
    pub(crate) post_calls: Mutex<Vec<RecordedPost>>,
    script: Mutex<PostScript>,
}

impl FakeOwnHooks {
    pub(crate) fn set_script(&self, script: PostScript) {
        *self.script.lock().unwrap_or_else(PoisonError::into_inner) = script;
    }

    pub(crate) fn post_calls(&self) -> Vec<RecordedPost> {
        self.post_calls
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }
}

impl OwnGuardrailHooks for FakeOwnHooks {
    fn pre_call<'hook>(
        &'hook self,
        _call: OwnPreCall<'hook>,
    ) -> HookFuture<'hook, Result<PreCallOutcome, GuardrailFailure>> {
        Box::pin(ready(Ok(PreCallOutcome::Unchanged)))
    }

    fn post_call_success<'hook>(
        &'hook self,
        mut call: OwnPostCall<'hook>,
    ) -> HookFuture<'hook, Result<Option<GuardrailValue>, GuardrailFailure>> {
        Box::pin(ready(answer_post(self, &mut call)))
    }
}

fn answer_post(
    hooks: &FakeOwnHooks,
    call: &mut OwnPostCall<'_>,
) -> Result<Option<GuardrailValue>, GuardrailFailure> {
    hooks
        .post_calls
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .push(RecordedPost {
            name: call.guardrail_name.to_owned(),
            response: call.response.clone(),
        });
    match &*hooks.script.lock().unwrap_or_else(PoisonError::into_inner) {
        PostScript::Nothing => Ok(None),
        PostScript::Replace(value) => Ok(Some(value.clone())),
        PostScript::Mutate(value) => {
            *call.response = Some(value.clone());
            Ok(None)
        }
    }
}

pub(crate) struct FakePipelineGuardrail {
    name: String,
    base: Arc<GuardrailBase>,
}

impl PipelineGuardrail for FakePipelineGuardrail {
    fn guardrail_name(&self) -> Option<&str> {
        Some(&self.name)
    }

    fn guardrail_base(&self) -> &Arc<GuardrailBase> {
        &self.base
    }

    fn hook_surface(&self) -> HookSurface {
        HookSurface {
            apply: ApplySurface {
                own_apply_guardrail: false,
                use_native_lifecycle_hooks: false,
            },
            post_call: PostCallSurface {
                own_success_hook: true,
                own_streaming_iterator_hook: false,
            },
        }
    }

    fn records_own_information(&self) -> bool {
        false
    }

    fn messages_cover_full_request(&self) -> bool {
        false
    }

    fn scan_raw_request(&self) -> bool {
        false
    }

    fn apply_guardrail(
        &self,
        inputs: GuardrailApiInputs,
        _request_data: &mut RequestData,
        _input_type: GuardrailInputType,
        _logging_obj: Option<&mut GuardrailLogTarget>,
    ) -> HookFuture<'_, Result<GuardrailApiInputs, GuardrailFailure>> {
        Box::pin(ready(Ok(inputs)))
    }
}

pub(crate) fn pipeline_guardrail(name: &str) -> Arc<dyn PipelineGuardrail> {
    Arc::new(FakePipelineGuardrail {
        name: name.to_owned(),
        base: Arc::new(GuardrailBase {
            settings: GuardrailSettings {
                guardrail_name: Some(name.to_owned()),
                supported_event_hooks: None,
                event_hook: None,
                default_on: false,
                mask_request_content: false,
                mask_response_content: false,
                violation_message_template: None,
                end_session_after_n_fails: None,
                on_violation: None,
                realtime_violation_message: None,
                on_sensitive_data: None,
                sensitive_data_route_to_model: None,
                sticky_session_routing: false,
                run_in_parallel: false,
                scan_raw_request: false,
                only_scan_new_messages: false,
                timeout: None,
                switches: GuardrailSwitches::default(),
            },
            mode: None,
        }),
    })
}

pub(crate) fn record_applied(data: &mut RequestData, guardrail_name: &str) {
    let entry = data
        .entry("applied".to_owned())
        .or_insert_with(|| GuardrailValue::Array(Vec::new()));
    if let GuardrailValue::Array(names) = entry {
        names.push(GuardrailValue::Text(guardrail_name.to_owned()));
    }
}

#[derive(Default)]
pub(crate) struct FakeDeployments {
    guardrails: Mutex<Option<JsonValue>>,
    pub(crate) calls: Mutex<Vec<String>>,
}

impl FakeDeployments {
    pub(crate) fn set_guardrails(&self, guardrails: Option<JsonValue>) {
        *self
            .guardrails
            .lock()
            .unwrap_or_else(PoisonError::into_inner) = guardrails;
    }

    pub(crate) fn calls(&self) -> Vec<String> {
        self.calls
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }
}

impl DeploymentGuardrails for FakeDeployments {
    fn get_deployment(&self, model_id: &str) -> Option<Deployment> {
        self.calls
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .push(model_id.to_owned());
        let guardrails = self
            .guardrails
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone();
        Some(Deployment { guardrails })
    }

    fn get_model_list(&self, _model_name: &str, _team_id: Option<&str>) -> Vec<Deployment> {
        Vec::new()
    }
}

#[derive(Default)]
pub(crate) struct FakeDeferral {
    pub(crate) asked: Mutex<Vec<String>>,
}

impl FakeDeferral {
    pub(crate) fn asked(&self) -> Vec<String> {
        self.asked
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }
}

impl DeferralContext for FakeDeferral {
    fn resolved_policy_guardrails(&self, policy_name: &str) -> Vec<String> {
        self.asked
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .push(policy_name.to_owned());
        Vec::new()
    }

    fn standalone_pre_call_guardrails(&self, _data: &JsonMap) -> BTreeSet<String> {
        BTreeSet::new()
    }
}

#[derive(Default)]
pub(crate) struct FakePipelineCallbacks {
    support: Mutex<BTreeMap<String, StreamingSupport>>,
}

impl FakePipelineCallbacks {
    pub(crate) fn set_support(&self, guardrail_name: &str, support: StreamingSupport) {
        self.support
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .insert(guardrail_name.to_owned(), support);
    }
}

impl PipelineCallbacks for FakePipelineCallbacks {
    fn find_guardrail_callback(&self, guardrail_name: &str) -> Option<StreamingSupport> {
        self.support
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .get(guardrail_name)
            .copied()
    }
}

pub(crate) struct FakeA2a {
    answer: Mutex<Result<String, ProxyHookError>>,
    pub(crate) bodies: Mutex<Vec<JsonObject>>,
}

impl Default for FakeA2a {
    fn default() -> Self {
        Self {
            answer: Mutex::new(Ok(String::new())),
            bodies: Mutex::new(Vec::new()),
        }
    }
}

impl FakeA2a {
    pub(crate) fn set_answer(&self, answer: Result<String, ProxyHookError>) {
        *self.answer.lock().unwrap_or_else(PoisonError::into_inner) = answer;
    }

    pub(crate) fn bodies(&self) -> Vec<JsonObject> {
        self.bodies
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }
}

impl A2aText for FakeA2a {
    fn extract_text(&self, response: &JsonObject) -> Result<String, ProxyHookError> {
        self.bodies
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .push(response.clone());
        self.answer
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }
}

pub(crate) struct FakeTranslation {
    translation: Mutex<StreamTranslation>,
}

impl Default for FakeTranslation {
    fn default() -> Self {
        Self {
            translation: Mutex::new(StreamTranslation::Absent),
        }
    }
}

impl FakeTranslation {
    pub(crate) fn set(&self, translation: StreamTranslation) {
        *self
            .translation
            .lock()
            .unwrap_or_else(PoisonError::into_inner) = translation;
    }
}

impl StreamTranslationSource for FakeTranslation {
    fn translation(&self, _user_api_key_dict: &UserAPIKeyAuth) -> StreamTranslation {
        *self
            .translation
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Observed {
    pub(crate) name: String,
    pub(crate) latency: Decimal,
    pub(crate) status: GuardrailStatus,
    pub(crate) error_type: Option<String>,
    pub(crate) hook_type: String,
}

#[derive(Default)]
pub(crate) struct FakeMetrics(Mutex<Vec<Observed>>);

impl FakeMetrics {
    pub(crate) fn observed(&self) -> Vec<Observed> {
        self.0
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }
}

impl GuardrailMetrics for FakeMetrics {
    fn record(&self, observation: &GuardrailObservation<'_>) {
        self.0
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .push(Observed {
                name: observation.guardrail_name.to_owned(),
                latency: observation.latency_seconds,
                status: observation.status,
                error_type: observation.error_type.map(str::to_owned),
                hook_type: observation.hook_type.to_owned(),
            });
    }
}

struct NoBases;

impl GuardrailBases for NoBases {
    fn base(&self, _callback: &dyn ProxyCallback) -> Option<Arc<GuardrailBase>> {
        None
    }
}

struct NoBalancer;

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

struct NoSpanSink;

impl GuardrailSpanSink for NoSpanSink {
    fn emit(&self, _record: &GuardrailInvocationRecord) -> Result<(), GuardrailSpanError> {
        Ok(())
    }
}

struct EpochClock;

impl InvocationClock for EpochClock {
    fn now(&self) -> SystemTime {
        SystemTime::UNIX_EPOCH
    }
}

pub(crate) struct Harness {
    pub(crate) log: Arc<CallLog>,
    pub(crate) metrics: Arc<FakeMetrics>,
    pub(crate) unified: Arc<FakeUnified>,
    pub(crate) own: Arc<FakeOwnHooks>,
    pub(crate) deployments: Arc<FakeDeployments>,
    pub(crate) deferral: Arc<FakeDeferral>,
    pub(crate) pipeline_callbacks: Arc<FakePipelineCallbacks>,
    pub(crate) a2a: Arc<FakeA2a>,
    pub(crate) translation: Arc<FakeTranslation>,
    pub(crate) guardrails: Vec<Arc<dyn PipelineGuardrail>>,
}

impl Harness {
    pub(crate) fn new(guardrails: Vec<Arc<dyn PipelineGuardrail>>) -> Self {
        let log = Arc::new(CallLog::default());
        Self {
            unified: Arc::new(FakeUnified {
                log: Arc::clone(&log),
                seen: Mutex::new(Vec::new()),
                answer: Mutex::new(UnifiedAnswer::Echo),
            }),
            log,
            metrics: Arc::new(FakeMetrics::default()),
            own: Arc::new(FakeOwnHooks::default()),
            deployments: Arc::new(FakeDeployments::default()),
            deferral: Arc::new(FakeDeferral::default()),
            pipeline_callbacks: Arc::new(FakePipelineCallbacks::default()),
            a2a: Arc::new(FakeA2a::default()),
            translation: Arc::new(FakeTranslation::default()),
            guardrails,
        }
    }

    pub(crate) fn services(&self) -> PostCallServices {
        self.build(true)
    }

    pub(crate) fn services_without_router(&self) -> PostCallServices {
        self.build(false)
    }

    fn build(&self, with_router: bool) -> PostCallServices {
        let entries: Vec<RegisteredEntry> = self
            .guardrails
            .iter()
            .map(|held| RegisteredEntry(Arc::clone(held)))
            .collect();
        let unified: Arc<dyn UnifiedHooks> = Arc::<FakeUnified>::clone(&self.unified);
        let pipeline_unified: Arc<dyn PipelineUnifiedHooks> =
            Arc::<FakeUnified>::clone(&self.unified);
        let own_hooks: Arc<dyn OwnGuardrailHooks> = Arc::<FakeOwnHooks>::clone(&self.own);
        let metrics: Arc<dyn GuardrailMetrics> = Arc::<FakeMetrics>::clone(&self.metrics);
        let executor = PipelineExecutor {
            lookup: Arc::new(RegisteredGuardrails(entries)),
            unified: pipeline_unified,
            own_hooks,
            pre_call_token: PreCallToken("tok".to_owned()),
            record_applied,
        };
        let hooks = HookExecution {
            unified,
            balancer: Arc::new(NoBalancer),
            bases: Arc::new(NoBases),
            recorder: Arc::new(MetadataGuardrailRecorder),
            metrics: Some(metrics),
            sensitive_routing: None,
            sink: Arc::new(NoSpanSink),
            clock: Arc::new(EpochClock),
        };
        let deployments: Option<Arc<dyn DeploymentGuardrails + Send + Sync>> = if with_router {
            let finder: Arc<dyn DeploymentGuardrails + Send + Sync> =
                Arc::<FakeDeployments>::clone(&self.deployments);
            Some(finder)
        } else {
            None
        };
        let deferral: Arc<dyn DeferralContext + Send + Sync> =
            Arc::<FakeDeferral>::clone(&self.deferral);
        let pipeline_callbacks: Arc<dyn PipelineCallbacks + Send + Sync> =
            Arc::<FakePipelineCallbacks>::clone(&self.pipeline_callbacks);
        let a2a_text: Arc<dyn A2aText> = Arc::<FakeA2a>::clone(&self.a2a);
        let stream_translation: Arc<dyn StreamTranslationSource> =
            Arc::<FakeTranslation>::clone(&self.translation);
        PostCallServices {
            pipelines: Arc::new(PipelineExecution {
                executor: Arc::new(executor),
                hooks: Arc::new(hooks),
            }),
            deferral,
            deployments,
            pipeline_callbacks,
            a2a_text,
            stream_translation,
        }
    }
}

#[derive(Clone, Default)]
pub(crate) struct LogBuffer(Arc<Mutex<Vec<u8>>>);

impl LogBuffer {
    pub(crate) fn contents(&self) -> String {
        let bytes = self.0.lock().unwrap_or_else(PoisonError::into_inner);
        str::from_utf8(&bytes)
            .expect("the captured log lines are UTF-8")
            .to_owned()
    }
}

impl io::Write for LogBuffer {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        self.0
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .extend_from_slice(buf);
        Ok(buf.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

impl MakeWriter<'_> for LogBuffer {
    type Writer = Self;

    fn make_writer(&self) -> Self {
        self.clone()
    }
}

pub(crate) fn capture_logs() -> (LogBuffer, DefaultGuard) {
    let buffer = LogBuffer::default();
    let subscriber = fmt()
        .with_ansi(false)
        .without_time()
        .with_target(false)
        .with_max_level(Level::WARN)
        .with_writer(buffer.clone())
        .finish();
    (buffer, set_default(subscriber))
}
