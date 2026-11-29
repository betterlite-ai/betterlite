use betterlite_config::sections::guardrail_identity::item::GuardrailValue;
use betterlite_core::guardrails::streaming_rewrite::shapes::RequestData;
use betterlite_guardrails::guardrail_base::failure::GuardrailFailure;
use betterlite_guardrails::unified_dispatch::registry::ResponseKind;

use super::super::data::response_data;
use super::super::hooks::PipelineUnifiedHooks;
use super::unified::{hook_request, logging_call_type, to_run};
use super::{HookAnswer, PipelineTranslation, StepCall, StepSetup};
use crate::guardrails::unified_guardrail::hooks::CallResponse;
use crate::guardrails::unified_stream::round::request_log_target;

// LiteLLM's UnifiedLLMGuardrails.async_post_call_success_hook; a raw-snapshot step hands it no guardrail
pub(super) async fn unified_post<T: PipelineTranslation>(
    call: StepCall<'_>,
    shared: bool,
    working: &mut RequestData,
    setup: &StepSetup<'_, T>,
) -> Result<HookAnswer, GuardrailFailure> {
    let run = if shared {
        Some(to_run(super::arms::callback(call, setup.own_hooks)))
    } else {
        None
    };
    let body = response_data(working).unwrap_or(GuardrailValue::Null);
    let response = CallResponse {
        body,
        kind: ResponseKind::Other,
    };
    let fallback_call_type = logging_call_type(working);
    let mut target = request_log_target(working);
    let hook = hook_request(working, setup, target.as_mut(), fallback_call_type);
    let checked = setup
        .unified
        .post_call_success(run.as_ref(), hook, response)
        .await?;
    Ok(match checked {
        Some(GuardrailValue::Null) | None => HookAnswer::Unchanged,
        Some(value) => HookAnswer::Replacement(value),
    })
}
