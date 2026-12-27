use std::collections::BTreeMap;
use std::error::Error as StdError;

use betterlite_guardrails::guardrail_base::failure::{
    GuardrailFailure, ModifyResponseFailure, SensitiveDataRouteFailure,
};
use betterlite_openai::openai_base_config::Object as JsonMap;
use betterlite_oracle_helper_api::error::{HelperError, OrHelperError as _};
use betterlite_oracle_helper_api::helper::{Helper, HelperResult};
use betterlite_policy::pipeline::json_value::JsonValue as PolicyJsonValue;
use betterlite_policy::pipeline::{
    PipelineAction, PipelineExecutionResult, PipelineStepResult, StepOutcome,
};
use betterlite_server_guardrails::guardrails::callback_caps::errors::ProxyHookError;
use betterlite_server_guardrails::guardrails::pipeline_execution::result::{
    PipelineResultContext, handle_pipeline_result,
};
use serde::Deserialize;
use serde_json::{Value, json};

use self::wire::{detail_value, hook_execution};

mod wire;

pub(crate) struct Op;

impl Helper for Op {
    type Input = Input;

    fn run(input: &Self::Input) -> HelperResult {
        let hooks = hook_execution();
        let mut data = input.data.clone();
        let context = PipelineResultContext {
            hooks: &hooks,
            callbacks: &[],
        };
        let result = input.result.to_result();
        let raised = handle_pipeline_result(
            &context,
            &result,
            &mut data,
            &input.policy_name,
            input.original_response.as_ref(),
        );
        let answer = match raised {
            Ok(()) => json!({"data": Value::Object(data), "raised": Value::Null}),
            Err(error) => json!({"data": Value::Object(data), "raised": raised_document(&error)?}),
        };
        Ok(answer)
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Input {
    result: ResultDocument,
    data: JsonMap,
    policy_name: String,
    original_response: Option<Value>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ResultDocument {
    terminal_action: PipelineAction,
    step_results: Vec<StepDocument>,
    modified_data: Option<PolicyJsonValue>,
    modify_response_message: Option<String>,
    original_exception: Option<ExceptionDocument>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct StepDocument {
    guardrail_name: String,
    outcome: StepOutcome,
    action_taken: PipelineAction,
}

// The four LiteLLM exceptions a pipeline result can carry, as the case spells them
#[derive(Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
enum ExceptionDocument {
    Http {
        status: u16,
        detail: String,
    },
    GuardrailRaised {
        guardrail_name: Option<String>,
        message: String,
        status: u16,
    },
    ModifyResponse {
        message: String,
        model: String,
    },
    SensitiveRoute {
        route_to_model: String,
        session_id: String,
    },
}

impl ResultDocument {
    fn to_result(&self) -> PipelineExecutionResult {
        PipelineExecutionResult {
            terminal_action: self.terminal_action,
            step_results: self
                .step_results
                .iter()
                .map(StepDocument::to_result)
                .collect(),
            modified_data: self.modified_data.clone(),
            error_message: None,
            modify_response_message: self.modify_response_message.clone(),
            original_exception: self.original_exception.as_ref().map(
                |document| -> Box<dyn StdError + Send + Sync> { Box::new(document.to_failure()) },
            ),
        }
    }
}

impl StepDocument {
    fn to_result(&self) -> PipelineStepResult {
        PipelineStepResult {
            guardrail_name: self.guardrail_name.clone(),
            outcome: self.outcome,
            action_taken: self.action_taken,
            modified_data: None,
            error_detail: None,
            duration_seconds: None,
        }
    }
}

impl ExceptionDocument {
    fn to_failure(&self) -> GuardrailFailure {
        match self {
            Self::Http { status, detail } => GuardrailFailure::Http {
                status: *status,
                detail: detail.clone(),
            },
            Self::GuardrailRaised {
                guardrail_name,
                message,
                status,
            } => GuardrailFailure::GuardrailRaised {
                guardrail_name: guardrail_name.clone(),
                message: message.clone(),
                wrap_default_message: false,
                status_code: *status,
                blocked_content: false,
            },
            Self::ModifyResponse { message, model } => {
                GuardrailFailure::ModifyResponse(Box::new(ModifyResponseFailure {
                    message: message.clone(),
                    model: model.clone(),
                    request_data: BTreeMap::new(),
                    guardrail_name: None,
                    detection_info: BTreeMap::new(),
                    original_response: None,
                }))
            }
            Self::SensitiveRoute {
                route_to_model,
                session_id,
            } => GuardrailFailure::SensitiveDataRoute(Box::new(SensitiveDataRouteFailure {
                route_to_model: route_to_model.clone(),
                session_id: session_id.clone(),
                guardrail_name: None,
                detection_info: BTreeMap::new(),
                message: None,
                sticky_session_routing: true,
            })),
        }
    }
}

// The raised ProxyHookError as LiteLLM's exception answer; an Http detail that is an object stays one
fn raised_document(error: &ProxyHookError) -> Result<Value, Box<HelperError>> {
    match error {
        ProxyHookError::Http { status, detail } => Ok(json!({
            "type": "http",
            "status_code": status,
            "detail": detail_value(detail),
        })),
        ProxyHookError::GuardrailRaised {
            message, status, ..
        } => Ok(json!({
            "type": "guardrail_raised",
            "message": message,
            "status_code": status,
        })),
        ProxyHookError::ModifyResponse(details) => Ok(json!({
            "type": "modify_response",
            "message": details.message,
            "model": details.model,
            "guardrail_name": details.guardrail_name,
            "original_response": details.original_response,
        })),
        ProxyHookError::Proxy(_)
        | ProxyHookError::SensitiveDataRoute(_)
        | ProxyHookError::RejectedRequest { .. }
        | ProxyHookError::Provider { .. }
        | ProxyHookError::Other(_) => {
            let unmapped: Result<Value, String> = Err(format!(
                "the pipeline result handler raised no LiteLLM exception: {error}"
            ));
            unmapped.or_value_error()
        }
    }
}
