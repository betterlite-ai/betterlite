use std::sync::Arc;

use betterlite_openai::openai_base_config::Object as JsonMap;
use betterlite_server_guardrails::guardrails::callback_caps::errors::GuardrailGateError;
use betterlite_server_guardrails::guardrails::callback_caps::traits::{
    GuardrailEvent, ProxyCallback,
};
use betterlite_server_guardrails::guardrails::pipeline_slots::model_guardrails::{
    DeploymentGuardrails, ModelGuardrailsError, merge_model_level_guardrails,
};
use thiserror::Error;

#[derive(Debug, Error)]
pub enum GateError {
    #[error("the model-level guardrails could not be merged into the request")]
    Merge(#[source] ModelGuardrailsError),
    #[error("guardrail {guardrail:?} could not tell whether it runs for post_call")]
    Gate {
        guardrail: Option<String>,
        #[source]
        source: GuardrailGateError,
    },
}

// _has_post_call_guardrails_for_passthrough: the request's merged guardrails decide, so a guardrail set only on the deployment counts
pub fn post_call_guardrail_runs(
    data: &JsonMap,
    deployments: Option<&dyn DeploymentGuardrails>,
    callbacks: &[Arc<dyn ProxyCallback>],
) -> Result<bool, GateError> {
    let merged =
        merge_model_level_guardrails(data, deployments, true, None).map_err(GateError::Merge)?;
    for callback in callbacks {
        let Some(guardrail) = callback.guardrail() else {
            continue;
        };
        let runs = guardrail
            .should_run_guardrail(&merged, GuardrailEvent::PostCall)
            .map_err(|source| GateError::Gate {
                guardrail: guardrail.guardrail_name().map(str::to_owned),
                source,
            })?;
        if runs {
            return Ok(true);
        }
    }
    Ok(false)
}
