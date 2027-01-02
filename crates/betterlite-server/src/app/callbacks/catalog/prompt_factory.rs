pub mod gitlab_transport;
pub mod humanloop;
pub mod langfuse;
pub mod managers;
mod tests;
pub mod widened;

use std::collections::BTreeMap;
use std::error::Error;
use std::future::ready;
use std::marker::PhantomData;
use std::sync::{Arc, Mutex, PoisonError};

use betterlite_config::sections::prompt_repositories;
use betterlite_config::types::Config;
use betterlite_core::api::prompt_hook_dispatch::{CompatibleLoggerFactory, PromptManager};
use betterlite_http::proxy::ProxiedClient;
use betterlite_logging::registry::catalog::CatalogInputs;
use betterlite_models::prompt_contracts::{
    PromptAsyncCompileRequest, PromptManagementClient, StandardCallbackDynamicParams,
};
use betterlite_models::prompt_spec::PromptSpec;
use betterlite_prompts::litellm_agent_resolver::LitellmAgentResolver;
use betterlite_prompts::orchestration::prompt_orchestration::{
    BoxFuture, ChatCompletionPrompt, ChatCompletionPromptRequest, CompletionFuture,
    PromptManagementBackend,
};
use betterlite_router::prompt_dispatch::known_callbacks::KNOWN_CALLBACKS;
use betterlite_secret_managers::secret_lookup::live::LiveSecrets;

use super::INIT_ERROR;
use crate::state::shared::Shared;
use betterlite_core::api::responses_provider_selection::prompting::PromptFactoryError;

pub const INTEGRATION_NAME: &str = "litellm_agent";

pub type FactoryManager = Arc<dyn PromptManager<PromptFactoryError> + Send + Sync>;

// the callback names _init_custom_logger_compatible_class answers with a prompt manager
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, strum::EnumString)]
#[strum(serialize_all = "snake_case")]
pub enum PromptArm {
    LitellmAgent,
    Dotprompt,
    Gitlab,
    Bitbucket,
    Humanloop,
    Langfuse,
    AnthropicCacheControlHook,
}

impl PromptArm {
    // get_custom_loggers_for_type(CustomPromptManagement): Humanloop, Langfuse and the agent resolver are plain CustomLoggers
    pub(crate) const fn custom_prompt_management(self) -> bool {
        match self {
            Self::Dotprompt | Self::Gitlab | Self::Bitbucket | Self::AnthropicCacheControlHook => {
                true
            }
            Self::LitellmAgent | Self::Humanloop | Self::Langfuse => false,
        }
    }
}

// LiteLLM's _in_memory_loggers for the prompt names: an arm builds once and every later init returns that instance
pub struct PromptLoggerFactory {
    // B8655's one resolver, the instance CallbackLoggers answers litellm_agent with
    agent: Arc<LitellmAgentResolver>,
    // the Langfuse arm builds from the inputs the logger catalog gets, as the catalog's own langfuse arm does
    catalog_inputs: CatalogInputs,
    repositories: prompt_repositories::Settings,
    http: ProxiedClient,
    environment: BTreeMap<String, String>,
    live_secrets: LiveSecrets,
    // litellm_settings.global_prompt_directory, which the dotprompt arm reads only when it first renders
    prompt_directory: Option<String>,
    built: Mutex<BTreeMap<PromptArm, FactoryManager>>,
}

impl PromptLoggerFactory {
    #[must_use]
    pub fn new(
        config: &Config,
        shared: &Shared,
        agent: Arc<LitellmAgentResolver>,
        catalog_inputs: CatalogInputs,
    ) -> Self {
        let prompt_directory = config
            .sections
            .prompt_runtime
            .global_prompt_directory
            .clone();
        // proxy_server.py logs that the setting applied, never the path
        if prompt_directory.is_some() {
            tracing::info!("the global prompt directory is set");
        }
        Self {
            agent,
            catalog_inputs,
            repositories: config.sections.prompt_repositories.clone(),
            http: shared.http.clone(),
            environment: shared.environment.clone(),
            live_secrets: shared.live_secrets.clone(),
            prompt_directory,
            built: Mutex::new(BTreeMap::new()),
        }
    }

    // the prompt managers of a callbacks list in its order, each once, as LiteLLM's registered CustomPromptManagement loggers
    #[must_use]
    pub fn configured(&self, names: &[String]) -> Vec<FactoryManager> {
        let mut managers: Vec<FactoryManager> = Vec::new();
        for name in names {
            let Ok(arm) = PromptArm::try_from(name.as_str()) else {
                continue;
            };
            if !arm.custom_prompt_management() {
                continue;
            }
            let Some(manager) = self.init(name) else {
                continue;
            };
            if !managers.iter().any(|known| Arc::ptr_eq(known, &manager)) {
                managers.push(manager);
            }
        }
        managers
    }
}

impl CompatibleLoggerFactory<PromptFactoryError> for PromptLoggerFactory {
    fn known_callbacks(&self) -> &[&'static str] {
        &KNOWN_CALLBACKS
    }

    // a failed arm caches nothing, so the next init tries again and logs again, as LiteLLM's except branch does
    fn init(&self, name: &str) -> Option<FactoryManager> {
        let arm = PromptArm::try_from(name).ok()?;
        let mut built = self.built.lock().unwrap_or_else(PoisonError::into_inner);
        if let Some(manager) = built.get(&arm) {
            return Some(Arc::clone(manager));
        }
        let manager = managers::build(self, arm)
            .inspect_err(|error| tracing::error!("{INIT_ERROR}: {error}"))
            .ok()?;
        built.insert(arm, Arc::clone(&manager));
        Some(manager)
    }
}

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
        PromptManagementBackend::get_chat_completion_prompt(self, request)
    }
}
