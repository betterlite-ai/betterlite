use betterlite_core::guardrails::streaming_rewrite::shapes::{RequestData, StreamItem};
use betterlite_guardrails::guardrail_base::failure::GuardrailFailure;
use betterlite_guardrails::streaming_rewrite::callback::StepCallback as _;
use betterlite_policy::pipeline::StepOutcome;

use super::super::data::response_data;
use super::super::hooks::{OwnGuardrailHooks, OwnPostCall, StepGuardrail};
use super::{
    Arm, HookAnswer, PipelineTranslation, StepAnswer, StepCall, StepSetup, post_call, pre_call,
    stream,
};

// LiteLLM's mode switch: the two pre_call and post_call arms, plus the stream arm when chunks are set
pub(super) async fn dispatch<T>(
    call: StepCall<'_>,
    working: &mut RequestData,
    payload: Option<&mut RequestData>,
    chunks: Option<&mut Vec<StreamItem>>,
    setup: &StepSetup<'_, T>,
) -> Result<Arm, GuardrailFailure>
where
    T: PipelineTranslation,
{
    let unified = callback(call, setup.own_hooks).supports_unified_execution();
    match setup.mode {
        "pre_call" => {
            let unified_hook = unified && chunks.is_none();
            pre_call::run(call, payload, working, unified_hook, setup)
                .await
                .map(Arm::Hooked)
        }
        "post_call" => match chunks {
            Some(frames) => stream::stream_arm(call, payload, working, frames, setup).await,
            None if unified => {
                let shared = payload.is_none();
                post_call::unified_post(call, shared, working, setup)
                    .await
                    .map(Arm::Hooked)
            }
            None => post_call_arm(call, working, setup).await.map(Arm::Hooked),
        },
        other_mode => Ok(Arm::Finished(unsupported_mode(other_mode))),
    }
}

pub(super) fn callback<'call>(
    call: StepCall<'call>,
    own_hooks: &'call dyn OwnGuardrailHooks,
) -> StepGuardrail<'call> {
    StepGuardrail {
        handle: call.guardrail,
        own_hooks,
        name: &call.step.guardrail,
    }
}

async fn post_call_arm<T>(
    call: StepCall<'_>,
    working: &mut RequestData,
    setup: &StepSetup<'_, T>,
) -> Result<HookAnswer, GuardrailFailure>
where
    T: PipelineTranslation,
{
    let mut stored = response_data(working);
    let present = stored.is_some();
    let replacement = setup
        .own_hooks
        .post_call_success(OwnPostCall {
            guardrail_name: &call.step.guardrail,
            data: &mut *working,
            user_api_key_dict: setup.user_api_key_dict,
            response: &mut stored,
        })
        .await?;
    if present && let Some(value) = stored {
        working.insert("response".to_owned(), value);
    }
    Ok(match replacement {
        Some(value) => HookAnswer::Replacement(value),
        None => HookAnswer::Unchanged,
    })
}

fn unsupported_mode(mode: &str) -> StepAnswer {
    StepAnswer {
        outcome: StepOutcome::Error,
        modified_data: None,
        error_detail: Some(format!("Unsupported pipeline mode: {mode}")),
        failure: None,
    }
}
