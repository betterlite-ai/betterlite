use std::error::Error;

use betterlite_core::api::prompt_hook_dispatch::{PromptCheckError, PromptManager};
use betterlite_models::prompt_contracts::StandardCallbackDynamicParams;
use betterlite_models::prompt_spec::PromptSpec;
use betterlite_prompts::orchestration::prompt_orchestration::{
    ChatCompletionPromptRequest, CompletionFuture, PromptManagementBackend,
    PromptOrchestrationError,
};

use betterlite_core::api::responses_provider_selection::prompting::PromptFactoryError;

// a merged manager behind the factory's one error type; both hooks reach the manager's own overrides
pub struct Widened<Backend> {
    pub backend: Backend,
}

impl<Backend> PromptManager<PromptFactoryError> for Widened<Backend>
where
    Backend: PromptManagementBackend + Send + Sync,
    PromptFactoryError: From<Backend::CompileError>,
{
    fn integration_name(&self) -> &'static str {
        PromptManagementBackend::integration_name(&self.backend)
    }

    fn should_run(
        &self,
        prompt_id: Option<&str>,
        prompt_spec: Option<&PromptSpec>,
        dynamic_callback_params: &StandardCallbackDynamicParams,
    ) -> Result<bool, PromptCheckError> {
        Ok(PromptManagementBackend::should_run(
            &self.backend,
            prompt_id,
            prompt_spec,
            dynamic_callback_params,
        ))
    }

    fn get_chat_completion_prompt<'request>(
        &'request self,
        request: ChatCompletionPromptRequest<'request>,
    ) -> CompletionFuture<'request, PromptFactoryError> {
        let pending = PromptManagementBackend::get_chat_completion_prompt(&self.backend, request);
        Box::pin(async move { pending.await.map_err(widen) })
    }

    fn async_completion_prompt<'request>(
        &'request self,
        request: ChatCompletionPromptRequest<'request>,
    ) -> CompletionFuture<'request, PromptFactoryError> {
        let pending = PromptManagementBackend::async_completion_prompt(&self.backend, request);
        Box::pin(async move { pending.await.map_err(widen) })
    }
}

fn widen<Source>(
    error: PromptOrchestrationError<Source>,
) -> PromptOrchestrationError<PromptFactoryError>
where
    Source: Error + 'static,
    PromptFactoryError: From<Source>,
{
    match error {
        PromptOrchestrationError::Compile { prompt_id, source } => {
            PromptOrchestrationError::Compile {
                prompt_id,
                source: PromptFactoryError::from(source),
            }
        }
    }
}
