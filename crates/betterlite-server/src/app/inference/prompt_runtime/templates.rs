use super::pre_call::Selected;
use crate::app::callbacks::catalog::prompt_factory::FactoryManager;
use async_trait::async_trait;
use betterlite_core::api::prompt_hook_dispatch::CompatibleLoggerFactory as _;
use betterlite_core::api::prompt_hook_dispatch::hook_call::{
    AsyncPromptCallRequest, PromptCallRequest,
};
use betterlite_models::prompt_contracts::PromptManagementClient;
use betterlite_models::prompt_spec::PromptSpec;
use betterlite_prompts::orchestration::prompt_orchestration::ChatCompletionPrompt;
use opentelemetry::Context;

use super::error::status;
use super::{Hook, PromptRuntime};
use crate::guardrails::callback_caps::errors::ProxyHookError;
use crate::guardrails::pre_call_hook::prompt::{PromptCompile, PromptTemplates};
use betterlite_core::api::responses_provider_selection::prompting::PromptRuntimeError;

#[async_trait]
impl PromptTemplates for PromptRuntime {
    fn resolve_prompt_spec(
        &self,
        prompt_id: &str,
        version: Option<i64>,
        environment: Option<&str>,
    ) -> Option<PromptSpec> {
        if let Some(snapshot) = Context::current().get::<Selected>() {
            return snapshot.spec.clone();
        }
        let registry = self.registry.try_read().ok()?;
        registry.resolve_prompt_spec(prompt_id, version, environment)
    }

    fn prompt_callback(&self, spec: &PromptSpec) -> Option<PromptManagementClient> {
        if let Some(snapshot) = Context::current().get::<Selected>() {
            return snapshot.callback.clone();
        }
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
            callback,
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
            let manager = self.explicit_manager(spec, callback).await?;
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
            let prompt = self.dispatch(logging, Hook::Async(hook)).await?;
            Ok::<ChatCompletionPrompt, PromptRuntimeError>(prompt)
        };
        compiled.await.map_err(|error| ProxyHookError::Provider {
            status: status(&error),
            message: error.to_string(),
        })
    }
}

impl PromptRuntime {
    pub(super) async fn explicit_manager(
        &self,
        spec: &PromptSpec,
        callback: &PromptManagementClient,
    ) -> Result<FactoryManager, PromptRuntimeError> {
        let params = &spec.litellm_params;
        // A registered id without a local override uses the same lazy directory as the configured callback.
        if params.prompt_integration == "dotprompt"
            && callback.prompt_id.is_some()
            && params.dotprompt_content.is_none()
            && ["prompt_data", "prompt_file", "prompt_directory"]
                .iter()
                .all(|key| !params.extra.contains_key(*key))
            && let Some(manager) = self.factory.init("dotprompt")
        {
            return Ok(manager);
        }
        self.managers.manager_for(spec, &self.registry).await
    }
}
