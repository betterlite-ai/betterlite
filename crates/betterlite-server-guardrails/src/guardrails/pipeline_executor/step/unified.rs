use std::sync::Arc;

use betterlite_config::sections::guardrail_identity::item::GuardrailValue;
use betterlite_core::guardrails::streaming_rewrite::shapes::RequestData;
use betterlite_core::routes::CallType;
use betterlite_core::routes::hook_call_type::HookCallType;
use betterlite_guardrails::guardrail_base::failure::GuardrailFailure;
use betterlite_guardrails::guardrail_base::inputs::GuardrailLogTarget;
use betterlite_guardrails::guardrail_deployment::hook_target::PreCallOutcome;
use serde::Deserialize as _;
use serde::de::value::{Error as ValueError, StrDeserializer};

use super::super::hooks::StepGuardrail;
use super::{PipelineTranslation, StepCall, StepSetup};
use crate::guardrails::unified_guardrail::hooks::{GuardrailToRun, HookRequest, InputCall};
use crate::guardrails::unified_stream::round::request_log_target;

// LiteLLM's guardrail_to_apply: the step's callback with its own base and the caller's skip flags
pub(super) fn to_run(callback: StepGuardrail<'_>) -> GuardrailToRun<StepGuardrail<'_>> {
    let skip_flags = callback.handle.skip_flags();
    GuardrailToRun {
        base: Arc::clone(callback.handle.guardrail_base()),
        guardrail: Arc::new(callback),
        skip_flags,
    }
}

// LiteLLM hands the hooks the request data, the caller and the logging object it found there
pub(super) fn hook_request<'call, 'setup, T>(
    data: &'call mut RequestData,
    setup: &'setup StepSetup<'setup, T>,
    logging_obj: Option<&'call mut GuardrailLogTarget>,
    logging_call_type: Option<CallType>,
) -> HookRequest<'call>
where
    'setup: 'call,
{
    HookRequest {
        data,
        user_api_key_dict: setup.user_api_key_dict,
        principal: setup.principal,
        tool_calls: Arc::clone(setup.tool_calls),
        logging_obj,
        logging_call_type,
    }
}

// LiteLLM's UnifiedLLMGuardrails.async_pre_call_hook, with the guardrail as a typed argument
pub(super) async fn unified_pre<T>(
    call: StepCall<'_>,
    data: &mut RequestData,
    setup: &StepSetup<'_, T>,
) -> Result<PreCallOutcome, GuardrailFailure>
where
    T: PipelineTranslation,
{
    let Some(call_type) = call_type_named(setup.call_type) else {
        return Ok(PreCallOutcome::Data(data.clone()));
    };
    let run = to_run(super::arms::callback(call, setup.own_hooks));
    let logged = logging_call_type(data);
    let mut logging = request_log_target(data);
    let request = hook_request(data, setup, logging.as_mut(), logged);
    let input = InputCall {
        guardrail: Some(&run),
        request,
        call_type: HookCallType::Known(call_type),
    };
    setup.unified.run_pre_call(input).await?;
    Ok(PreCallOutcome::Data(data.clone()))
}

// the same parse serves the mode's call type and the logging object's
fn call_type_named(name: &str) -> Option<CallType> {
    let deserializer = StrDeserializer::<ValueError>::new(name);
    if let Ok(call_type) = CallType::deserialize(deserializer) {
        return Some(call_type);
    }
    None
}

// LiteLLM's litellm_logging_obj.call_type, which only the post-call fallback reads
#[must_use]
pub fn logging_call_type(data: &RequestData) -> Option<CallType> {
    let GuardrailValue::Object(logging) = data.get("litellm_logging_obj")? else {
        return None;
    };
    let GuardrailValue::Text(name) = logging.get("call_type")? else {
        return None;
    };
    call_type_named(name)
}
