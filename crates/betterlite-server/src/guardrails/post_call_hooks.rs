pub mod chunk;
pub mod headers;
pub mod listing;
pub mod mcp_result;
pub mod success;

mod tests;

use std::collections::BTreeSet;
use std::sync::Arc;

use betterlite_openai::openai_base_config::Object as JsonMap;

use crate::guardrails::callback_caps::errors::ProxyHookError;
use crate::guardrails::callback_caps::traits::{GuardrailCallback, GuardrailEvent};
use crate::guardrails::pipeline_execution::PipelineExecution;
use crate::guardrails::pipeline_slots::deferral::DeferralContext;
use crate::guardrails::pipeline_slots::model_guardrails::{
    DeploymentGuardrails, merge_model_level_guardrails,
};
use crate::guardrails::pipeline_slots::streaming::PipelineCallbacks;
use chunk::{A2aText, StreamTranslationSource};

// Everything the post-call hooks read from the proxy; B8399 builds the one value
pub struct PostCallServices {
    pub pipelines: Arc<PipelineExecution>,
    pub deferral: Arc<dyn DeferralContext + Send + Sync>,
    // None when no router is configured, like LiteLLM's llm_router
    pub deployments: Option<Arc<dyn DeploymentGuardrails + Send + Sync>>,
    pub pipeline_callbacks: Arc<dyn PipelineCallbacks + Send + Sync>,
    pub a2a_text: Arc<dyn A2aText>,
    pub stream_translation: Arc<dyn StreamTranslationSource>,
}

// The router behind the hook as the merge takes it; the handle keeps Send and Sync
fn deployment_finder(services: &PostCallServices) -> Option<&dyn DeploymentGuardrails> {
    let stored = services.deployments.as_deref()?;
    let finder: &dyn DeploymentGuardrails = stored;
    Some(finder)
}

// LiteLLM's _check_and_merge_model_level_guardrails for the gates of the post-call hooks
pub(super) fn model_merged_data(
    services: &PostCallServices,
    data: &JsonMap,
) -> Result<JsonMap, ProxyHookError> {
    merge_model_level_guardrails(data, deployment_finder(services), true, None)
        .map_err(|error| ProxyHookError::Other(error.to_string()))
}

// LiteLLM's guardrail_name in a pipeline's names, which skips the guardrail's own hooks
pub(super) fn guardrail_listed_in(
    guardrail: &dyn GuardrailCallback,
    names: &BTreeSet<String>,
) -> bool {
    guardrail
        .guardrail_name()
        .is_some_and(|name| names.contains(name))
}

// should_run_guardrail(data, event_type) is not True skips the guardrail
pub(super) fn gate(
    guardrail: &dyn GuardrailCallback,
    event: GuardrailEvent,
    data: &JsonMap,
) -> Result<bool, ProxyHookError> {
    guardrail
        .should_run_guardrail(data, event)
        .map_err(|error| ProxyHookError::Other(error.to_string()))
}
