use betterlite_core::guardrails::streaming_rewrite::shapes::{RequestData, StreamItem};
use betterlite_guardrails::guardrail_base::failure::GuardrailFailure;
use betterlite_guardrails::streaming_rewrite::step::{StreamingStep, run_streaming_step};
use betterlite_policy::pipeline::StepOutcome;

use super::{Arm, HookAnswer, PipelineTranslation, StepAnswer, StepCall, StepSetup};
use crate::guardrails::unified_stream::round::request_log_target;

// B10182's streaming step: the step's callback rewrites the frames it is given
pub(super) async fn stream_arm<T>(
    call: StepCall<'_>,
    payload: Option<&mut RequestData>,
    working: &mut RequestData,
    frames: &mut Vec<StreamItem>,
    setup: &StepSetup<'_, T>,
) -> Result<Arm, GuardrailFailure>
where
    T: PipelineTranslation,
{
    let Some(translation) = setup.endpoint_translation else {
        return Ok(Arm::Finished(missing_translation(call)));
    };
    let callback = super::arms::callback(call, setup.own_hooks);
    let mut logging = request_log_target(working);
    let hook_input = payload.unwrap_or(&mut *working);
    let step = StreamingStep {
        guardrail: &call.step.guardrail,
        streaming_chunks: frames,
        hook_input,
        user_api_key_dict: setup.user_api_key_dict,
        principal: setup.principal,
        tool_calls: setup.tool_calls,
        logging_obj: logging.as_mut(),
    };
    run_streaming_step(&callback, translation, step, setup.record_applied).await?;
    Ok(Arm::Hooked(HookAnswer::Unchanged))
}

fn missing_translation(call: StepCall<'_>) -> StepAnswer {
    StepAnswer {
        outcome: StepOutcome::Error,
        modified_data: None,
        error_detail: Some(format!(
            "Guardrail '{}' cannot run on a stream without an endpoint translation",
            call.step.guardrail
        )),
        failure: None,
    }
}
