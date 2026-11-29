use betterlite_core::guardrails::streaming_rewrite::shapes::RequestData;
use betterlite_guardrails::guardrail_base::failure::GuardrailFailure;
use betterlite_guardrails::guardrail_deployment::hook_target::PreCallOutcome;
use betterlite_guardrails::guardrail_deployment::markers::PreCallMarkers as _;

use super::super::hooks::{OwnGuardrailHooks, OwnPreCall, PipelineGuardrail};
use super::{HookAnswer, PipelineTranslation, StepCall, StepSetup, unified};

// LiteLLM's pre_call arm: the unified hook when the guardrail has one, its own hook otherwise
pub(super) async fn run<T: PipelineTranslation>(
    call: StepCall<'_>,
    payload: Option<&mut RequestData>,
    working: &mut RequestData,
    unified_hook: bool,
    setup: &StepSetup<'_, T>,
) -> Result<HookAnswer, GuardrailFailure> {
    let data = match payload {
        Some(fields) => fields,
        None => &mut *working,
    };
    let outcome = if unified_hook {
        unified::unified_pre(call, data, setup).await?
    } else {
        let hook = OwnPreCall {
            guardrail_name: &call.step.guardrail,
            data,
            user_api_key_dict: setup.user_api_key_dict,
            call_type: setup.call_type,
        };
        setup.own_hooks.pre_call(hook).await?
    };
    let base = call.guardrail.guardrail_base();
    base.mark_pre_call_hook_ran(setup.pre_call_token, working);
    match outcome {
        PreCallOutcome::Data(mut returned) => {
            base.mark_pre_call_hook_ran(setup.pre_call_token, &mut returned);
            Ok(HookAnswer::Data(returned))
        }
        PreCallOutcome::Unchanged | PreCallOutcome::Text(_) => Ok(HookAnswer::Unchanged),
        PreCallOutcome::Failure(failure) => Err(*failure),
    }
}
