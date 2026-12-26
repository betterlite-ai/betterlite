use std::collections::BTreeMap;
use std::sync::Arc;
use std::time::SystemTime;

use async_trait::async_trait;
use betterlite_auth::resolved_key::auth::{AuthInput, UserAPIKeyAuth};
use betterlite_config::sections::guardrail_params::mode::LitellmParamsMode;
use betterlite_config::sections::settings::JsonValue;
use betterlite_core::routes::CallType;
use betterlite_core::routes::hook_call_type::HookCallType;
use betterlite_guardrails::guardrail_base::GuardrailBase;
use betterlite_guardrails::guardrail_base::failure::GuardrailFailure;
use betterlite_guardrails::guardrail_base::settings::{GuardrailSettings, GuardrailSwitches};
use betterlite_guardrails::guardrail_records::error::GuardrailSpanError;
use betterlite_guardrails::guardrail_records::record::{
    GuardrailInvocationRecord, GuardrailSpanSink,
};
use betterlite_openai::openai_base_config::Object as JsonMap;
use betterlite_policy::pipeline::json_value::JsonValue as PolicyJsonValue;
use betterlite_policy::pipeline::{
    PipelineAction, PipelineExecutionResult, PipelineMode, PipelineStepResult, StepOutcome,
};

use crate::guardrail_dispatch::tests::test_ports::keyed_store;
use crate::guardrails::callback_caps::errors::{GuardrailGateError, ProxyHookError};
use crate::guardrails::callback_caps::traits::{
    GuardrailCallback, GuardrailEvent, HookOverrides, ProxyCallback,
};
use crate::guardrails::hook_execution::execute::{
    BalanceError, GuardrailBalancer, GuardrailBases, HookAnswer, HookExecution, UnifiedCall,
    UnifiedHooks,
};
use crate::guardrails::pipeline_execution::{PipelineCall, PipelineExecution};
use crate::guardrails::pipeline_executor::executor::PipelineExecutor;
use crate::guardrails::unified_guardrail::apply_record::InvocationClock;
use crate::guardrails::unified_guardrail::recorder::MetadataGuardrailRecorder;

pub(crate) fn map(text: &str) -> JsonMap {
    serde_json::from_str(text).expect("the test data is JSON")
}

pub(crate) fn value(text: &str) -> JsonValue {
    serde_json::from_str(text).expect("the test value is JSON")
}

pub(crate) fn auth() -> UserAPIKeyAuth {
    UserAPIKeyAuth::construct(AuthInput::Dict(BTreeMap::new())).expect("an empty key builds")
}

pub(crate) fn step_result(
    guardrail_name: &str,
    outcome: StepOutcome,
    action_taken: PipelineAction,
) -> PipelineStepResult {
    PipelineStepResult {
        guardrail_name: guardrail_name.to_owned(),
        outcome,
        action_taken,
        modified_data: None,
        error_detail: None,
        duration_seconds: None,
    }
}

pub(crate) fn result(
    terminal_action: PipelineAction,
    step_results: Vec<PipelineStepResult>,
) -> PipelineExecutionResult {
    PipelineExecutionResult {
        terminal_action,
        step_results,
        modified_data: None,
        error_message: None,
        modify_response_message: None,
        original_exception: None,
    }
}

pub(crate) fn modified(text: &str) -> PolicyJsonValue {
    serde_json::from_str(text).expect("the modified data is JSON")
}

pub(crate) fn with_modified(
    mut result: PipelineExecutionResult,
    text: &str,
) -> PipelineExecutionResult {
    result.modified_data = Some(modified(text));
    result
}

pub(crate) fn with_original(
    mut result: PipelineExecutionResult,
    failure: GuardrailFailure,
) -> PipelineExecutionResult {
    result.original_exception = Some(Box::new(failure));
    result
}

pub(crate) fn with_message(
    mut result: PipelineExecutionResult,
    message: &str,
) -> PipelineExecutionResult {
    result.modify_response_message = Some(message.to_owned());
    result
}

struct NamedGuardrail {
    name: String,
}

impl GuardrailCallback for NamedGuardrail {
    fn guardrail_name(&self) -> Option<&str> {
        Some(&self.name)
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
        false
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

struct NamedCallback {
    class_name: String,
    guardrail: NamedGuardrail,
}

impl ProxyCallback for NamedCallback {
    fn overrides(&self) -> HookOverrides {
        HookOverrides::default()
    }

    fn class_name(&self) -> &str {
        &self.class_name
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
        Some(&self.guardrail)
    }
}

pub(crate) fn callback(name: &str) -> Arc<dyn ProxyCallback> {
    Arc::new(NamedCallback {
        class_name: format!("{name}Callback"),
        guardrail: NamedGuardrail {
            name: name.to_owned(),
        },
    })
}

struct NoUnifiedHooks;

#[async_trait]
impl UnifiedHooks for NoUnifiedHooks {
    async fn run(&self, _call: UnifiedCall<'_>) -> Result<HookAnswer, ProxyHookError> {
        Err(ProxyHookError::Other(
            "the result handler runs no unified hook".to_owned(),
        ))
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

// every callback's base carries the settings named after it, with event_hook pre_call
struct NamedBases;

impl GuardrailBases for NamedBases {
    fn base(&self, callback: &dyn ProxyCallback) -> Option<Arc<GuardrailBase>> {
        let name = callback.guardrail()?.guardrail_name();
        Some(Arc::new(GuardrailBase {
            settings: settings(name),
            mode: None,
        }))
    }
}

fn settings(guardrail_name: Option<&str>) -> GuardrailSettings {
    GuardrailSettings {
        guardrail_name: guardrail_name.map(str::to_owned),
        supported_event_hooks: None,
        event_hook: Some(LitellmParamsMode::One("pre_call".to_owned())),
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

pub(crate) fn hook_execution() -> HookExecution {
    HookExecution {
        unified: Arc::new(NoUnifiedHooks),
        balancer: Arc::new(NoBalancer),
        bases: Arc::new(NamedBases),
        recorder: Arc::new(MetadataGuardrailRecorder),
        metrics: None,
        sensitive_routing: None,
        sink: Arc::new(NoSpanSink),
        clock: Arc::new(EpochClock),
    }
}

pub(crate) fn pipeline_execution(executor: PipelineExecutor) -> PipelineExecution {
    PipelineExecution {
        executor: Arc::new(executor),
        hooks: Arc::new(hook_execution()),
        tool_calls: keyed_store(),
    }
}

// What one maybe_execute_pipelines call passes beyond the execution and its data
pub(crate) struct Run<'run> {
    pub mode: PipelineMode,
    pub response: Option<&'run JsonValue>,
    pub snapshot: Option<&'run JsonMap>,
}

pub(crate) async fn run(
    execution: &PipelineExecution,
    data: &mut JsonMap,
    call: &Run<'_>,
) -> Result<Option<JsonValue>, ProxyHookError> {
    Box::pin(run_with_callbacks(execution, data, call, &[])).await
}

pub(crate) async fn run_with_callbacks(
    execution: &PipelineExecution,
    data: &mut JsonMap,
    call: &Run<'_>,
    callbacks: &[Arc<dyn ProxyCallback>],
) -> Result<Option<JsonValue>, ProxyHookError> {
    let key = auth();
    execution
        .maybe_execute_pipelines(PipelineCall {
            data,
            key: &key,
            call_type: HookCallType::Known(CallType::Completion),
            event_hook: call.mode,
            raw_snapshot: call.snapshot,
            response: call.response,
            callbacks,
        })
        .await
}
