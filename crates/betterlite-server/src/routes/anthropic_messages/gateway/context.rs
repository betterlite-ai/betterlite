use std::convert::Infallible;
use std::future::Future;
use std::sync::Arc;

use super::GatewaySetupError;
use async_trait::async_trait;
use betterlite_config::types::Config;
use betterlite_core::api::messages_chat_prepare::prepare::{DispatchFailure, PolyfillDispatch};
use betterlite_core::api::messages_compaction::convert::{
    SystemShapeError, prompt_json, system_prompt,
};
use betterlite_core::api::messages_compaction::dispatch::{
    ClearCall, CompactCall, ContextEditor, DispatchRequest, EditCall, EditorOutcome,
    apply_context_management,
};
use betterlite_core::api::messages_compaction::error::DispatchError;
use betterlite_core::api::messages_context_clear::counter::TokenizerCounter;
use betterlite_core::api::messages_context_clear::editor::{
    ClearToolUsesOutcome, EditorRequest as ClearEditorRequest, apply_clear_tool_uses_20250919,
};
use betterlite_core::api::messages_context_clear::error::{
    ClearToolUsesError, ContextManagementError,
};
use betterlite_core::api::messages_context_clear::result::PolyfillResult;
use betterlite_core::api::messages_context_clear::spec::ClearToolUsesEditSpec;
use betterlite_core::api::summary_execution::draft::{phase_a, slice_only};
use betterlite_core::api::summary_execution::edit_spec::{CompactEditSpec, validate};
use betterlite_core::api::summary_execution::encoding::encode;
use betterlite_models::catalog::BundledCatalog;
use betterlite_models::decisions::Json as DecisionJson;
use betterlite_openai::chat::execution::ChatExecutor;
use betterlite_prompts::arguments::json::Json as PromptJson;
use betterlite_tokenizer::count::Counter;
use betterlite_tokenizer::count::runtime::runtime_counter;
use thiserror::Error;
use tokio::runtime::Handle;
use tokio::task::JoinError;

pub(crate) struct GatewayPolyfill {
    counter: Arc<Counter>,
}
#[derive(Debug, Error)]
pub(crate) enum GatewayEditorFailure {
    #[error(transparent)]
    Context(#[from] ContextManagementError),
    #[error(transparent)]
    System(#[from] SystemShapeError),
    #[error(transparent)]
    Clear(#[from] ClearToolUsesError),
    #[error("the context edit's spec does not parse")]
    Spec(#[source] serde_json::Error),
    #[error("the compact editor failed: {0}")]
    Compact(String),
    #[error("the clear editor's blocking task failed")]
    Task(#[source] JoinError),
}

impl GatewayPolyfill {
    pub(super) fn new(
        config: &Config,
        executor: &Arc<ChatExecutor>,
    ) -> Result<Self, GatewaySetupError> {
        let client = Arc::new(executor.client.clone());
        let counter = runtime_counter(config, &client, &BundledCatalog::default().get())
            .map_err(GatewaySetupError::Counter)?;
        Ok(Self {
            counter: Arc::new(counter),
        })
    }
    async fn clear(&self, call: ClearCall) -> Result<EditorOutcome, GatewayEditorFailure> {
        let counter = Arc::clone(&self.counter);
        let blocking = Handle::current();
        let counting = blocking.clone();
        let outcome = blocking
            .spawn_blocking(move || {
                let spec: ClearToolUsesEditSpec = parse_spec(&call.edit_spec)?;
                let counter = TokenizerCounter {
                    counter,
                    runtime: counting,
                };
                apply_clear_tool_uses_20250919(
                    ClearEditorRequest {
                        model: &call.model,
                        messages: call.messages,
                        tools: call.tools.as_deref(),
                        system: call.system.as_ref(),
                        edit_spec: &spec,
                    },
                    &counter,
                )
                .map_err(GatewayEditorFailure::Clear)
            })
            .await
            .map_err(GatewayEditorFailure::Task)??;
        Ok(legacy(outcome))
    }
    fn compact(&self, call: CompactCall<'_>) -> Result<EditorOutcome, GatewayEditorFailure> {
        let system = system_prompt(call.system.as_ref())?;
        let messages: Vec<PromptJson> = call.messages.iter().map(prompt_json).collect();
        let spec: CompactEditSpec = parse_spec(&call.edit_spec)?;
        let (_trigger, mut applied) = validate(&spec).map_err(GatewayEditorFailure::Context)?;
        let phase = phase_a(&messages, system.as_ref());
        applied.error = Some("summary_model_not_configured".to_owned());
        encode::<Infallible>(slice_only(&phase, applied))
            .map(EditorOutcome::Polyfilled)
            .map_err(|error| GatewayEditorFailure::Compact(error.to_string()))
    }
}
fn parse_spec<T: serde::de::DeserializeOwned>(
    spec: &DecisionJson,
) -> Result<T, GatewayEditorFailure> {
    serde_json::to_value(spec)
        .and_then(serde_json::from_value)
        .map_err(GatewayEditorFailure::Spec)
}

fn legacy(outcome: ClearToolUsesOutcome) -> EditorOutcome {
    EditorOutcome::Legacy {
        messages: outcome.messages,
        applied: outcome.applied,
    }
}
impl ContextEditor for GatewayPolyfill {
    type Failure = GatewayEditorFailure;
    fn edit(
        &self,
        call: EditCall<'_>,
    ) -> impl Future<Output = Result<EditorOutcome, Self::Failure>> + Send {
        async move {
            match call {
                EditCall::Clear(clear) => self.clear(clear).await,
                EditCall::Compact(compact) => self.compact(compact),
            }
        }
    }
}

#[async_trait]
impl PolyfillDispatch for GatewayPolyfill {
    async fn dispatch(
        &self,
        request: DispatchRequest<'_>,
    ) -> Result<Option<PolyfillResult>, DispatchFailure> {
        match apply_context_management(request, self).await {
            Ok(result) => Ok(Some(result)),
            Err(DispatchError::Editor(GatewayEditorFailure::Context(error))) => {
                Err(DispatchFailure::Context(error))
            }
            Err(DispatchError::Editor(error)) => Err(DispatchFailure::Other(error.to_string())),
            Err(DispatchError::Spec(error)) => Err(DispatchFailure::Other(error.to_string())),
        }
    }
}
