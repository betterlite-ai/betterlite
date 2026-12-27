use std::future::ready;
use std::sync::{Arc, Mutex, PoisonError};
use std::time::SystemTime;

use async_trait::async_trait;
use betterlite_config::sections::guardrail_identity::item::GuardrailValue;
use betterlite_config::sections::guardrail_params::mode::LitellmParamsMode;
use betterlite_config::sections::settings::JsonValue;
use betterlite_core::api::responses_tool_results::caller_store::ToolCallStore;
use betterlite_core::guardrails::streaming_rewrite::shapes::{RequestData, StreamItem};
use betterlite_guardrails::generic_guardrail_contracts::GuardrailInputType;
use betterlite_guardrails::guardrail_base::GuardrailBase;
use betterlite_guardrails::guardrail_base::contract::GuardrailContract as _;
use betterlite_guardrails::guardrail_base::failure::GuardrailFailure;
use betterlite_guardrails::guardrail_base::inputs::GuardrailApiInputs;
use betterlite_guardrails::guardrail_base::settings::GuardrailSettings;
use betterlite_guardrails::guardrail_deployment::hook_target::PreCallOutcome;
use betterlite_guardrails::guardrail_deployment::markers::PreCallToken;
use betterlite_guardrails::guardrail_message_scope::Object;
use betterlite_openai::openai_base_config::Object as JsonMap;
use futures_util::future::BoxFuture;
use futures_util::stream;

use super::super::{CallbackContract, StreamParts, StreamTranslations};
use crate::guardrails::callback_caps::errors::{GuardrailGateError, ProxyHookError};
use crate::guardrails::callback_caps::traits::{
    GuardrailCallback, GuardrailEvent, HookOverrides, ProxyCallback,
};
use crate::guardrails::catalog_apply::ports::NoSpans;
use crate::guardrails::hook_execution::execute::{
    BalanceError, GuardrailBalancer, GuardrailBases, HookAnswer, HookExecution, UnifiedCall,
    UnifiedHooks,
};
use crate::guardrails::pipeline_execution::PipelineExecution;
use crate::guardrails::pipeline_executor::executor::PipelineExecutor;
use crate::guardrails::pipeline_executor::hooks::{
    HookFuture, OwnGuardrailHooks, OwnPostCall, OwnPreCall, PipelineGuardrail,
    PipelineGuardrailLookup, PipelineUnifiedHooks, StepGuardrail,
};
use crate::guardrails::pipeline_slots::model_guardrails::{Deployment, DeploymentGuardrails};
use crate::guardrails::pipeline_slots::streaming::{PipelineCallbacks, StreamingSupport};
use crate::guardrails::post_call_hooks::chunk::StreamTranslation;
use crate::guardrails::proxy_stream_wrapper::env::{HookStream, ItemStream, IteratorCall};
use crate::guardrails::proxy_stream_wrapper::error::StreamWrapError;
use crate::guardrails::unified_guardrail::apply_record::InvocationClock;
use crate::guardrails::unified_guardrail::hooks::{
    CallResponse, GuardrailToRun, HookRequest, InputCall,
};
use crate::guardrails::unified_guardrail::recorder::MetadataGuardrailRecorder;
use crate::guardrails::unified_stream::StreamOutput;
use crate::guardrails::unified_stream::error::StreamLoopError;
use crate::guardrails::unified_stream_hook::error::StreamHookError;
use crate::proxy_logging::session_hooks::fields::CallerToolCallStore;

pub(super) const ROUTE: &str = "/v1/chat/completions";

pub(super) fn text(value: &str) -> StreamItem {
    StreamItem::Json(GuardrailValue::Text(value.to_owned()))
}

pub(super) fn guardrail_failure(message: String) -> StreamHookError<StreamWrapError> {
    StreamHookError::Loop(StreamLoopError::Guardrail {
        source: GuardrailFailure::Other(message),
    })
}

// What the probe's guardrail answers to should_run_guardrail
#[derive(Clone, Copy)]
pub(super) enum Gate {
    Run(bool),
    TagMode,
    NotList,
}

pub(super) struct ProbeGuardrail {
    pub(super) name: &'static str,
    pub(super) gate: Gate,
}

impl GuardrailCallback for ProbeGuardrail {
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
        _data: &JsonMap,
        _event: GuardrailEvent,
    ) -> Result<bool, GuardrailGateError> {
        match self.gate {
            Gate::Run(run) => Ok(run),
            Gate::TagMode => Err(GuardrailGateError::TagMode),
            Gate::NotList => Err(GuardrailGateError::RequestedNotList),
        }
    }

    fn mark_pre_call_hook_ran(&self, _data: &mut JsonMap) {}
}

// A listed callback whose own iterator and apply_guardrail both stop the stream with its class name
pub(super) struct Probe {
    pub(super) class: &'static str,
    pub(super) hooks: HookOverrides,
    pub(super) native: bool,
    pub(super) guardrail: Option<ProbeGuardrail>,
}

impl Probe {
    pub(super) fn named(class: &'static str, hooks: HookOverrides, gate: Gate) -> Self {
        Self {
            class,
            hooks,
            native: false,
            guardrail: Some(ProbeGuardrail { name: class, gate }),
        }
    }
}

impl ProxyCallback for Probe {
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

    fn iterator_hook<'stream>(
        &'stream self,
        _source: ItemStream<'stream>,
        _call: IteratorCall<'stream>,
    ) -> HookStream<'stream> {
        let stopped = guardrail_failure(format!("blocked by {}", self.class));
        Box::pin(stream::iter([Err::<StreamOutput, _>(stopped)]))
    }

    fn apply_guardrail<'call>(
        &'call self,
        _inputs: GuardrailApiInputs,
        _data: &'call mut Object,
        _input_type: GuardrailInputType,
    ) -> BoxFuture<'call, Result<GuardrailApiInputs, GuardrailFailure>> {
        let failure = GuardrailFailure::Other(format!("rejected by {}", self.class));
        Box::pin(ready(Err(failure)))
    }
}

// A plain logger that keeps every default hook
pub(super) struct Quiet;

impl ProxyCallback for Quiet {
    fn overrides(&self) -> HookOverrides {
        HookOverrides::default()
    }

    fn class_name(&self) -> &'static str {
        "quiet"
    }

    fn is_base_logger(&self) -> bool {
        true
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
}

// UnifiedLLMGuardrails at the route: it runs the callback's apply_guardrail once and stops on its failure
pub(super) struct FakeTranslations {
    pub(super) translation: StreamTranslation,
    pub(super) asked: Mutex<Vec<Option<String>>>,
    pub(super) hooked: Mutex<Vec<Option<String>>>,
}

impl FakeTranslations {
    pub(super) fn new(translation: StreamTranslation) -> Self {
        Self {
            translation,
            asked: Mutex::new(Vec::new()),
            hooked: Mutex::new(Vec::new()),
        }
    }
}

pub(super) fn routes(list: &Mutex<Vec<Option<String>>>) -> Vec<Option<String>> {
    list.lock().unwrap_or_else(PoisonError::into_inner).clone()
}

fn record(list: &Mutex<Vec<Option<String>>>, route: Option<&str>) {
    list.lock()
        .unwrap_or_else(PoisonError::into_inner)
        .push(route.map(str::to_owned));
}

impl StreamTranslations for FakeTranslations {
    fn route_translation(&self, request_route: Option<&str>) -> StreamTranslation {
        record(&self.asked, request_route);
        self.translation
    }

    fn iterator_hook<'stream>(
        &'stream self,
        guardrail: CallbackContract,
        _source: ItemStream<'stream>,
        _call: IteratorCall<'stream>,
        request_route: Option<&'stream str>,
    ) -> HookStream<'stream> {
        record(&self.hooked, request_route);
        Box::pin(stream::once(async move {
            let mut data = Object::new();
            let inputs = GuardrailApiInputs::default();
            let applied = guardrail
                .apply_guardrail(inputs, &mut data, GuardrailInputType::Response, None)
                .await;
            match applied {
                Ok(_) => Ok(StreamOutput::Item(text("applied"))),
                Err(failure) => Err(StreamHookError::Loop(StreamLoopError::Guardrail {
                    source: failure,
                })),
            }
        }))
    }
}

// scan runs through apply_guardrail, slow only where the translation assembles the stream
struct FakePipelineCallbacks;

impl PipelineCallbacks for FakePipelineCallbacks {
    fn find_guardrail_callback(&self, guardrail_name: &str) -> Option<StreamingSupport> {
        match guardrail_name {
            "scan" => Some(StreamingSupport {
                unified_execution: true,
                streaming_execution: false,
            }),
            "slow" => Some(StreamingSupport {
                unified_execution: false,
                streaming_execution: true,
            }),
            _ => None,
        }
    }
}

// Every model group carries the guardrail named model-guard
struct FakeDeployments;

impl DeploymentGuardrails for FakeDeployments {
    fn get_deployment(&self, _model_id: &str) -> Option<Deployment> {
        None
    }

    fn get_model_list(&self, _model_name: &str, _team_id: Option<&str>) -> Vec<Deployment> {
        vec![Deployment {
            guardrails: Some(JsonValue::Array(vec![JsonValue::String(
                "model-guard".to_owned(),
            )])),
        }]
    }
}

// No guardrail is registered, so the executor records every step as a missing guardrail
struct NoGuardrails;

impl PipelineGuardrailLookup for NoGuardrails {
    fn find(&self, _guardrail_name: &str) -> Option<Arc<dyn PipelineGuardrail>> {
        None
    }
}

const UNUSED: &str = "the stream guardrail tests never run this hook";

impl PipelineUnifiedHooks for NoGuardrails {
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

impl OwnGuardrailHooks for NoGuardrails {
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

#[async_trait]
impl UnifiedHooks for NoGuardrails {
    async fn run(&self, _call: UnifiedCall<'_>) -> Result<HookAnswer, ProxyHookError> {
        Err(ProxyHookError::Other(UNUSED.to_owned()))
    }
}

impl GuardrailBalancer for NoGuardrails {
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

impl InvocationClock for NoGuardrails {
    fn now(&self) -> SystemTime {
        SystemTime::UNIX_EPOCH
    }
}

// Every guardrail callback's settings say event_hook post_call
struct PostCallBases;

impl GuardrailBases for PostCallBases {
    fn base(&self, callback: &dyn ProxyCallback) -> Option<Arc<GuardrailBase>> {
        let name = callback.guardrail()?.guardrail_name().map(str::to_owned);
        let mut base = GuardrailBase::new(GuardrailSettings::default(), false).ok()?;
        base.settings.guardrail_name = name;
        base.settings.event_hook = Some(LitellmParamsMode::One("post_call".to_owned()));
        Some(Arc::new(base))
    }
}

fn pipeline_execution() -> PipelineExecution {
    let hooks = HookExecution {
        unified: Arc::new(NoGuardrails),
        balancer: Arc::new(NoGuardrails),
        bases: Arc::new(PostCallBases),
        recorder: Arc::new(MetadataGuardrailRecorder),
        metrics: None,
        sensitive_routing: None,
        sink: Arc::new(NoSpans),
        clock: Arc::new(NoGuardrails),
    };
    let executor = PipelineExecutor {
        lookup: Arc::new(NoGuardrails),
        unified: Arc::new(NoGuardrails),
        own_hooks: Arc::new(NoGuardrails),
        pre_call_token: PreCallToken("stream".to_owned()),
        record_applied: |_data: &mut RequestData, _guardrail_name: &str| {},
    };
    PipelineExecution {
        executor: Arc::new(executor),
        hooks: Arc::new(hooks),
        tool_calls: Arc::new(CallerToolCallStore {
            store: Arc::new(ToolCallStore::new(Arc::new(|| 0.0_f64)).unwrap()),
            master_key: false,
        }),
    }
}

pub(super) fn parts(translations: Arc<FakeTranslations>, with_router: bool) -> StreamParts {
    let deployments = with_router
        .then(|| -> Arc<dyn DeploymentGuardrails + Send + Sync> { Arc::new(FakeDeployments) });
    StreamParts {
        pipelines: Arc::new(pipeline_execution()),
        translations,
        deployments,
        pipeline_callbacks: Arc::new(FakePipelineCallbacks),
    }
}
