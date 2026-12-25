use std::sync::Arc;

use betterlite_auth::auth_identity::records::Principal;
use betterlite_config::sections::guardrail_identity::item::GuardrailValue;
use betterlite_context::local_ttl_cache::dual::DualLocalCache;
use betterlite_core::guardrails::streaming_rewrite::shapes::{RequestData, StreamItem};
use betterlite_core::guardrails::streaming_rewrite::traits::UserApiKey;
use betterlite_guardrails::guardrail_base::failure::GuardrailFailure;
use betterlite_guardrails::guardrail_base::inputs::GuardrailLogTarget;
use betterlite_guardrails::guardrail_deployment::markers::PreCallToken;
use betterlite_guardrails::guardrail_translation::BaseTranslation;
use betterlite_policy::pipeline::{PipelineStep, StepOutcome};

use super::data::{
    append_guardrail_information, extract_error_message, recorded_guardrail_information,
    set_step_guardrails,
};
use super::error::PipelineExecError;
use super::hooks::{
    OwnGuardrailHooks, PipelineGuardrail, PipelineGuardrailLookup, PipelineUnifiedHooks,
};

mod arms;
mod post_call;
mod pre_call;
mod stream;
pub mod unified;

// Every step function takes the same translation, so one bound names it
pub trait PipelineTranslation:
    BaseTranslation<LogTarget = GuardrailLogTarget, Failure = GuardrailFailure> + Sync
{
}

impl<T> PipelineTranslation for T where
    T: BaseTranslation<LogTarget = GuardrailLogTarget, Failure = GuardrailFailure> + Sync
{
}

// Everything one execute_steps call gives every step it runs; the mode stays text because LiteLLM's is
pub struct StepSetup<'setup, T> {
    pub mode: &'setup str,
    pub principal: &'setup Principal,
    pub tool_calls: &'setup Arc<DualLocalCache>,
    pub user_api_key_dict: &'setup UserApiKey,
    pub call_type: &'setup str,
    pub raw_request_snapshot: Option<&'setup RequestData>,
    pub endpoint_translation: Option<&'setup T>,
    pub lookup: &'setup dyn PipelineGuardrailLookup,
    pub unified: &'setup dyn PipelineUnifiedHooks,
    pub own_hooks: &'setup dyn OwnGuardrailHooks,
    pub pre_call_token: &'setup PreCallToken,
    pub record_applied: fn(&mut RequestData, &str),
}

// What one hook answered, in the shape the step result classifies
pub enum HookAnswer {
    Unchanged,
    Data(RequestData),
    Replacement(GuardrailValue),
}

// LiteLLM's four-tuple from _run_step: the outcome, the data the step returns, the detail and the exception
pub struct StepAnswer {
    pub outcome: StepOutcome,
    pub modified_data: Option<RequestData>,
    pub error_detail: Option<String>,
    pub failure: Option<GuardrailFailure>,
}

// whether the mode switch ran a hook or answered on its own, as the missing translation does
pub enum Arm {
    Hooked(HookAnswer),
    Finished(StepAnswer),
}

#[derive(Clone, Copy)]
pub struct StepCall<'step> {
    pub step: &'step PipelineStep,
    pub guardrail: &'step dyn PipelineGuardrail,
}

// LiteLLM's _run_step over the data it may rewrite
pub async fn run_step<T>(
    step: &PipelineStep,
    working: &mut RequestData,
    chunks: Option<&mut Vec<StreamItem>>,
    setup: &StepSetup<'_, T>,
) -> Result<StepAnswer, PipelineExecError>
where
    T: PipelineTranslation,
{
    let Some(guardrail) = setup.lookup.find(&step.guardrail) else {
        tracing::warn!(
            "Pipeline: guardrail '{}' not found in callbacks",
            step.guardrail
        );
        return Ok(missing_guardrail(step));
    };
    let call = StepCall {
        step,
        guardrail: guardrail.as_ref(),
    };
    let mut payload = prepare_hook_input(working, call, setup.raw_request_snapshot)?;
    let counted: &RequestData = payload.as_ref().unwrap_or(working);
    let before = recorded_guardrail_information(counted).len();
    let answer = match arms::dispatch(call, working, payload.as_mut(), chunks, setup).await {
        Ok(Arm::Hooked(hooked)) => classify(hooked, call.guardrail.scan_raw_request()),
        Ok(Arm::Finished(answer)) => answer,
        Err(failure) => classify_failure(failure, &call.step.guardrail),
    };
    if let Some(adjusted) = payload {
        let gained = recorded_guardrail_information(&adjusted)
            .get(before..)
            .unwrap_or(&[]);
        append_guardrail_information(working, gained);
    }
    Ok(answer)
}

fn missing_guardrail(step: &PipelineStep) -> StepAnswer {
    StepAnswer {
        outcome: StepOutcome::Error,
        modified_data: None,
        error_detail: Some(format!("Guardrail '{}' not found", step.guardrail)),
        failure: None,
    }
}

// LiteLLM's _prepare_hook_input: the override always lands on the working data, the raw copy only when chosen
fn prepare_hook_input(
    working: &mut RequestData,
    call: StepCall<'_>,
    raw_request_snapshot: Option<&RequestData>,
) -> Result<Option<RequestData>, PipelineExecError> {
    set_step_guardrails(working, &call.step.guardrail)?;
    if !call.guardrail.scan_raw_request() {
        return Ok(None);
    }
    let Some(snapshot) = raw_request_snapshot else {
        return Ok(None);
    };
    let mut payload = snapshot.clone();
    set_step_guardrails(&mut payload, &call.step.guardrail)?;
    Ok(Some(payload))
}

// A normal return passes with whatever the step hands on; a scan_raw_request step hands nothing on
fn classify(hooked: HookAnswer, scans_raw: bool) -> StepAnswer {
    let modified_data = if scans_raw {
        None
    } else {
        match hooked {
            HookAnswer::Unchanged => None,
            HookAnswer::Data(data) => Some(data),
            HookAnswer::Replacement(value) => {
                Some(RequestData::from([("response".to_owned(), value)]))
            }
        }
    };
    StepAnswer {
        outcome: StepOutcome::Pass,
        modified_data,
        error_detail: None,
        failure: None,
    }
}

// B5471 separates a guardrail's block from its own trouble; the exception is kept either way
fn classify_failure(failure: GuardrailFailure, guardrail_name: &str) -> StepAnswer {
    let (outcome, detail) = if failure.is_intervention() {
        (StepOutcome::Fail, extract_error_message(&failure))
    } else {
        unexpected_text(&failure, guardrail_name)
    };
    StepAnswer {
        outcome,
        modified_data: None,
        error_detail: Some(detail),
        failure: Some(failure),
    }
}

// str(HTTPException) keeps the status even on an empty detail; every other failure is its own text
fn unexpected_text(failure: &GuardrailFailure, guardrail_name: &str) -> (StepOutcome, String) {
    let detail = match failure {
        GuardrailFailure::Http { status, .. } | GuardrailFailure::HttpObject { status, .. } => {
            format!("{status}: {failure}")
        }
        GuardrailFailure::ModifyResponse(_)
        | GuardrailFailure::GuardrailRaised { .. }
        | GuardrailFailure::BlockedPii { .. }
        | GuardrailFailure::SensitiveDataRoute(_)
        | GuardrailFailure::Undeliverable(_)
        | GuardrailFailure::Other(_) => failure.to_string(),
    };
    tracing::error!("Pipeline: unexpected error from guardrail '{guardrail_name}': {detail}");
    (StepOutcome::Error, detail)
}
