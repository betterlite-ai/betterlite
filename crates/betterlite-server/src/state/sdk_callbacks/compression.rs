use std::sync::Arc;

use async_trait::async_trait;
use betterlite_context::agentic_callback::error::AgenticHookError;
use betterlite_context::agentic_callback::{
    AgenticCall, AgenticCallback, AgenticGate, AgenticLoopCall, AgenticOverrides,
};
use betterlite_context::agentic_loop_plan::AgenticLoopPlan;
use betterlite_core::api::compression_interception::hook::CompressionInterception;
use betterlite_core::api::compression_retrieval_loop::CompressionRetrievalLoop as _;
use betterlite_core::api::compression_retrieval_loop::plan::RetrievalLoopRequest;
use betterlite_core::routes::CallType;
use betterlite_logging::callback_logger::CallbackLogger;
use betterlite_logging::registry::error::RegistryError;
use betterlite_models::decisions::Json;
use betterlite_sdk::call_setup::RequestMap;
use betterlite_sdk::call_setup::hooks::{DeploymentHook, HookError};
use betterlite_tokenizer::count::runtime::runtime_counter;
use indexmap::IndexMap;
use serde::Serialize;
use serde::de::DeserializeOwned;

use super::BuildInputs;
use super::list::SdkCallbackEntry;
use engine::TokenizerEngine;

pub mod engine;
mod tests;

const CALLBACK_NAME: &str = "compression_interception";
// betterlite has no executor for compress's litellm.embedding call, so the key is refused instead of scoring BM25 only
const EMBEDDING_MODEL_KEY: &str = "compression_interception.embedding_model";

// LiteLLM builds one logger at startup, so a compressed call and its retrieval follow-up share the cache
pub struct CompressionCallback {
    interception: CompressionInterception<TokenizerEngine>,
}

pub fn build(inputs: &BuildInputs<'_>) -> Result<SdkCallbackEntry, RegistryError> {
    let settings = inputs
        .config
        .sections
        .compression_interception_state
        .clone();
    if settings.embedding_model.is_some() {
        return Err(RegistryError::UnavailableAdapter {
            name: EMBEDDING_MODEL_KEY.to_owned(),
        });
    }
    let client = Arc::new(inputs.shared.http.clone());
    let catalog = Arc::clone(&inputs.shared.model_cost.load().catalog);
    let engine = TokenizerEngine {
        counter: runtime_counter(inputs.config, &client, &catalog).map_err(Arc::new),
    };
    let callback = Arc::new(CompressionCallback {
        interception: CompressionInterception::new(settings, Arc::new(engine)),
    });
    Ok(SdkCallbackEntry {
        name: CALLBACK_NAME.to_owned(),
        deployment: Some(Arc::<CompressionCallback>::clone(&callback)),
        agentic: Some(callback),
        pre_request: None,
        search: None,
    })
}

impl CallbackLogger for CompressionCallback {
    fn callback_name(&self) -> &str {
        CALLBACK_NAME
    }
}

#[async_trait]
impl DeploymentHook for CompressionCallback {
    async fn pre_call_deployment_hook(
        &self,
        request: &mut RequestMap,
        call_type: Option<CallType>,
    ) -> Result<Option<RequestMap>, HookError> {
        self.interception
            .pre_call_deployment_hook(request, call_type)
            .await
            .map_err(|error| HookError::Failed {
                hook: CALLBACK_NAME.to_owned(),
                message: error.to_string(),
            })?;
        Ok(None)
    }
}

#[async_trait]
impl AgenticCallback for CompressionCallback {
    fn callback_name(&self) -> &str {
        CALLBACK_NAME
    }

    fn overrides(&self) -> AgenticOverrides {
        AgenticOverrides {
            should_run: true,
            run_loop: false,
            build_plan: true,
            post_response: false,
            cleanup: false,
        }
    }

    async fn should_run_agentic_loop(
        &self,
        call: &AgenticCall<'_>,
    ) -> Result<AgenticGate, AgenticHookError> {
        let response: Json = reshaped(call.response)?;
        let tools: Option<Json> = call.tools.map(reshaped).transpose()?;
        let (run, ready) = self
            .interception
            .should_run_agentic_loop(&response, tools.as_ref());
        Ok(AgenticGate {
            run,
            tools: reshaped(&ready)?,
        })
    }

    async fn build_agentic_loop_plan(
        &self,
        call: &AgenticLoopCall<'_>,
    ) -> Result<AgenticLoopPlan, AgenticHookError> {
        let tools: IndexMap<String, Json> = reshaped(call.tools)?;
        let messages: Vec<Json> = reshaped(call.messages)?;
        let optional_params: IndexMap<String, Json> = reshaped(call.optional_params)?;
        let kwargs: IndexMap<String, Json> = reshaped(call.kwargs)?;
        let request = RetrievalLoopRequest {
            model: call.model,
            messages: &messages,
            optional_params: &optional_params,
            logging: call.logging,
            kwargs: &kwargs,
        };
        self.interception
            .build_agentic_loop_plan(&tools, &request)
            .map_err(|error| AgenticHookError::Failed {
                callback: CALLBACK_NAME.to_owned(),
                message: error.to_string(),
            })
    }
}

// the agentic structs carry raw JSON while B3544's gate and plan read the Json tree; RawValue reads only from text
fn reshaped<Source, Target>(source: &Source) -> Result<Target, AgenticHookError>
where
    Source: Serialize + ?Sized,
    Target: DeserializeOwned,
{
    serde_json::to_string(source)
        .and_then(|text| serde_json::from_str(&text))
        .map_err(|error| AgenticHookError::Failed {
            callback: CALLBACK_NAME.to_owned(),
            message: error.to_string(),
        })
}
