use async_trait::async_trait;
use betterlite_core::api::prompt_hook_dispatch::hook_call::{
    AsyncPromptCallRequest, PromptCallRequest,
};
use betterlite_models::prompt_contracts::PromptManagementClient;
use betterlite_models::prompt_spec::PromptSpec;
use betterlite_prompts::orchestration::prompt_orchestration::ChatCompletionPrompt;

use super::PromptRuntime;
use super::error::PromptRuntimeError;
use crate::guardrails::callback_caps::errors::ProxyHookError;
use crate::guardrails::pre_call_hook::prompt::{PromptCompile, PromptTemplates};

// the trait's lookups are synchronous, so a writer mid-replacement reads as no registered prompt rather than blocking a worker
#[async_trait]
impl PromptTemplates for PromptRuntime {
    fn resolve_prompt_spec(
        &self,
        prompt_id: &str,
        version: Option<i64>,
        environment: Option<&str>,
    ) -> Option<PromptSpec> {
        let registry = self.registry.try_read().ok()?;
        registry.resolve_prompt_spec(prompt_id, version, environment)
    }

    fn prompt_callback(&self, spec: &PromptSpec) -> Option<PromptManagementClient> {
        let registry = self.registry.try_read().ok()?;
        registry.get_prompt_callback_for_prompt(spec)
    }

    // the spec is an owned snapshot and the registry guard is gone, so a remote fetch waits on nothing shared
    async fn compile(
        &self,
        request: PromptCompile<'_>,
    ) -> Result<ChatCompletionPrompt, ProxyHookError> {
        let PromptCompile {
            logging,
            spec,
            callback: _,
            prompt_id,
            model,
            messages,
            non_default_params,
            prompt_variables,
            prompt_label,
            prompt_version,
            request_kwargs,
        } = request;
        let compiled = async {
            let manager = self.managers.manager_for(spec, &self.registry).await?;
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
            let prompt = self.async_prompt(logging, hook).await?;
            Ok::<ChatCompletionPrompt, PromptRuntimeError>(prompt)
        };
        compiled
            .await
            .map_err(|error| ProxyHookError::Other(error.to_string()))
    }
}
