use crate::app::inference::router_completion::router_completion;
use crate::pre_call::step_port::PreCallOutput;
use crate::state::ServerState;
use betterlite_config::sections::settings::JsonValue;
use betterlite_core::api::prompt_hook_dispatch::gate::should_run_prompt_hooks;
use betterlite_core::api::prompt_hook_dispatch::hook_call::{
    AsyncPromptCallRequest, PromptCallRequest,
};
use betterlite_core::api::response_id_traversal::response_id::transcode;
use betterlite_logging::logging_state::LoggingState;
use betterlite_models::decisions::Json;
use betterlite_models::model_registration::JsonObject;
use betterlite_openai::openai_base_config::Object as JsonMap;
use betterlite_prompts::orchestration::prompt_orchestration::ChatCompletionPrompt;
use betterlite_prompts::registry::prompt_registry_helpers::parse_prompt_version;
use serde::Deserialize;
use std::sync::Arc;

use super::{Hook, PromptRuntime};
use crate::api::anthropic_messages_routes::errors::blocked::decision_object;
use betterlite_core::api::responses_provider_selection::prompting::PromptRuntimeError;

#[derive(Deserialize)]
struct Inputs {
    model: String,
    messages: Vec<Json>,
    prompt_id: Option<String>,
    prompt_variables: Option<JsonObject>,
    prompt_label: Option<String>,
    prompt_version: Option<Json>,
}

impl PromptRuntime {
    pub(crate) async fn prepare_chat(
        &self,
        logging: &mut LoggingState,
        data: &mut JsonMap,
    ) -> Result<(), PromptRuntimeError> {
        let kwargs = decision_object(data);
        let tools: Option<Vec<JsonObject>> = transcode(&data.get("tools"))?;
        let id = data.get("prompt_id").and_then(JsonValue::as_str);
        let stores = self.vector_stores.store_snapshot();
        if !should_run_prompt_hooks(&kwargs, id, tools.as_deref(), stores.as_ref()) {
            return Ok(());
        }
        let input: Inputs = transcode(data)?;
        let mut updated = kwargs.clone();
        let call = PromptCallRequest {
            model: &input.model,
            messages: &input.messages,
            non_default_params: &kwargs,
            prompt_id: input.prompt_id.as_deref(),
            prompt_variables: input.prompt_variables.as_ref(),
            prompt_label: input.prompt_label.as_deref(),
            prompt_version: parse_prompt_version(input.prompt_version.as_ref()),
            prompt_spec: None,
            manager: None,
            request_kwargs: Some(&mut updated),
            injected_for_every_deployment: false,
        };
        let request = AsyncPromptCallRequest {
            call,
            tools: tools.as_deref(),
        };
        let prompt = self.dispatch(logging, Hook::Async(request)).await?;
        apply(data, updated, &kwargs, tools.as_deref(), prompt)
    }
}

fn apply(
    data: &mut JsonMap,
    updated: JsonObject,
    kwargs: &JsonObject,
    tools: Option<&[JsonObject]>,
    prompt: ChatCompletionPrompt,
) -> Result<(), PromptRuntimeError> {
    for (key, value) in updated {
        if kwargs.get(&key) != Some(&value) {
            data.insert(key, transcode(&value)?);
        }
    }
    data.insert("messages".to_owned(), transcode(&prompt.messages)?);
    data.insert("model".to_owned(), JsonValue::String(prompt.model));
    if tools == Some(&[]) {
        data.remove("tools");
    }
    for key in [
        "prompt_id",
        "prompt_label",
        "prompt_environment",
        "prompt_variables",
        "prompt_version",
    ] {
        data.remove(key);
    }
    Ok(())
}

// RouterCompletion owns the synchronous prompt hook for a managed group, including the direct continuation.
pub(crate) async fn prepare_prompts(
    server: &Arc<ServerState>,
    output: &mut PreCallOutput,
) -> Result<(), PromptRuntimeError> {
    let Some(model) = output.data.get("model").and_then(JsonValue::as_str) else {
        return Ok(());
    };
    if let Ok(router) = router_completion(server)
        && router
            .completion
            .parts
            .prompts
            .is_prompt_management_model(model)
    {
        return Ok(());
    }
    PromptRuntime::for_server(server)
        .prepare_chat(&mut output.logging, &mut output.data)
        .await
}
