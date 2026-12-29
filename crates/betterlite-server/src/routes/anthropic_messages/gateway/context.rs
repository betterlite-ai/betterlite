use std::convert::Infallible;
use std::sync::Arc;

use super::GatewaySetupError;
use super::bridge::logging::BridgeLogging;
use super::standins::{GatewayCompletion, GatewayStandins, SummaryTarget};
use async_trait::async_trait;
use betterlite_config::sections::summary_model_access::Settings;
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
use betterlite_core::api::summary_execution::edit_spec::CompactEditSpec;
use betterlite_core::api::summary_execution::editor::{
    EditorRequest as CompactEditorRequest, EditorServices, apply_compact_20260112,
};
use betterlite_core::api::summary_execution::error::SummaryExecutionError;
use betterlite_core::api::summary_history::count::TokenizerHistoryCounter;
use betterlite_models::decisions::Json as DecisionJson;
use betterlite_openai::chat::execution::ChatExecutor;
use betterlite_prompts::arguments::json::Json as PromptJson;
use betterlite_router::model_catalog_lookup::alias::AliasMap;
use betterlite_tokenizer::count::Counter;
use betterlite_tokenizer::count::runtime::runtime_counter;
use serde::de::DeserializeOwned;
use thiserror::Error;
use tokio::runtime::Handle;
use tokio::task::JoinError;

pub(crate) struct GatewayPolyfill {
    counter: Arc<Counter>,
    settings: Settings,
    history: TokenizerHistoryCounter,
    pub(super) aliases: AliasMap,
    pub(super) target: Option<SummaryTarget>,
    pub(super) logging: Option<BridgeLogging>,
}

pub(super) struct Editor<'call> {
    pub(super) polyfill: &'call GatewayPolyfill,
    pub(super) completion: GatewayCompletion<'call>,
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
        let counter = Arc::new(
            runtime_counter(config, &client, &executor.model_cost.load().catalog)
                .map_err(GatewaySetupError::Counter)?,
        );
        Ok(Self {
            history: TokenizerHistoryCounter {
                counter: Arc::clone(&counter),
            },
            counter,
            settings: config.sections.summary_model_access.clone(),
            aliases: AliasMap::new(),
            target: None,
            logging: None,
        })
    }
}

impl Editor<'_> {
    async fn compact(&self, call: CompactCall<'_>) -> Result<EditorOutcome, GatewayEditorFailure> {
        let system = system_prompt(call.system.as_ref())?;
        let messages: Vec<PromptJson> = call.messages.iter().map(prompt_json).collect();
        let tools: Option<Vec<PromptJson>> = call
            .tools
            .as_ref()
            .map(|tools| tools.iter().map(prompt_json).collect());
        let spec: CompactEditSpec = parse_spec(&call.edit_spec)?;
        let services: EditorServices<
            '_,
            GatewayStandins,
            GatewayStandins,
            GatewayStandins,
            GatewayStandins,
            TokenizerHistoryCounter,
        > = EditorServices {
            settings: Some(&self.polyfill.settings),
            proxy: None,
            budgets: None,
            hooks: None,
            counter: &self.polyfill.history,
            router: call.llm_router,
            direct: &self.completion,
        };
        let request = CompactEditorRequest {
            model: call.model,
            messages: &messages,
            tools: tools.as_deref(),
            system: system.as_ref(),
            edit_spec: &spec,
            litellm_metadata: call.litellm_metadata,
            principal: call.user_api_key_auth,
        };
        apply_compact_20260112(request, &services)
            .await
            .map(EditorOutcome::Polyfilled)
            .map_err(summary_failure)
    }
}

fn summary_failure(error: SummaryExecutionError<Infallible>) -> GatewayEditorFailure {
    match error {
        SummaryExecutionError::Trigger(trigger) => GatewayEditorFailure::Context(trigger),
        other @ (SummaryExecutionError::Access(_)
        | SummaryExecutionError::Budget(_)
        | SummaryExecutionError::Rate(_)
        | SummaryExecutionError::History(_)
        | SummaryExecutionError::Extraction(_)
        | SummaryExecutionError::Principal(_)
        | SummaryExecutionError::Encode(_)) => GatewayEditorFailure::Compact(other.to_string()),
    }
}

fn parse_spec<T>(spec: &DecisionJson) -> Result<T, GatewayEditorFailure>
where
    T: DeserializeOwned,
{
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
impl ContextEditor for Editor<'_> {
    type Failure = GatewayEditorFailure;
    async fn edit(&self, call: EditCall<'_>) -> Result<EditorOutcome, Self::Failure> {
        match call {
            EditCall::Clear(clear_request) => {
                let counter = Arc::clone(&self.polyfill.counter);
                let blocking = Handle::current();
                let counting = blocking.clone();
                let outcome = blocking
                    .spawn_blocking(move || clear_call(counter, counting, clear_request))
                    .await
                    .map_err(GatewayEditorFailure::Task)??;
                Ok(legacy(outcome))
            }
            EditCall::Compact(compact_call) => self.compact(compact_call).await,
        }
    }
}

pub(super) fn clear_call(
    counter: Arc<Counter>,
    runtime: Handle,
    call: ClearCall,
) -> Result<ClearToolUsesOutcome, GatewayEditorFailure> {
    let spec: ClearToolUsesEditSpec = parse_spec(&call.edit_spec)?;
    let state = TokenizerCounter { counter, runtime };
    apply_clear_tool_uses_20250919(
        ClearEditorRequest {
            model: &call.model,
            messages: call.messages,
            tools: call.tools.as_deref(),
            system: call.system.as_ref(),
            edit_spec: &spec,
        },
        &state,
    )
    .map_err(GatewayEditorFailure::Clear)
}

#[async_trait]
impl PolyfillDispatch for Editor<'_> {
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
