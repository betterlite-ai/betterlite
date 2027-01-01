use super::directory::registered_dotprompt;
use super::transport::GenericPromptTransport;
use crate::app::callbacks::catalog::prompt_factory::FactoryManager;
use crate::app::callbacks::catalog::prompt_factory::gitlab_transport::SharedGitLabTransport;
use crate::app::callbacks::catalog::prompt_factory::widened::Widened;
use betterlite_core::api::responses_provider_selection::prompting::PromptRuntimeError;
use betterlite_http::proxy::ProxiedClient;
use betterlite_models::generic_prompt_api::initializer::prompt_initializer as generic_initializer;
use betterlite_models::prompt_spec::PromptSpec;
use betterlite_prompts::bitbucket::initializer::prompt_initializer as bitbucket_initializer;
use betterlite_prompts::gitlab_prompt_compiler::init::factory::prompt_initializer as gitlab_initializer;
use betterlite_prompts::registry::mutation::prompt_registry_mutation::initializers::{
    PromptBackend, prompt_initializer,
};
use betterlite_prompts::registry::prompt_registry::Registration;
use std::sync::Arc;

// LiteLLM keeps one live manager per registered prompt; old slots live until the last in-flight call finishes
pub struct SpecManagers {
    pub http: ProxiedClient,
    pub directory: Option<String>,
}

impl SpecManagers {
    pub async fn manager_for(
        &self,
        spec: &PromptSpec,
        registration: &Registration,
    ) -> Result<FactoryManager, PromptRuntimeError> {
        let slot = registration.manager_slot::<FactoryManager>();
        let manager = slot.get_or_try_init(|| self.build(spec)).await?;
        Ok(Arc::clone(manager))
    }

    async fn build(&self, spec: &PromptSpec) -> Result<FactoryManager, PromptRuntimeError> {
        let params = &spec.litellm_params;
        let integration = params.prompt_integration.as_str();
        let backend = prompt_initializer(integration)
            .ok_or_else(|| PromptRuntimeError::UnknownIntegration(integration.to_owned()))?;
        let manager: FactoryManager = match backend {
            PromptBackend::DotPrompt => Arc::new(Widened {
                backend: registered_dotprompt(self.directory.as_deref(), spec)?,
            }),
            PromptBackend::Bitbucket => Arc::new(Widened {
                backend: bitbucket_initializer(params, spec, self.http.clone())?,
            }),
            PromptBackend::Gitlab => {
                let transport = SharedGitLabTransport {
                    client: self.http.clone(),
                };
                Arc::new(Widened {
                    backend: gitlab_initializer(params, spec, transport).await?,
                })
            }
            PromptBackend::GenericPromptManagement => {
                let transport = GenericPromptTransport {
                    client: self.http.clone(),
                };
                Arc::new(Widened {
                    backend: generic_initializer(params, spec, transport)?,
                })
            }
        };
        Ok(manager)
    }
}
