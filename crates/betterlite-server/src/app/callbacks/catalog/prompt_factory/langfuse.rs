use betterlite_core::api::prompt_hook_dispatch::{PromptCheckError, PromptManager};
use betterlite_logging::langfuse_prompt_management::completion::{
    ChatCompletionPromptRequest as LangfuseRequest, get_chat_completion_prompt,
};
use betterlite_logging::langfuse_prompt_management::{INTEGRATION_NAME, LangfusePromptManagement};
use betterlite_models::prompt_contracts::StandardCallbackDynamicParams;
use betterlite_models::prompt_spec::PromptSpec;
use betterlite_prompts::orchestration::prompt_orchestration::{
    ChatCompletionPrompt, ChatCompletionPromptRequest, CompletionFuture, PromptOrchestrationError,
};

use betterlite_core::api::responses_provider_selection::prompting::PromptFactoryError;

// LangfusePromptManagement lives in betterlite-logging, so the orphan rule needs this newtype to serve it here
pub struct LangfusePrompts {
    pub manager: LangfusePromptManagement,
}

impl PromptManager<PromptFactoryError> for LangfusePrompts {
    fn integration_name(&self) -> &'static str {
        INTEGRATION_NAME
    }

    // no CustomPromptManagement, so selection never asks; LiteLLM's check is a prompt fetch this sync call can't await
    fn should_run(
        &self,
        _prompt_id: Option<&str>,
        _prompt_spec: Option<&PromptSpec>,
        _dynamic_callback_params: &StandardCallbackDynamicParams,
    ) -> Result<bool, PromptCheckError> {
        Err(PromptCheckError)
    }

    fn get_chat_completion_prompt<'request>(
        &'request self,
        request: ChatCompletionPromptRequest<'request>,
    ) -> CompletionFuture<'request, PromptFactoryError> {
        let prompt_id = request.prompt_id.unwrap_or("None").to_owned();
        let forwarded = LangfuseRequest {
            model: request.model,
            messages: request.messages,
            non_default_params: request.non_default_params,
            prompt_id: request.prompt_id,
            prompt_variables: request.prompt_variables,
            dynamic_callback_params: request.dynamic_callback_params,
            prompt_spec: request.prompt_spec,
            prompt_label: request.prompt_label,
            prompt_version: request.prompt_version,
            ignore_flags: request.ignore_flags,
        };
        Box::pin(async move {
            let compiled = get_chat_completion_prompt(&self.manager, forwarded)
                .await
                .map_err(|source| PromptOrchestrationError::Compile {
                    prompt_id,
                    source: PromptFactoryError::Langfuse(source),
                })?;
            Ok(ChatCompletionPrompt {
                model: compiled.model,
                messages: compiled.messages,
                non_default_params: compiled.non_default_params,
            })
        })
    }

    // LangfusePromptManagement's async hook calls the sync one
    fn async_completion_prompt<'request>(
        &'request self,
        request: ChatCompletionPromptRequest<'request>,
    ) -> CompletionFuture<'request, PromptFactoryError> {
        self.get_chat_completion_prompt(request)
    }
}
