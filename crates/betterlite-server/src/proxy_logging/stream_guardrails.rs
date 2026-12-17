mod entry;
pub mod error;
mod marker;
mod pipelines;
mod stops;
mod tests;

use std::future::Future;
use std::sync::Arc;

use betterlite_config::sections::guardrail_identity::item::GuardrailValue;
use betterlite_core::guardrails::streaming_rewrite::traits::UserApiKey;
use betterlite_guardrails::generic_guardrail_contracts::GuardrailInputType;
use betterlite_guardrails::guardrail_base::contract::GuardrailContract;
use betterlite_guardrails::guardrail_base::failure::GuardrailFailure;
use betterlite_guardrails::guardrail_base::inputs::{GuardrailApiInputs, GuardrailLogTarget};
use betterlite_guardrails::guardrail_message_scope::Object;

use crate::guardrails::callback_caps::caps::CallbackCapabilities;
use crate::guardrails::callback_caps::traits::ProxyCallback;
use crate::guardrails::pipeline_execution::PipelineExecution;
use crate::guardrails::pipeline_slots::model_guardrails::DeploymentGuardrails;
use crate::guardrails::pipeline_slots::streaming::PipelineCallbacks;
use crate::guardrails::post_call_hooks::chunk::StreamTranslation;
use crate::guardrails::proxy_stream_wrapper::env::{
    CallbackSet, HookStream, ItemStream, IteratorCall, IteratorEntry, StreamingCallback,
};
use crate::proxy_logging::state::{ProxyLogging, callbacks};
use entry::CallbackStream;
use error::StreamPartsError;

// What startup installs once the pipeline execution and the translation registry exist (B10341)
#[derive(Clone)]
pub struct StreamParts {
    pub pipelines: Arc<PipelineExecution>,
    pub translations: Arc<dyn StreamTranslations>,
    // None when no router is configured, like LiteLLM's llm_router
    pub deployments: Option<Arc<dyn DeploymentGuardrails + Send + Sync>>,
    pub pipeline_callbacks: Arc<dyn PipelineCallbacks + Send + Sync>,
}

// B10342 implements this over the one translation registry ProxyLogging keeps
pub trait StreamTranslations: Send + Sync {
    // LiteLLM's _streaming_pipeline_translation, read by the streamable pipeline checks
    fn route_translation(&self, request_route: Option<&str>) -> StreamTranslation;

    // UnifiedLLMGuardrails.async_post_call_streaming_iterator_hook with the callback as guardrail_to_apply
    fn iterator_hook<'stream>(
        &'stream self,
        guardrail: CallbackContract,
        source: ItemStream<'stream>,
        call: IteratorCall<'stream>,
        request_route: Option<&'stream str>,
    ) -> HookStream<'stream>;
}

// GuardrailContract answers impl Future, so a trait object stands in through its boxed apply_guardrail
#[derive(Clone)]
pub struct CallbackContract(pub Arc<dyn ProxyCallback>);

impl GuardrailContract for CallbackContract {
    fn apply_guardrail(
        &self,
        inputs: GuardrailApiInputs,
        request_data: &mut Object,
        input_type: GuardrailInputType,
        _logging_obj: Option<&mut GuardrailLogTarget>,
    ) -> impl Future<Output = Result<GuardrailApiInputs, GuardrailFailure>> + Send {
        // The boxed future borrows self and request_data under one lifetime, so the async block holds both apart
        async move {
            self.0
                .apply_guardrail(inputs, request_data, input_type)
                .await
        }
    }
}

// The callbacks, capabilities and installed parts one stream's guardrail wrapper reads
pub struct StreamGuardrails {
    callbacks: Vec<Arc<dyn ProxyCallback>>,
    capabilities: Arc<CallbackCapabilities>,
    parts: Option<StreamParts>,
}

// LiteLLM reads litellm.callbacks when the stream starts, so the caller awaits this inside the stream it returns
pub async fn stream_guardrails(logging: &ProxyLogging) -> StreamGuardrails {
    let listed = callbacks::callbacks(logging).await;
    let capabilities = logging.core.capability_cache.capabilities(&listed);
    StreamGuardrails {
        callbacks: listed,
        capabilities,
        parts: logging.stream_parts.get().cloned(),
    }
}

pub fn install_stream_parts(
    logging: &ProxyLogging,
    parts: StreamParts,
) -> Result<(), StreamPartsError> {
    logging
        .stream_parts
        .set(parts)
        .map_err(|_refused| StreamPartsError::AlreadyInstalled)
}

#[must_use]
// ast-grep-ignore: no-one-line-functions - B8632 and B10341 read the installed parts through this getter
pub fn stream_parts(logging: &ProxyLogging) -> Option<&StreamParts> {
    logging.stream_parts.get()
}

impl CallbackSet for StreamGuardrails {
    fn iterator_overrides(&self) -> Vec<IteratorEntry> {
        self.capabilities
            .iterator_overrides
            .iter()
            .map(|entry| {
                let callback: Arc<dyn StreamingCallback> = Arc::new(CallbackStream {
                    callback: Arc::clone(&entry.callback),
                    parts: self.parts.clone(),
                });
                IteratorEntry {
                    callback,
                    kind: entry.kind,
                }
            })
            .collect()
    }
}

// The route the caller's key was authenticated on, as LiteLLM's user_api_key_dict.request_route
fn request_route(user_api_key_dict: &UserApiKey) -> Option<&str> {
    if let Some(GuardrailValue::Text(route)) = user_api_key_dict.get("request_route") {
        Some(route.as_str())
    } else {
        None
    }
}
