use crate::registry::mutation::prompt_registry_mutation::callbacks::PromptCallbackManager;
use betterlite_logging::registry::CallbackRegistry;
use betterlite_logging::registry::identity::{Attribute, CallbackIdentity};
use betterlite_logging::registry::phases::CallbackList;
use betterlite_logging::registry::sink::CallbackSink;
use betterlite_models::prompt_contracts::PromptManagementClient;
use betterlite_models::prompt_spec::PromptSpec;
use http::Extensions;
use indexmap::IndexMap;
use std::sync::{Arc, Mutex, PoisonError, RwLock};
use tokio::sync::OnceCell;

use crate::registry::prompt_registry_helpers::{
    default_serve_environment, get_base_prompt_id, prompt_environment_or_default,
    registry_key_for_prompt, spec_version,
};

#[derive(Debug, Default)]
pub struct InMemoryPromptRegistry {
    pub registrations: IndexMap<String, Registration>,
    pub in_memory_prompts: IndexMap<String, PromptSpec>,
    pub prompt_id_to_custom_prompt: IndexMap<String, PromptManagementClient>,
}

impl InMemoryPromptRegistry {
    #[must_use]
    pub fn resolve_prompt_spec(
        &self,
        prompt_id: &str,
        version: Option<i64>,
        environment: Option<&str>,
    ) -> Option<PromptSpec> {
        let base_prompt_id = get_base_prompt_id(prompt_id);
        let base_matches: Vec<&PromptSpec> = self
            .in_memory_prompts
            .values()
            .filter(|spec| get_base_prompt_id(&spec.prompt_id) == base_prompt_id)
            .collect();
        let resolved_environment =
            environment.map_or_else(|| default_serve_environment(&base_matches), str::to_owned);
        let mut candidates = base_matches.into_iter().filter(|spec| {
            prompt_environment_or_default(Some(spec.environment.as_str())) == resolved_environment
        });
        if let Some(requested_version) = version {
            return candidates
                .find(|spec| spec_version(spec) == requested_version)
                .cloned();
        }
        let mut selected = candidates.next()?;
        for candidate in candidates {
            if spec_version(candidate) > spec_version(selected) {
                selected = candidate;
            }
        }
        Some(selected.clone())
    }

    #[must_use]
    pub fn get_prompt_callback_for_prompt(
        &self,
        prompt: &PromptSpec,
    ) -> Option<PromptManagementClient> {
        let registry_key = registry_key_for_prompt(prompt);
        let callback = self.prompt_id_to_custom_prompt.get(&registry_key)?;
        Some(callback.clone())
    }

    #[must_use]
    pub fn has_config_prompt(&self, base_prompt_id: &str) -> bool {
        self.in_memory_prompts.values().any(|spec| {
            get_base_prompt_id(&spec.prompt_id) == base_prompt_id
                && spec.prompt_info.prompt_type == "config"
        })
    }
}

// The server supplies the concrete manager type. Keep its lazy slot with the registration
// so removal drops it as soon as the last in-flight snapshot is released.
#[derive(Clone, Debug, Default)]
pub struct Registration {
    managers: Arc<Mutex<Extensions>>,
}

impl Registration {
    #[must_use]
    pub fn manager_slot<Manager: Send + Sync + 'static>(&self) -> Arc<OnceCell<Manager>> {
        Arc::clone(
            self.managers
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .get_or_insert_default::<Arc<OnceCell<Manager>>>(),
        )
    }
}

const PROMPT_CALLBACK_CLASS: &str = "CustomPromptManagement";

pub struct RegistryPromptCallbacks {
    pub registry: Arc<RwLock<CallbackRegistry>>,
}

#[must_use]
pub fn callback_identity(callback: &PromptManagementClient) -> CallbackIdentity {
    let mut attributes = IndexMap::new();
    if let Some(prompt_id) = &callback.prompt_id {
        attributes.insert("prompt_id".to_owned(), Attribute::Text(prompt_id.clone()));
    }
    if let Some(model) = &callback.prompt_template_model {
        attributes.insert(
            "prompt_template_model".to_owned(),
            Attribute::Text(model.clone()),
        );
    }
    CallbackIdentity {
        class_name: PROMPT_CALLBACK_CLASS.to_owned(),
        attributes,
    }
}

impl PromptCallbackManager for RegistryPromptCallbacks {
    fn add_litellm_callback(&mut self, callback: &PromptManagementClient) {
        let identity = callback_identity(callback);
        let mut registry = self
            .registry
            .write()
            .unwrap_or_else(PoisonError::into_inner);
        tracing::debug!("registered prompt callback");
        let _outcome = registry.register(identity, CallbackSink::Tracing, CallbackList::Callbacks);
    }

    fn remove_callback_from_all_lists(&mut self, callback: &PromptManagementClient) {
        let identity = callback_identity(callback);
        let mut registry = self
            .registry
            .write()
            .unwrap_or_else(PoisonError::into_inner);
        tracing::debug!("removed prompt callback");
        for list in [
            CallbackList::Callbacks,
            CallbackList::Success,
            CallbackList::Failure,
        ] {
            let _removed = registry.remove_from_list(&identity, list);
        }
    }
}

mod tests;
