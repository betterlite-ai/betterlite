use std::future::ready;

use betterlite_core::api::prompt_hook_dispatch::{PromptCheckError, PromptManager};
use betterlite_logging::humanloop::http_transport::HttpPromptTransport;
use betterlite_logging::humanloop::logger::{
    ChatCompletionPromptRequest as HumanloopRequest, HumanloopLogger,
};
use betterlite_logging::humanloop::prompt_cache::SystemClock;
use betterlite_models::prompt_contracts::StandardCallbackDynamicParams;
use betterlite_models::prompt_spec::PromptSpec;
use betterlite_prompts::orchestration::prompt_orchestration::{
    ChatCompletionPrompt, ChatCompletionPromptRequest, CompletionFuture, PromptOrchestrationError,
};

use betterlite_core::api::responses_provider_selection::prompting::PromptFactoryError;

const INTEGRATION_NAME: &str = "humanloop";

// HumanloopLogger lives in betterlite-logging, so the orphan rule needs this newtype to serve it here
pub struct HumanloopPrompts {
    pub logger: HumanloopLogger<HttpPromptTransport, SystemClock>,
}

impl PromptManager<PromptFactoryError> for HumanloopPrompts {
    fn integration_name(&self) -> &'static str {
        INTEGRATION_NAME
    }

    // HumanloopLogger is a plain CustomLogger, so prompt-id detection never picks it
    fn should_run(
        &self,
        _prompt_id: Option<&str>,
        _prompt_spec: Option<&PromptSpec>,
        _dynamic_callback_params: &StandardCallbackDynamicParams,
    ) -> Result<bool, PromptCheckError> {
        Ok(false)
    }

    fn get_chat_completion_prompt<'request>(
        &'request self,
        request: ChatCompletionPromptRequest<'request>,
    ) -> CompletionFuture<'request, PromptFactoryError> {
        let prompt_id = request.prompt_id.unwrap_or("None").to_owned();
        let forwarded = HumanloopRequest {
            model: request.model,
            messages: request.messages,
            non_default_params: request.non_default_params,
            prompt_id: request.prompt_id,
            prompt_variables: request.prompt_variables,
            dynamic_callback_params: request.dynamic_callback_params,
            ignore_flags: request.ignore_flags,
        };
        Box::pin(async move {
            let compiled = self
                .logger
                .get_chat_completion_prompt(forwarded)
                .await
                .map_err(|source| PromptOrchestrationError::Compile {
                    prompt_id,
                    source: PromptFactoryError::Humanloop(source),
                })?;
            Ok(ChatCompletionPrompt {
                model: compiled.model,
                messages: compiled.messages,
                non_default_params: compiled.non_default_params,
            })
        })
    }

    // HumanloopLogger overrides only the sync hook, and CustomLogger's async one hands the request back
    fn async_completion_prompt<'request>(
        &'request self,
        request: ChatCompletionPromptRequest<'request>,
    ) -> CompletionFuture<'request, PromptFactoryError> {
        Box::pin(ready(Ok(ChatCompletionPrompt {
            model: request.model.to_owned(),
            messages: request.messages,
            non_default_params: request.non_default_params,
        })))
    }
}
