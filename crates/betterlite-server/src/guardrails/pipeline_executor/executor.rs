use std::error::Error as StdError;
use std::future::{Future, ready};
use std::sync::Arc;
use std::time::Instant;

use betterlite_auth::auth_identity::records::Principal;
use betterlite_config::sections::guardrail_identity::item::GuardrailValue;
use betterlite_core::guardrails::streaming_rewrite::shapes::{RequestData, StreamItem};
use betterlite_guardrails::guardrail_base::contract::GuardrailContract;
use betterlite_guardrails::guardrail_base::failure::GuardrailFailure;
use betterlite_guardrails::guardrail_base::inputs::GuardrailLogTarget;
use betterlite_guardrails::guardrail_deployment::markers::PreCallToken;
use betterlite_guardrails::guardrail_translation::{
    BaseTranslation, GuardrailToApply, TranslationCall,
};
use betterlite_policy::pipeline::{
    PipelineAction, PipelineExecutionResult, PipelineMode, PipelineStep, PipelineStepResult,
};
use rust_decimal::Decimal;

use super::data::{
    SharedInformation, action_for_outcome, allow_result, carry_guardrail_records, policy_object,
};
use super::error::PipelineExecError;
use super::hooks::{OwnGuardrailHooks, PipelineGuardrailLookup, PipelineUnifiedHooks};
use super::step::{StepAnswer, StepSetup, run_step};
use crate::guardrails::chat_guardrail_translation::rewrites::principal::user_key_dict;

// LiteLLM's nine execute_steps arguments in its order; user_api_key_dict is B732's authenticated principal
pub struct ExecuteSteps<'a, T> {
    pub steps: &'a [PipelineStep],
    pub mode: PipelineMode,
    pub data: &'a mut RequestData,
    pub user_api_key_dict: &'a Principal,
    pub call_type: &'a str,
    pub policy_name: &'a str,
    pub raw_request_snapshot: Option<&'a RequestData>,
    pub streaming_chunks: Option<&'a mut Vec<StreamItem>>,
    pub endpoint_translation: Option<&'a T>,
}

// The ports one executor holds: B3246's lookup, B3680's unified hooks, B8666's own hooks, B3666's token and B10182's recorder
pub struct PipelineExecutor {
    pub lookup: Arc<dyn PipelineGuardrailLookup>,
    pub unified: Arc<dyn PipelineUnifiedHooks>,
    pub own_hooks: Arc<dyn OwnGuardrailHooks>,
    pub pre_call_token: PreCallToken,
    pub record_applied: fn(&mut RequestData, &str),
}

// What a caller names as the translation type when it has none; a stream step fails before touching it
pub struct NoEndpointTranslation;

impl BaseTranslation for NoEndpointTranslation {
    type LogTarget = GuardrailLogTarget;
    type Failure = GuardrailFailure;

    fn process_input_messages<G>(
        &self,
        _data: &mut RequestData,
        _guardrail: &GuardrailToApply<G>,
        _logging_obj: Option<&mut GuardrailLogTarget>,
    ) -> impl Future<Output = Result<(), Self::Failure>> + Send
    where
        G: GuardrailContract + Send + Sync,
    {
        ready(Err(GuardrailFailure::Other(
            "no endpoint translation".to_owned(),
        )))
    }

    fn process_output_response<G>(
        &self,
        _response: GuardrailValue,
        _guardrail: &GuardrailToApply<G>,
        _call: TranslationCall<'_, GuardrailLogTarget>,
    ) -> impl Future<Output = Result<GuardrailValue, Self::Failure>> + Send
    where
        G: GuardrailContract + Send + Sync,
    {
        ready(Err(GuardrailFailure::Other(
            "no endpoint translation".to_owned(),
        )))
    }
}

// The loop's own state beside the nine arguments it was built from
struct ExecutorCall<'a, T> {
    steps: &'a [PipelineStep],
    mode: PipelineMode,
    policy_name: &'a str,
    setup: &'a StepSetup<'a, T>,
    working: &'a mut RequestData,
    shared: &'a mut SharedInformation,
    chunks: Option<&'a mut Vec<StreamItem>>,
}

impl PipelineExecutor {
    // LiteLLM's PipelineExecutor.execute_steps
    pub async fn execute_steps<T>(
        &self,
        request: ExecuteSteps<'_, T>,
    ) -> Result<PipelineExecutionResult, PipelineExecError>
    where
        T: BaseTranslation<LogTarget = GuardrailLogTarget, Failure = GuardrailFailure> + Sync,
    {
        let ExecuteSteps {
            steps,
            mode,
            data,
            user_api_key_dict,
            call_type,
            policy_name,
            raw_request_snapshot,
            streaming_chunks,
            endpoint_translation,
        } = request;
        let mut working = data.clone();
        let mut shared = SharedInformation::at_entry(&working);
        let api_key = user_key_dict(user_api_key_dict);
        let mode_name = match mode {
            PipelineMode::PreCall => "pre_call",
            PipelineMode::PostCall => "post_call",
        };
        let setup = StepSetup {
            mode: mode_name,
            principal: user_api_key_dict,
            user_api_key_dict: &api_key,
            call_type,
            raw_request_snapshot,
            endpoint_translation,
            lookup: self.lookup.as_ref(),
            unified: self.unified.as_ref(),
            own_hooks: self.own_hooks.as_ref(),
            pre_call_token: &self.pre_call_token,
            record_applied: self.record_applied,
        };
        let call = ExecutorCall {
            steps,
            mode,
            policy_name,
            setup: &setup,
            working: &mut working,
            shared: &mut shared,
            chunks: streaming_chunks,
        };
        run_steps(call, data).await
    }
}

async fn run_steps<T>(
    mut call: ExecutorCall<'_, T>,
    request: &mut RequestData,
) -> Result<PipelineExecutionResult, PipelineExecError>
where
    T: BaseTranslation<LogTarget = GuardrailLogTarget, Failure = GuardrailFailure> + Sync,
{
    let mut step_results: Vec<PipelineStepResult> = Vec::new();
    for (index, step) in call.steps.iter().enumerate() {
        let started = Instant::now();
        let answer = run_step(
            step,
            &mut *call.working,
            call.chunks.as_deref_mut(),
            call.setup,
        )
        .await?;
        let duration = rounded_duration(started.elapsed().as_secs_f64());
        let action = action_for_outcome(step, answer.outcome);
        step_results.push(step_result(step, &answer, action, duration));
        tracing::debug!(
            policy = call.policy_name,
            step = index,
            guardrail = %step.guardrail,
            outcome = ?answer.outcome,
            action = ?action,
            "pipeline step"
        );
        if let Some(modified) = &answer.modified_data
            && (step.pass_data || matches!(call.mode, PipelineMode::PostCall))
        {
            for (name, value) in modified {
                call.working.insert(name.clone(), value.clone());
            }
        }
        call.shared.sync(&mut *call.working, request);
        match action {
            PipelineAction::Allow => {
                return Ok(allow_result(step_results, &*call.working, request));
            }
            PipelineAction::Block => {
                return Ok(block_result(
                    step_results,
                    answer,
                    &mut *call.working,
                    request,
                ));
            }
            PipelineAction::ModifyResponse => {
                return Ok(modify_result(
                    step_results,
                    step,
                    answer,
                    &mut *call.working,
                    request,
                ));
            }
            PipelineAction::Next => {}
        }
    }
    Ok(allow_result(step_results, &*call.working, request))
}

// Python's round(duration, 4), over the exact binary value like round_one_decimal
pub(super) fn rounded_duration(seconds: f64) -> f64 {
    let Some(exact) = Decimal::from_f64_retain(seconds) else {
        return seconds;
    };
    exact.round_dp(4).as_f64()
}

fn step_result(
    step: &PipelineStep,
    answer: &StepAnswer,
    action: PipelineAction,
    duration_seconds: f64,
) -> PipelineStepResult {
    PipelineStepResult {
        guardrail_name: step.guardrail.clone(),
        outcome: answer.outcome,
        action_taken: action,
        modified_data: answer.modified_data.as_ref().map(policy_object),
        error_detail: answer.error_detail.clone(),
        duration_seconds: Some(duration_seconds),
    }
}

// LiteLLM's block branch: no message fallback, the exception kept
fn block_result(
    step_results: Vec<PipelineStepResult>,
    answer: StepAnswer,
    working: &mut RequestData,
    request: &mut RequestData,
) -> PipelineExecutionResult {
    carry_guardrail_records(working, request);
    let modified_data = (*working != *request).then(|| policy_object(working));
    PipelineExecutionResult {
        terminal_action: PipelineAction::Block,
        step_results,
        modified_data,
        error_message: answer.error_detail,
        modify_response_message: None,
        original_exception: answer
            .failure
            .map(|failure| -> Box<dyn StdError + Send + Sync> { Box::new(failure) }),
    }
}

// LiteLLM's modify_response branch: an empty message counts as unset, and no exception is kept
fn modify_result(
    step_results: Vec<PipelineStepResult>,
    step: &PipelineStep,
    answer: StepAnswer,
    working: &mut RequestData,
    request: &mut RequestData,
) -> PipelineExecutionResult {
    carry_guardrail_records(working, request);
    let modified_data = (*working != *request).then(|| policy_object(working));
    let message = step
        .modify_response_message
        .clone()
        .filter(|message| !message.is_empty())
        .or(answer.error_detail);
    PipelineExecutionResult {
        terminal_action: PipelineAction::ModifyResponse,
        step_results,
        modified_data,
        error_message: None,
        modify_response_message: message,
        original_exception: None,
    }
}
