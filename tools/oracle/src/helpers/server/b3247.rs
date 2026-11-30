use betterlite_config::sections::guardrail_identity::item::GuardrailValue;
use betterlite_core::guardrails::streaming_rewrite::shapes::RequestData;
use betterlite_oracle_helper_api::error::OrHelperError as _;
use betterlite_oracle_helper_api::helper::{Helper, HelperResult};
use betterlite_policy::pipeline::{PipelineMode, PipelineStep, StepOutcome};
use betterlite_server_guardrails::guardrails::pipeline_executor::data::{
    action_for_outcome, append_guardrail_information, carry_guardrail_records,
    extract_error_message, policy_object, restore_request_guardrails,
};
use serde::Deserialize;
use serde_json::Value;

use self::scripting::{FailureScript, GuardrailDocument};
use self::wire::run_execute_steps;

mod scripting;
mod wire;

pub(crate) struct Op;

impl Helper for Op {
    type Input = Input;

    fn run(input: &Self::Input) -> HelperResult {
        match input {
            Input::RestoreRequestGuardrails { working, request } => {
                serde_json::to_value(policy_object(&restore_request_guardrails(working, request)))
                    .or_value_error()
            }
            Input::ActionForOutcome { step, outcome } => {
                let action = action_for_outcome(step, *outcome);
                serde_json::to_value(action).or_value_error()
            }
            Input::ExtractErrorMessage { failure } => {
                Ok(Value::String(extract_error_message(&failure.failure())))
            }
            Input::AppendGuardrailInformation { data, entries } => {
                let mut appended = data.clone();
                append_guardrail_information(&mut appended, entries);
                serde_json::to_value(policy_object(&appended)).or_value_error()
            }
            Input::CarryGuardrailInformation { working, request } => {
                let mut carried = request.clone();
                carry_guardrail_records(working, &mut carried);
                serde_json::to_value(policy_object(&carried)).or_value_error()
            }
            Input::ExecuteSteps {
                mode,
                steps,
                data,
                guardrails,
            } => run_execute_steps(*mode, steps, data, guardrails),
        }
    }
}

#[derive(Deserialize)]
#[serde(tag = "function", rename_all = "snake_case")]
pub(crate) enum Input {
    RestoreRequestGuardrails {
        working: RequestData,
        request: RequestData,
    },
    ActionForOutcome {
        step: PipelineStep,
        outcome: StepOutcome,
    },
    ExtractErrorMessage {
        failure: FailureScript,
    },
    AppendGuardrailInformation {
        data: RequestData,
        entries: Vec<GuardrailValue>,
    },
    CarryGuardrailInformation {
        working: RequestData,
        request: RequestData,
    },
    ExecuteSteps {
        mode: PipelineMode,
        steps: Vec<PipelineStep>,
        data: RequestData,
        guardrails: Vec<GuardrailDocument>,
    },
}
