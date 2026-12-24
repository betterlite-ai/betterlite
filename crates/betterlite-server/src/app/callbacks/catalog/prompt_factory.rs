use std::error::Error;
use std::future::ready;
use std::marker::PhantomData;
use std::sync::Arc;

use betterlite_models::prompt_contracts::{
    PromptAsyncCompileRequest, PromptManagementClient, StandardCallbackDynamicParams,
};
use betterlite_models::prompt_spec::PromptSpec;
use betterlite_prompts::litellm_agent_resolver::LitellmAgentResolver;
use betterlite_prompts::orchestration::prompt_orchestration::{
    BoxFuture, ChatCompletionPrompt, ChatCompletionPromptRequest, CompletionFuture,
    PromptManagementBackend,
};

pub const INTEGRATION_NAME: &str = "litellm_agent";

// B4058's prompt manager over the catalog's one resolver; the orphan rule needs a type of this crate, and the dispatcher picks the error type
pub struct AgentPrompts<CompileError> {
    pub resolver: Arc<LitellmAgentResolver>,
    pub errors: PhantomData<fn() -> CompileError>,
}

impl<CompileError> PromptManagementBackend for AgentPrompts<CompileError>
where
    CompileError: Error + Send + Sync + 'static,
{
    type CompileError = CompileError;

    fn integration_name(&self) -> &'static str {
        INTEGRATION_NAME
    }

    // LiteLLMAgentModelResolver is a CustomLogger, so prompt-id detection never picks it
    fn should_run(
        &self,
        _prompt_id: Option<&str>,
        _prompt_spec: Option<&PromptSpec>,
        _dynamic_callback_params: &StandardCallbackDynamicParams,
    ) -> bool {
        false
    }

    // the resolver compiles no template, so a compile keeps the request's prompt id and nothing else
    fn compile_template<'backend>(
        &'backend self,
        request: &'backend PromptAsyncCompileRequest<'_>,
    ) -> BoxFuture<'backend, Result<PromptManagementClient, Self::CompileError>> {
        Box::pin(ready(Ok(PromptManagementClient {
            prompt_id: request.prompt_id.map(str::to_owned),
            prompt_template: Vec::new(),
            prompt_template_model: None,
            prompt_optional_params: None,
            completed_messages: None,
        })))
    }

    fn get_chat_completion_prompt<'backend>(
        &'backend self,
        request: ChatCompletionPromptRequest<'backend>,
    ) -> CompletionFuture<'backend, Self::CompileError> {
        let (model, messages, non_default_params) = self.resolver.get_chat_completion_prompt(
            request.model,
            request.messages,
            request.non_default_params,
            request.ignore_flags.model,
        );
        Box::pin(ready(Ok(ChatCompletionPrompt {
            model,
            messages,
            non_default_params,
        })))
    }

    // LiteLLM's async hook delegates to the sync one
    fn async_completion_prompt<'backend>(
        &'backend self,
        request: ChatCompletionPromptRequest<'backend>,
    ) -> CompletionFuture<'backend, Self::CompileError> {
        self.get_chat_completion_prompt(request)
    }
}
