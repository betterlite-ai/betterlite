use std::error::Error as StdError;
use std::sync::Arc;
use std::time::Instant;

use betterlite_auth::auth_identity::records::Principal;
use betterlite_context::local_ttl_cache::dual::DualLocalCache;
use betterlite_core::guardrails::streaming_rewrite::shapes::{RequestData, StreamItem};
use betterlite_guardrails::guardrail_deployment::markers::PreCallToken;
use betterlite_policy::pipeline::json_value::JsonValue;
use betterlite_policy::pipeline::{
    PipelineAction, PipelineExecutionResult, PipelineMode, PipelineStep, PipelineStepResult,
};
use rust_decimal::Decimal;

use super::data::{
    SharedInformation, action_for_outcome, allow_result, carry_guardrail_records, policy_object,
};
use super::error::PipelineExecError;
use super::hooks::{OwnGuardrailHooks, PipelineGuardrailLookup, PipelineUnifiedHooks};
use super::step::{PipelineTranslation, StepAnswer, StepSetup, run_step};
use crate::guardrails::chat_guardrail_translation::rewrites::principal::user_key_dict;

pub mod translation;

// LiteLLM's nine execute_steps arguments in its order; user_api_key_dict is B732's authenticated principal
pub struct ExecuteSteps<'request, T> {
    pub steps: &'request [PipelineStep],
    pub mode: PipelineMode,
    pub data: &'request mut RequestData,
    pub user_api_key_dict: &'request Principal,
    // the caller's view of the tool-call store, resolved from the same authenticated key
    pub tool_calls: &'request Arc<DualLocalCache>,
    pub call_type: &'request str,
    pub policy_name: &'request str,
    pub raw_request_snapshot: Option<&'request RequestData>,
    pub streaming_chunks: Option<&'request mut Vec<StreamItem>>,
    pub endpoint_translation: Option<&'request T>,
}

// The ports one executor holds: B3246's lookup, B3680's unified hooks, B8666's own hooks, B3666's token and B10182's recorder
pub struct PipelineExecutor {
    pub lookup: Arc<dyn PipelineGuardrailLookup>,
    pub unified: Arc<dyn PipelineUnifiedHooks>,
    pub own_hooks: Arc<dyn OwnGuardrailHooks>,
    pub pre_call_token: PreCallToken,
    pub record_applied: fn(&mut RequestData, &str),
}

// The loop's own state beside the nine arguments it was built from
struct ExecutorCall<'call, T> {
    steps: &'call [PipelineStep],
    mode: PipelineMode,
    policy_name: &'call str,
    setup: &'call StepSetup<'call, T>,
    working: &'call mut RequestData,
    shared: &'call mut SharedInformation,
    chunks: Option<&'call mut Vec<StreamItem>>,
}

// What the step's action ends the pipeline with
enum Verdict<'step> {
    Allow,
    Block(StepAnswer),
    Modify(&'step PipelineStep, StepAnswer),
}

impl PipelineExecutor {
    // LiteLLM's PipelineExecutor.execute_steps
    pub async fn execute_steps<T>(
        &self,
        request: ExecuteSteps<'_, T>,
    ) -> Result<PipelineExecutionResult, PipelineExecError>
    where
        T: PipelineTranslation,
    {
        let mut working = request.data.clone();
        let mut shared = SharedInformation::at_entry(&working);
        let api_key = user_key_dict(request.user_api_key_dict);
        let setup = StepSetup {
            mode: mode_name(request.mode),
            principal: request.user_api_key_dict,
            tool_calls: request.tool_calls,
            user_api_key_dict: &api_key,
            call_type: request.call_type,
            raw_request_snapshot: request.raw_request_snapshot,
            endpoint_translation: request.endpoint_translation,
            lookup: self.lookup.as_ref(),
            unified: self.unified.as_ref(),
            own_hooks: self.own_hooks.as_ref(),
            pre_call_token: &self.pre_call_token,
            record_applied: self.record_applied,
        };
        let call = ExecutorCall {
            steps: request.steps,
            mode: request.mode,
            policy_name: request.policy_name,
            setup: &setup,
            working: &mut working,
            shared: &mut shared,
            chunks: request.streaming_chunks,
        };
        run_steps(call, request.data).await
    }
}

const fn mode_name(mode: PipelineMode) -> &'static str {
    match mode {
        PipelineMode::PreCall => "pre_call",
        PipelineMode::PostCall => "post_call",
    }
}

async fn run_steps<T>(
    mut call: ExecutorCall<'_, T>,
    request: &mut RequestData,
) -> Result<PipelineExecutionResult, PipelineExecError>
where
    T: PipelineTranslation,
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
            policy = call.policy_name, step = index, guardrail = %step.guardrail,
            outcome = ?answer.outcome, action = ?action, "pipeline step"
        );
        merge_step(call.mode, step, &answer, &mut *call.working);
        call.shared.sync(&mut *call.working, request);
        let verdict = verdict_for(action, step, answer);
        if let Some(end) = verdict {
            return Ok(finish(end, step_results, &*call.working, request));
        }
    }
    Ok(allow_result(step_results, &*call.working, request))
}

fn verdict_for(
    action: PipelineAction,
    step: &PipelineStep,
    answer: StepAnswer,
) -> Option<Verdict<'_>> {
    match action {
        PipelineAction::Allow => Some(Verdict::Allow),
        PipelineAction::Block => Some(Verdict::Block(answer)),
        PipelineAction::ModifyResponse => Some(Verdict::Modify(step, answer)),
        PipelineAction::Next => None,
    }
}

// pass_data steps forward their data, and every post_call step chains what its hook returned
fn merge_step(
    mode: PipelineMode,
    step: &PipelineStep,
    answer: &StepAnswer,
    working: &mut RequestData,
) {
    if let Some(modified) = &answer.modified_data
        && (step.pass_data || matches!(mode, PipelineMode::PostCall))
    {
        for (name, value) in modified {
            working.insert(name.clone(), value.clone());
        }
    }
}

fn finish(
    verdict: Verdict<'_>,
    step_results: Vec<PipelineStepResult>,
    working: &RequestData,
    request: &mut RequestData,
) -> PipelineExecutionResult {
    match verdict {
        Verdict::Allow => allow_result(step_results, working, request),
        Verdict::Block(answer) => {
            let modified_data = carry_and_modify(working, request);
            PipelineExecutionResult {
                error_message: answer.error_detail,
                original_exception: answer
                    .failure
                    .map(|failure| -> Box<dyn StdError + Send + Sync> { Box::new(failure) }),
                terminal_action: PipelineAction::Block,
                step_results,
                modified_data,
                modify_response_message: None,
            }
        }
        Verdict::Modify(step, answer) => {
            let message = step
                .modify_response_message
                .clone()
                .filter(|message| !message.is_empty())
                .or(answer.error_detail);
            let modified_data = carry_and_modify(working, request);
            PipelineExecutionResult {
                terminal_action: PipelineAction::ModifyResponse,
                modify_response_message: message,
                modified_data,
                step_results,
                error_message: None,
                original_exception: None,
            }
        }
    }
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

fn carry_and_modify(working: &RequestData, request: &mut RequestData) -> Option<JsonValue> {
    carry_guardrail_records(working, request);
    (*working != *request).then(|| policy_object(working))
}
