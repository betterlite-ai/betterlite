use std::sync::Arc;

use async_trait::async_trait;
use betterlite_config::sections::settings::JsonValue;
use betterlite_openai::openai_base_config::Object as JsonMap;

use crate::guardrails::callback_caps::caps::CallbackCache;
use crate::guardrails::callback_caps::errors::ProxyHookError;
use crate::guardrails::callback_caps::traits::{GuardrailEvent, ProxyCallback};
use crate::guardrails::pipeline_execution::{PipelineCall, PipelineExecution};

const GUARDRAIL_PIPELINES: &str = "_guardrail_pipelines";

// B10160's PipelineExecution; B8399 builds the one the hook holds
#[async_trait]
pub trait PreCallPipelines: Send + Sync {
    async fn execute(&self, call: PipelineCall<'_>) -> Result<Option<JsonValue>, ProxyHookError>;
}

#[async_trait]
impl PreCallPipelines for PipelineExecution {
    async fn execute(&self, call: PipelineCall<'_>) -> Result<Option<JsonValue>, ProxyHookError> {
        self.maybe_execute_pipelines(call).await
    }
}

// LiteLLM's ProxyLogging.has_pre_call_guardrails
pub fn has_pre_call_guardrails(
    cache: &CallbackCache,
    request_metadata: &JsonMap,
    callbacks: &[Arc<dyn ProxyCallback>],
) -> Result<bool, ProxyHookError> {
    if request_metadata
        .get(GUARDRAIL_PIPELINES)
        .is_some_and(|value| matches!(value, JsonValue::Array(entries) if !entries.is_empty()))
    {
        return Ok(true);
    }
    let capabilities = cache.capabilities(callbacks);
    if capabilities.request.has_content_enforcer {
        return Ok(true);
    }
    let mut probe = JsonMap::new();
    probe.insert(
        "metadata".to_owned(),
        JsonValue::Object(request_metadata.clone()),
    );
    for callback in &capabilities.resolved_callbacks {
        let Some(guardrail) = callback.guardrail() else {
            continue;
        };
        let should_run = guardrail
            .should_run_guardrail(&probe, GuardrailEvent::PreCall)
            .map_err(|error| ProxyHookError::Other(error.to_string()))?;
        if should_run {
            return Ok(true);
        }
    }
    Ok(false)
}
