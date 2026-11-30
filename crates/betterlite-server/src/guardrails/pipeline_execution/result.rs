use std::collections::BTreeMap;
use std::error::Error as StdError;
use std::sync::Arc;

use betterlite_config::sections::guardrail_identity::item::GuardrailValue;
use betterlite_config::sections::settings::JsonValue;
use betterlite_guardrails::guardrail_base::failure::{
    GuardrailFailure, ModifyResponseFailure, SensitiveDataRouteFailure,
};
use betterlite_openai::openai_base_config::Object as JsonMap;
use betterlite_policy::pipeline::{
    PipelineAction, PipelineExecutionResult, PipelineStepResult, StepOutcome,
};

use crate::guardrails::callback_caps::errors::{
    ModifiedResponseError, ProxyHookError, SensitiveRouteError, changes_request_flow,
};
use crate::guardrails::callback_caps::traits::{GuardrailCallback, ProxyCallback};
use crate::guardrails::hook_execution::bridge::{enrich_error, record_raising_guardrail};
use crate::guardrails::hook_execution::execute::HookExecution;
use crate::guardrails::pipeline_slots::slots::merge_pipeline_metadata_writes;

// The two B8392 parts this handler reads, bundled so its signature stays inside the argument limit
pub struct PipelineResultContext<'run> {
    pub hooks: &'run HookExecution,
    pub callbacks: &'run [Arc<dyn ProxyCallback>],
}

// LiteLLM's ProxyLogging._handle_pipeline_result
pub fn handle_pipeline_result(
    context: PipelineResultContext<'_>,
    result: PipelineExecutionResult,
    data: &mut JsonMap,
    policy_name: &str,
    original_response: Option<&JsonValue>,
) -> Result<(), ProxyHookError> {
    let modified = modified_object(&result)?;
    if let Some(modified) = modified {
        if original_response.is_none() && result.terminal_action == PipelineAction::Allow {
            data.extend(modified);
        } else {
            merge_pipeline_metadata_writes(data, &modified);
        }
    }
    match result.terminal_action {
        PipelineAction::Allow | PipelineAction::Next => Ok(()),
        PipelineAction::Block => Err(block_failure(&context, &result, data, policy_name)),
        PipelineAction::ModifyResponse => Err(modify_response_failure(
            &result,
            data,
            policy_name,
            original_response,
        )),
    }
}

// LiteLLM's block arm: the last step's callback records, an original failure re-raises, else the 400 body
fn block_failure(
    context: &PipelineResultContext<'_>,
    result: &PipelineExecutionResult,
    data: &mut JsonMap,
    policy_name: &str,
) -> ProxyHookError {
    let blocking = result.step_results.last();
    let callback = blocking.and_then(|step| find_callback(context.callbacks, &step.guardrail_name));
    let original = result.original_exception.as_deref().map(mapped_failure);
    let Some(mut error) = original.filter(|error| !changes_request_flow(error)) else {
        let raised = pipeline_block_error(policy_name, &result.step_results);
        if let Some(callback) = callback {
            record_raising_guardrail(context.hooks, data, callback.as_ref(), &raised);
        }
        return raised;
    };
    if let Some(callback) = callback {
        record_raising_guardrail(context.hooks, data, callback.as_ref(), &error);
        enrich_error(context.hooks, &mut error, callback.as_ref());
    }
    error
}

// LiteLLM's find_guardrail_callback: the first callback whose guardrail carries the blocking name
fn find_callback<'callbacks>(
    callbacks: &'callbacks [Arc<dyn ProxyCallback>],
    guardrail_name: &str,
) -> Option<&'callbacks Arc<dyn ProxyCallback>> {
    callbacks
        .iter()
        .find(|callback| match callback.guardrail() {
            Some(guardrail) => guardrail.guardrail_name() == Some(guardrail_name),
            None => false,
        })
}

// LiteLLM's error_detail for a block no original exception re-raises
fn pipeline_block_error(policy_name: &str, step_results: &[PipelineStepResult]) -> ProxyHookError {
    let steps: Vec<JsonValue> = step_results.iter().map(step_context).collect();
    let mut context = JsonMap::new();
    context.insert(
        "policy".to_owned(),
        JsonValue::String(policy_name.to_owned()),
    );
    context.insert("step_results".to_owned(), JsonValue::Array(steps));
    let message = format!("Content blocked by guardrail pipeline '{policy_name}'");
    let mut error = JsonMap::new();
    error.insert("message".to_owned(), JsonValue::String(message));
    error.insert(
        "type".to_owned(),
        JsonValue::String("guardrail_pipeline_error".to_owned()),
    );
    error.insert("pipeline_context".to_owned(), JsonValue::Object(context));
    let mut body = JsonMap::new();
    body.insert("error".to_owned(), JsonValue::Object(error));
    ProxyHookError::Http {
        status: 400,
        detail: JsonValue::Object(body).to_string(),
    }
}

fn step_context(step: &PipelineStepResult) -> JsonValue {
    let mut fields = JsonMap::new();
    fields.insert(
        "guardrail".to_owned(),
        JsonValue::String(step.guardrail_name.clone()),
    );
    fields.insert(
        "outcome".to_owned(),
        JsonValue::String(outcome_name(step.outcome).to_owned()),
    );
    fields.insert(
        "action".to_owned(),
        JsonValue::String(action_name(step.action_taken).to_owned()),
    );
    JsonValue::Object(fields)
}

const fn outcome_name(outcome: StepOutcome) -> &'static str {
    match outcome {
        StepOutcome::Pass => "pass",
        StepOutcome::Fail => "fail",
        StepOutcome::Error => "error",
    }
}

const fn action_name(action: PipelineAction) -> &'static str {
    match action {
        PipelineAction::Allow => "allow",
        PipelineAction::Block => "block",
        PipelineAction::Next => "next",
        PipelineAction::ModifyResponse => "modify_response",
    }
}

// LiteLLM's ModifyResponseException for the pipeline itself, named pipeline:<policy>
fn modify_response_failure(
    result: &PipelineExecutionResult,
    data: &JsonMap,
    policy_name: &str,
    original_response: Option<&JsonValue>,
) -> ProxyHookError {
    let message = result
        .modify_response_message
        .as_deref()
        .filter(|message| !message.is_empty())
        .unwrap_or("Response modified by pipeline")
        .to_owned();
    let model = data
        .get("model")
        .and_then(JsonValue::as_str)
        .unwrap_or("unknown")
        .to_owned();
    ProxyHookError::ModifyResponse(Box::new(ModifiedResponseError {
        message,
        model,
        guardrail_name: Some(format!("pipeline:{policy_name}")),
        detection_info: BTreeMap::new(),
        original_response: original_response.cloned(),
    }))
}

// The pipeline's modified data as a JSON object, the shape both LiteLLM merges read
fn modified_object(result: &PipelineExecutionResult) -> Result<Option<JsonMap>, ProxyHookError> {
    let Some(modified) = &result.modified_data else {
        return Ok(None);
    };
    let converted =
        serde_json::to_value(modified).map_err(|error| ProxyHookError::Other(error.to_string()))?;
    match converted {
        JsonValue::Object(fields) => Ok(Some(fields)),
        JsonValue::Null
        | JsonValue::Bool(_)
        | JsonValue::Number(_)
        | JsonValue::String(_)
        | JsonValue::Array(_) => Err(ProxyHookError::Other(
            "the pipeline result's modified_data is not a JSON object".to_owned(),
        )),
    }
}

// The step's failure as the ProxyHookError for the same LiteLLM exception
pub(crate) fn mapped_failure(failure: &(dyn StdError + Send + Sync + 'static)) -> ProxyHookError {
    let Some(guardrail) = failure.downcast_ref::<GuardrailFailure>() else {
        return ProxyHookError::Other(failure.to_string());
    };
    match guardrail {
        GuardrailFailure::Http { status, detail } => ProxyHookError::Http {
            status: *status,
            detail: detail.clone(),
        },
        GuardrailFailure::HttpObject { status, .. } => ProxyHookError::Http {
            status: *status,
            detail: guardrail.to_string(),
        },
        GuardrailFailure::GuardrailRaised {
            guardrail_name,
            status_code,
            blocked_content,
            ..
        } => ProxyHookError::GuardrailRaised {
            message: guardrail.to_string(),
            guardrail_name: guardrail_name.clone(),
            status: *status_code,
            blocked_content: *blocked_content,
        },
        GuardrailFailure::BlockedPii {
            guardrail_name,
            status_code,
            ..
        } => ProxyHookError::GuardrailRaised {
            message: guardrail.to_string(),
            guardrail_name: guardrail_name.clone(),
            status: *status_code,
            blocked_content: false,
        },
        GuardrailFailure::ModifyResponse(details) => failure_from(FailureDetails::Modify(details)),
        GuardrailFailure::SensitiveDataRoute(details) => {
            failure_from(FailureDetails::Reroute(details))
        }
        GuardrailFailure::Undeliverable(_) | GuardrailFailure::Other(_) => {
            ProxyHookError::Other(guardrail.to_string())
        }
    }
}

// The two failure kinds whose errors carry the guardrail's detection info
enum FailureDetails<'failure> {
    Modify(&'failure ModifyResponseFailure),
    Reroute(&'failure SensitiveDataRouteFailure),
}

fn failure_from(details: FailureDetails<'_>) -> ProxyHookError {
    match details {
        FailureDetails::Modify(failure) => {
            ProxyHookError::ModifyResponse(Box::new(ModifiedResponseError {
                message: failure.message.clone(),
                model: failure.model.clone(),
                guardrail_name: failure.guardrail_name.clone(),
                detection_info: detection_info(&failure.detection_info),
                original_response: failure.original_response.as_ref().map(guardrail_json),
            }))
        }
        FailureDetails::Reroute(failure) => {
            ProxyHookError::SensitiveDataRoute(Box::new(SensitiveRouteError {
                session_id: failure.session_id.clone(),
                route_to_model: failure.route_to_model.clone(),
                guardrail_name: failure.guardrail_name.clone(),
                sticky_session_routing: failure.sticky_session_routing,
                detection_info: detection_info(&failure.detection_info),
            }))
        }
    }
}

// GuardrailValue is the JSON value shape, so this conversion covers every value and cannot fail
fn guardrail_json(value: &GuardrailValue) -> JsonValue {
    match value {
        GuardrailValue::Null => JsonValue::Null,
        GuardrailValue::Boolean(flag) => JsonValue::Bool(*flag),
        GuardrailValue::SignedInteger(number) => JsonValue::from(*number),
        GuardrailValue::UnsignedInteger(number) => JsonValue::from(*number),
        GuardrailValue::Decimal(number) => JsonValue::from(*number),
        GuardrailValue::Text(text) => JsonValue::String(text.clone()),
        GuardrailValue::Array(items) => {
            JsonValue::Array(items.iter().map(guardrail_json).collect())
        }
        GuardrailValue::Object(fields) => JsonValue::Object(
            fields
                .iter()
                .map(|(name, value)| (name.clone(), guardrail_json(value)))
                .collect(),
        ),
    }
}

fn detection_info(fields: &BTreeMap<String, GuardrailValue>) -> BTreeMap<String, JsonValue> {
    fields
        .iter()
        .map(|(name, value)| (name.clone(), guardrail_json(value)))
        .collect()
}
