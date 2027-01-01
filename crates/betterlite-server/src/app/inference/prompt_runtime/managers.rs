use std::collections::BTreeMap;
use std::sync::{Arc, Mutex, PoisonError};

use betterlite_http::proxy::ProxiedClient;
use betterlite_models::generic_prompt_api::initializer::prompt_initializer as generic_initializer;
use betterlite_models::prompt_spec::PromptSpec;
use betterlite_prompts::bitbucket::initializer::prompt_initializer as bitbucket_initializer;
use betterlite_prompts::dotprompt_compilation::global::GlobalPromptDirectory;
use betterlite_prompts::dotprompt_compilation::init::factory::prompt_initializer as dotprompt_initializer;
use betterlite_prompts::gitlab_prompt_compiler::init::factory::prompt_initializer as gitlab_initializer;
use betterlite_prompts::registry::mutation::prompt_registry_mutation::initializers::{
    PromptBackend, prompt_initializer,
};
use betterlite_prompts::registry::prompt_registry_helpers::registry_key_for_prompt;
use chrono::{DateTime, Utc};

use super::error::PromptRuntimeError;
use super::transport::GenericPromptTransport;
use crate::app::callbacks::catalog::prompt_factory::FactoryManager;
use crate::app::callbacks::catalog::prompt_factory::gitlab_transport::SharedGitLabTransport;
use crate::app::callbacks::catalog::prompt_factory::widened::Widened;

type SpecKey = (String, Option<i64>);
type SpecStamp = (Option<DateTime<Utc>>, Option<DateTime<Utc>>);

// LiteLLM keeps one live manager per registered prompt; a create, update or poll stamps a new spec and gets a new one
pub struct SpecManagers {
    pub http: ProxiedClient,
    pub built: Mutex<BTreeMap<SpecKey, (SpecStamp, FactoryManager)>>,
}

impl SpecManagers {
    pub async fn manager_for(
        &self,
        spec: &PromptSpec,
    ) -> Result<FactoryManager, PromptRuntimeError> {
        let key = (registry_key_for_prompt(spec), spec.version);
        let stamp = (spec.created_at, spec.updated_at);
        if let Some(manager) = self.current(&key, stamp) {
            return Ok(manager);
        }
        // the GitLab build fetches, so the map lock is never held across it
        let manager = self.build(spec).await?;
        let mut built = self.built.lock().unwrap_or_else(PoisonError::into_inner);
        match built.get(&key) {
            Some((known, raced)) if *known == stamp => Ok(Arc::clone(raced)),
            Some(_) | None => {
                built.insert(key, (stamp, Arc::clone(&manager)));
                Ok(manager)
            }
        }
    }

    fn current(&self, key: &SpecKey, stamp: SpecStamp) -> Option<FactoryManager> {
        let built = self.built.lock().unwrap_or_else(PoisonError::into_inner);
        let (known, manager) = built.get(key)?;
        (*known == stamp).then(|| Arc::clone(manager))
    }

    async fn build(&self, spec: &PromptSpec) -> Result<FactoryManager, PromptRuntimeError> {
        let params = &spec.litellm_params;
        let integration = params.prompt_integration.as_str();
        let backend = prompt_initializer(integration)
            .ok_or_else(|| PromptRuntimeError::UnknownIntegration(integration.to_owned()))?;
        let manager: FactoryManager = match backend {
            // GlobalPromptDirectory's cell is crate-private, and a registered prompt names its own file or data
            PromptBackend::DotPrompt => Arc::new(Widened {
                backend: dotprompt_initializer(params, spec, &GlobalPromptDirectory::default())?,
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
