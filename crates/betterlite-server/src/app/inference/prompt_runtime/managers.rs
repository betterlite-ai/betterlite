use std::collections::{BTreeMap, BTreeSet};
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
use betterlite_prompts::registry::prompt_registry::InMemoryPromptRegistry;
use betterlite_prompts::registry::prompt_registry_helpers::registry_key_for_prompt;
use sha2::digest::Output;
use sha2::{Digest as _, Sha256};
use tokio::sync::{OnceCell, RwLock};

use super::error::PromptRuntimeError;
use super::transport::GenericPromptTransport;
use crate::app::callbacks::catalog::prompt_factory::FactoryManager;
use crate::app::callbacks::catalog::prompt_factory::gitlab_transport::SharedGitLabTransport;
use crate::app::callbacks::catalog::prompt_factory::widened::Widened;

type SpecKey = (String, Option<i64>);
type ManagerSlot = Arc<OnceCell<FactoryManager>>;
type CachedManagers = BTreeMap<SpecKey, (Output<Sha256>, ManagerSlot)>;

// LiteLLM keeps one live manager per registered prompt; a create, update, patch or poll that changes its params gets a new one
pub struct SpecManagers {
    pub http: ProxiedClient,
    pub built: Mutex<CachedManagers>,
}

impl SpecManagers {
    pub async fn manager_for(
        &self,
        spec: &PromptSpec,
        registry: &RwLock<InMemoryPromptRegistry>,
    ) -> Result<FactoryManager, PromptRuntimeError> {
        let key = (registry_key_for_prompt(spec), spec.version);
        // the params carry the api key, so only their digest is kept
        let stamp = Sha256::digest(serde_json::to_vec(&spec.litellm_params)?);
        let slot = self.slot(key, stamp, registry);
        let manager = slot.get_or_try_init(|| self.build(spec)).await?;
        Ok(Arc::clone(manager))
    }

    fn slot(
        &self,
        key: SpecKey,
        stamp: Output<Sha256>,
        registry: &RwLock<InMemoryPromptRegistry>,
    ) -> ManagerSlot {
        let mut built = self.built.lock().unwrap_or_else(PoisonError::into_inner);
        if let Some((known, slot)) = built.get(&key)
            && *known == stamp
        {
            return Arc::clone(slot);
        }
        // Retire removed credentials on a miss. Never block a management write or hold either lock during initialization.
        if let Ok(live) = registry.try_read() {
            Self::forget_removed(&mut built, &live);
        }
        let slot = Arc::new(OnceCell::new());
        built.insert(key, (stamp, Arc::clone(&slot)));
        slot
    }

    fn forget_removed(built: &mut CachedManagers, registry: &InMemoryPromptRegistry) {
        let live: BTreeSet<SpecKey> = registry
            .in_memory_prompts
            .values()
            .map(|spec| (registry_key_for_prompt(spec), spec.version))
            .collect();
        built.retain(|key, _| live.contains(key));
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
