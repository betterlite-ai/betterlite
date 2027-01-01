use std::collections::BTreeMap;
use std::sync::{Arc, Mutex, PoisonError};

use betterlite_http::proxy::ProxiedClient;
use betterlite_models::generic_prompt_api::initializer::prompt_initializer as generic_initializer;
use betterlite_models::prompt_spec::PromptSpec;
use betterlite_prompts::bitbucket::initializer::prompt_initializer as bitbucket_initializer;
use betterlite_prompts::gitlab_prompt_compiler::init::factory::prompt_initializer as gitlab_initializer;
use betterlite_prompts::registry::mutation::prompt_registry_mutation::initializers::{
    PromptBackend, prompt_initializer,
};
use betterlite_prompts::registry::prompt_registry::InMemoryPromptRegistry;
use betterlite_prompts::registry::prompt_registry_helpers::registry_key_for_prompt;
use secrecy::ExposeSecret as _;
use subtle::ConstantTimeEq as _;
use tokio::sync::{OnceCell, RwLock};

use super::directory::registered_dotprompt;
use super::transport::GenericPromptTransport;
use crate::app::callbacks::catalog::prompt_factory::FactoryManager;
use crate::app::callbacks::catalog::prompt_factory::gitlab_transport::SharedGitLabTransport;
use crate::app::callbacks::catalog::prompt_factory::widened::Widened;
use betterlite_core::api::responses_provider_selection::prompting::PromptRuntimeError;

type SpecKey = (String, Option<i64>);
type ManagerSlot = Arc<OnceCell<FactoryManager>>;
type CachedManagers = BTreeMap<SpecKey, (PromptSpec, ManagerSlot)>;

// A DB registration carries both the creation time and the revision returned by the last write.
// Config registrations have no timestamps. Compare their typed fields without serializing secrets.
fn same_registration(known: &PromptSpec, requested: &PromptSpec) -> bool {
    let (left, right) = (&known.litellm_params, &requested.litellm_params);
    let same_credentials = match (&left.api_key, &right.api_key) {
        (None, None) => true,
        (Some(old), Some(new)) => bool::from(
            old.expose_secret()
                .as_bytes()
                .ct_eq(new.expose_secret().as_bytes()),
        ),
        (None, Some(_)) | (Some(_), None) => false,
    };
    same_credentials
        && known.created_at == requested.created_at
        && known.updated_at == requested.updated_at
        && known.created_by == requested.created_by
        && known.prompt_info == requested.prompt_info
        && left.prompt_integration == right.prompt_integration
        && left.prompt_id == right.prompt_id
        && left.extra == right.extra
        && left.dotprompt_content == right.dotprompt_content
        && left.provider_specific_query_params == right.provider_specific_query_params
        && left.api_base == right.api_base
        && left.ignore_optional_params == right.ignore_optional_params
        && left.ignore_model == right.ignore_model
}

// LiteLLM keeps one live manager per registered prompt; old slots live until the last in-flight call finishes
pub struct SpecManagers {
    pub http: ProxiedClient,
    pub directory: Option<String>,
    pub built: Mutex<CachedManagers>,
}

impl SpecManagers {
    pub async fn manager_for(
        &self,
        spec: &PromptSpec,
        registry: &RwLock<InMemoryPromptRegistry>,
    ) -> Result<FactoryManager, PromptRuntimeError> {
        let slot = self.slot(spec, registry);
        let manager = slot.get_or_try_init(|| self.build(spec)).await?;
        Ok(Arc::clone(manager))
    }

    fn slot(&self, spec: &PromptSpec, registry: &RwLock<InMemoryPromptRegistry>) -> ManagerSlot {
        let key = (registry_key_for_prompt(spec), spec.version);
        let mut built = self.built.lock().unwrap_or_else(PoisonError::into_inner);
        if let Some((known, slot)) = built.get(&key)
            && same_registration(known, spec)
        {
            return Arc::clone(slot);
        }
        let slot = Arc::new(OnceCell::new());
        if let Ok(live) = registry.try_read() {
            built.retain(|(name, version), _| {
                live.in_memory_prompts
                    .get(name)
                    .is_some_and(|entry| entry.version == *version)
            });
            // An earlier snapshot may still compile after a write. Never let it displace the newer registration.
            if let Some(current) = live.in_memory_prompts.get(&key.0)
                && !same_registration(current, spec)
            {
                return slot;
            }
        }
        built.insert(key, (spec.clone(), Arc::clone(&slot)));
        slot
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
