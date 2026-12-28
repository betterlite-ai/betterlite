#![cfg(test)]

use std::future::ready;
use std::sync::Arc;
use std::time::SystemTime;

use async_trait::async_trait;
use betterlite_config::sections::guardrail_identity::item::GuardrailValue;
use betterlite_config::sections::guardrail_params::mode::LitellmParamsMode;
use betterlite_core::api::responses_tool_results::caller_store::ToolCallStore;
use betterlite_core::guardrails::streaming_rewrite::shapes::RequestData;
use betterlite_guardrails::guardrail_base::GuardrailBase;
use betterlite_guardrails::guardrail_base::failure::GuardrailFailure;
use betterlite_guardrails::guardrail_base::settings::GuardrailSettings;
use betterlite_guardrails::guardrail_deployment::hook_target::PreCallOutcome;
use betterlite_guardrails::guardrail_deployment::markers::PreCallToken;
use betterlite_openai::openai_base_config::Object as JsonMap;
use futures_util::future::BoxFuture;
use futures_util::stream;

use crate::guardrails::callback_caps::errors::{GuardrailGateError, ProxyHookError};
use crate::guardrails::callback_caps::traits::{
    GuardrailCallback, GuardrailEvent, HookOverrides, ProxyCallback, ProxyCallbackSource,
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
use crate::guardrails::proxy_stream_wrapper::env::{HookStream, ItemStream, IteratorCall};
use crate::guardrails::unified_guardrail::apply_record::InvocationClock;
use crate::guardrails::unified_guardrail::hooks::{
    CallResponse, GuardrailToRun, HookRequest, InputCall,
};
use crate::guardrails::unified_guardrail::recorder::MetadataGuardrailRecorder;
use crate::proxy_logging::session_hooks::fields::CallerToolCallStore;
use crate::proxy_logging::state::ProxyLogging;
use crate::proxy_logging::state::callbacks::add_guardrail_callbacks;
use crate::proxy_logging::stream_guardrails::{
    CallbackContract, StreamParts, StreamTranslations, install_stream_parts,
};

const UNUSED: &str = "the success log tests only read the guardrail's event hook";

// a guardrail whose settings say post_call, and the installed parts that answer them; nothing runs the guardrail itself
struct PostCallGuard;

impl GuardrailCallback for PostCallGuard {
    fn guardrail_name(&self) -> Option<&str> {
        Some("post-call-guard")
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
        Ok(true)
    }

    fn mark_pre_call_hook_ran(&self, _data: &mut JsonMap) {}
}

#[async_trait]
impl ProxyCallback for PostCallGuard {
    fn overrides(&self) -> HookOverrides {
        HookOverrides::default()
    }

    fn class_name(&self) -> &'static str {
        "PostCallGuard"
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
        Some(self)
    }
}

pub(crate) struct Listed;

impl ProxyCallbackSource for Listed {
    fn callbacks(&self) -> BoxFuture<'_, Vec<Arc<dyn ProxyCallback>>> {
        let guard: Arc<dyn ProxyCallback> = Arc::new(PostCallGuard);
        Box::pin(ready(vec![guard]))
    }
}

// every guardrail callback's settings say event_hook post_call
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

// the hook execution and pipelines of the installed parts, none of which a request here reaches
struct Unused;

#[async_trait]
impl UnifiedHooks for Unused {
    async fn run(&self, _call: UnifiedCall<'_>) -> Result<HookAnswer, ProxyHookError> {
        Err(ProxyHookError::Other(UNUSED.to_owned()))
    }
}

impl GuardrailBalancer for Unused {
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

impl InvocationClock for Unused {
    fn now(&self) -> SystemTime {
        SystemTime::UNIX_EPOCH
    }
}

impl PipelineUnifiedHooks for Unused {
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
        let untouched: Option<GuardrailValue> = None;
        Box::pin(async move { Ok(untouched) })
    }
}

impl OwnGuardrailHooks for Unused {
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

impl StreamTranslations for Unused {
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

impl PipelineCallbacks for Unused {
    fn find_guardrail_callback(&self, _guardrail_name: &str) -> Option<StreamingSupport> {
        None
    }
}

pub(crate) fn installed_parts() -> StreamParts {
    let hooks = HookExecution {
        unified: Arc::new(Unused),
        balancer: Arc::new(Unused),
        bases: Arc::new(PostCallBases),
        recorder: Arc::new(MetadataGuardrailRecorder),
        metrics: None,
        sensitive_routing: None,
        sink: Arc::new(NoSpans),
        clock: Arc::new(Unused),
    };
    let executor = PipelineExecutor {
        lookup: Arc::new(RegisteredGuardrails(Vec::new())),
        unified: Arc::new(Unused),
        own_hooks: Arc::new(Unused),
        pre_call_token: PreCallToken("success-log".to_owned()),
        record_applied: |_data: &mut RequestData, _guardrail_name: &str| {},
    };
    StreamParts {
        pipelines: Arc::new(PipelineExecution {
            executor: Arc::new(executor),
            hooks: Arc::new(hooks),
            tool_calls: Arc::new(CallerToolCallStore {
                store: Arc::new(ToolCallStore::new(Arc::new(|| 0.0_f64)).unwrap()),
                master_key: false,
            }),
        }),
        translations: Arc::new(Unused),
        deployments: None,
        pipeline_callbacks: Arc::new(Unused),
    }
}

// startup installs the parts whose bases answer a callback's event hook, and the guardrail callbacks beside them
pub(crate) fn guard_post_call(logging: &ProxyLogging, guarded: bool) {
    if guarded {
        install_stream_parts(logging, installed_parts()).unwrap();
        add_guardrail_callbacks(logging, Arc::new(Listed));
    }
}
