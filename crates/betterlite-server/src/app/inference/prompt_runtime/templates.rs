use super::{Hook, PromptRuntime};
use crate::guardrails::pre_call_hook::prompt::{PromptCompile, PromptTemplates, ResolvedPrompt};
use async_trait::async_trait;
use betterlite_core::api::prompt_hook_dispatch::hook_call::{
    AsyncPromptCallRequest, PromptCallRequest,
};
use betterlite_core::api::responses_provider_selection::prompting::PromptManagerError;
use betterlite_prompts::orchestration::prompt_orchestration::ChatCompletionPrompt;
use betterlite_prompts::registry::prompt_registry_helpers::registry_key_for_prompt;

#[async_trait]
impl PromptTemplates for PromptRuntime {
    async fn resolve_prompt(
        &self,
        prompt_id: &str,
        version: Option<i64>,
        environment: Option<&str>,
    ) -> Option<ResolvedPrompt> {
        let registry = self.registry.read().await;
        let spec = registry.resolve_prompt_spec(prompt_id, version, environment)?;
        let key = registry_key_for_prompt(&spec);
        let registration = registry.registrations.get(&key).cloned();
        Some(ResolvedPrompt { spec, registration })
    }

    // the spec is an owned snapshot and the registry guard is gone, so a remote fetch waits on nothing shared
    async fn compile(
        &self,
        request: PromptCompile<'_>,
    ) -> Result<ChatCompletionPrompt, PromptManagerError> {
        let PromptCompile {
            logging,
            spec,
            registration,
            prompt_id,
            model,
            messages,
            non_default_params,
            prompt_variables,
            prompt_label,
            prompt_version,
            request_kwargs,
        } = request;
        let manager = self.managers.manager_for(spec, registration).await?;
        let call = PromptCallRequest {
            model,
            messages: &messages,
            non_default_params: &non_default_params,
            prompt_variables,
            prompt_id,
            prompt_spec: Some(spec),
            manager: Some(manager),
            prompt_label,
            prompt_version,
            request_kwargs: Some(request_kwargs),
            injected_for_every_deployment: true,
        };
        let hook = AsyncPromptCallRequest { call, tools: None };
        self.dispatch(logging, Hook::Async(hook))
            .await
            .map_err(PromptManagerError::from)
    }
}
