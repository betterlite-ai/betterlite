pub mod error;
mod tests;

use std::error::Error;
use std::sync::Arc;

use async_trait::async_trait;
use betterlite_context::agentic_callback::error::AgenticHookError;
use betterlite_context::agentic_callback::{
    AgenticCall, AgenticCallback, AgenticGate, AgenticLoopCall, AgenticOverrides,
};
use betterlite_context::agentic_loop_plan::{AgenticLoopPlan, JsonMap};
use betterlite_core::api::compression_interception::engine::compressor::Compressor;
use betterlite_core::api::compression_interception::hook::CompressionInterception;
use betterlite_core::api::compression_retrieval_loop::CompressionRetrievalLoop as _;
use betterlite_core::api::compression_retrieval_loop::plan::RetrievalLoopRequest;
use betterlite_core::routes::CallType;
use betterlite_logging::callback_logger::CallbackLogger;
use betterlite_models::decisions::Json;
use betterlite_sdk::call_setup::RequestMap;
use betterlite_sdk::call_setup::hooks::{DeploymentHook, HookError};
use betterlite_tokenizer::count::Counter;
use betterlite_tokenizer::count::runtime::runtime_counter;
use indexmap::IndexMap;
use serde::Serialize;
use serde::de::DeserializeOwned;
use serde_json::value::to_raw_value;

use super::BuildInputs;
use super::list::SdkCallbackEntry;
use error::BuildError;

const CALLBACK_NAME: &str = "compression_interception";

// One interception per process, so a compressed call and its retrieval follow-up share the content cache
pub struct CompressionCallback {
    interception: CompressionInterception<Compressor<Counter>>,
}

pub fn build(inputs: &BuildInputs<'_>) -> Result<SdkCallbackEntry, BuildError> {
    let settings = inputs
        .config
        .sections
        .compression_interception_state
        .clone();
    if let Some(model) = &settings.embedding_model {
        return Err(BuildError::EmbeddingModel {
            model: model.clone(),
        });
    }
    let shared = inputs.shared;
    let client = Arc::new(shared.client.clone());
    let counter = runtime_counter(inputs.config, &client, &shared.bundled_catalog)
        .map_err(|source| BuildError::Counter(Box::new(source)))?;
    let callback = Arc::new(CompressionCallback {
        interception: CompressionInterception::new(settings, Arc::new(Compressor { counter })),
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
    // LiteLLM rewrites kwargs in place and hands the same dict back, so the request itself carries the result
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

    // the class overrides only the gate and the plan builder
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
        let response: Json = converted(call.response)?;
        let tools: Option<Json> = call.tools.map(converted).transpose()?;
        let (run, ready) = self
            .interception
            .should_run_agentic_loop(&response, tools.as_ref());
        let mut encoded = JsonMap::with_capacity(ready.len());
        for (key, value) in ready {
            let raw = to_raw_value(&value).map_err(|error| agentic_error(&error))?;
            encoded.insert(key, raw);
        }
        Ok(AgenticGate {
            run,
            tools: encoded,
        })
    }

    async fn build_agentic_loop_plan(
        &self,
        call: &AgenticLoopCall<'_>,
    ) -> Result<AgenticLoopPlan, AgenticHookError> {
        let tools: IndexMap<String, Json> = converted(call.tools)?;
        let messages: Vec<Json> = converted(call.messages)?;
        let optional_params: IndexMap<String, Json> = converted(call.optional_params)?;
        let kwargs: IndexMap<String, Json> = converted(call.kwargs)?;
        let request = RetrievalLoopRequest {
            model: call.model,
            messages: &messages,
            optional_params: &optional_params,
            logging: call.logging,
            kwargs: &kwargs,
        };
        self.interception
            .build_agentic_loop_plan(&tools, &request)
            .map_err(|error| agentic_error(&error))
    }
}

// B9820 hands raw JSON text and B3544 reads decisions JSON, so each crossing is one serde round trip
fn converted<Source, Target>(value: &Source) -> Result<Target, AgenticHookError>
where
    Source: Serialize + ?Sized,
    Target: DeserializeOwned,
{
    serde_json::to_value(value)
        .and_then(serde_json::from_value)
        .map_err(|error| agentic_error(&error))
}

fn agentic_error(error: &dyn Error) -> AgenticHookError {
    AgenticHookError::Failed {
        callback: CALLBACK_NAME.to_owned(),
        message: error.to_string(),
    }
}
