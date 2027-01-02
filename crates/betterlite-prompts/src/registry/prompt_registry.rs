use crate::registry::mutation::prompt_registry_mutation::callbacks::PromptCallbackManager;
use betterlite_logging::registry::CallbackRegistry;
use betterlite_logging::registry::identity::{Attribute, CallbackIdentity};
use betterlite_logging::registry::phases::CallbackList;
use betterlite_logging::registry::sink::CallbackSink;
use betterlite_models::decisions::Json;
use betterlite_models::generic_prompt_api::initializer::DEFAULT_TIMEOUT_SECONDS;
use betterlite_models::prompt_contracts::PromptManagementClient;
use betterlite_models::prompt_spec::{PromptLiteLLMParams, PromptSpec};
use http::Extensions;
use indexmap::IndexMap;
use std::sync::{Arc, Mutex, PoisonError, RwLock, Weak};
use tokio::sync::OnceCell;
use url::Url;

use crate::dotprompt_compilation::global::GlobalPromptDirectory;
use crate::dotprompt_compilation::init::factory::{DotpromptInitializerError, prompt_initializer};
use crate::dotprompt_compilation::init::manager::DotpromptManager;
use crate::registry::prompt_registry_helpers::{
    default_serve_environment, get_base_prompt_id, prompt_environment_or_default,
    registry_key_for_prompt, spec_version,
};

#[derive(Debug, Default)]
pub struct InMemoryPromptRegistry {
    pub callbacks: Weak<RwLock<CallbackRegistry>>,
    pub registrations: IndexMap<String, Registration>,
    pub in_memory_prompts: IndexMap<String, PromptSpec>,
    pub prompt_id_to_custom_prompt: IndexMap<String, PromptManagementClient>,
}

impl InMemoryPromptRegistry {
    pub(crate) fn notify_registration(
        &self,
        key: &str,
        spec: &PromptSpec,
        client: &PromptManagementClient,
        fallback: &mut dyn PromptCallbackManager,
    ) {
        if let Some(registry) = self.callbacks.upgrade() {
            let identity = registration_identity(key, spec, client);
            RegistryPromptCallbacks { registry }.add(identity);
        } else {
            fallback.add_litellm_callback(client);
        }
    }

    pub(crate) fn unregister(&mut self, key: &str, fallback: &mut dyn PromptCallbackManager) {
        self.registrations.shift_remove(key);
        let spec = self.in_memory_prompts.shift_remove(key);
        let Some(client) = self.prompt_id_to_custom_prompt.shift_remove(key) else {
            return;
        };
        if let (Some(registry), Some(prompt)) = (self.callbacks.upgrade(), spec) {
            let identity = registration_identity(key, &prompt, &client);
            RegistryPromptCallbacks { registry }.remove(&identity);
        } else {
            fallback.remove_callback_from_all_lists(&client);
        }
    }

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

// In-flight snapshots keep the manager alive after the registry removes this registration.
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

pub fn registered_dotprompt(
    spec: &PromptSpec,
    directory: Option<String>,
) -> Result<DotpromptManager, DotpromptInitializerError> {
    prompt_initializer(
        &spec.litellm_params,
        spec,
        &GlobalPromptDirectory(Arc::new(Mutex::new(directory))),
    )
}

pub const PROMPT_CALLBACK_CLASS: &str = "CustomPromptManagement";

pub struct RegistryPromptCallbacks {
    pub registry: Arc<RwLock<CallbackRegistry>>,
}

// Private attributes identify the admitted owner without participating in CallbackIdentity::key.
pub const REGISTRY_KEY: &str = "_registry_key";

fn registration_identity(
    key: &str,
    spec: &PromptSpec,
    client: &PromptManagementClient,
) -> CallbackIdentity {
    let mut identity = callback_identity(client);
    let params = &spec.litellm_params;
    let attributes = &mut identity.attributes;
    attributes.insert(
        "prompt_integration".to_owned(),
        Attribute::Text(params.prompt_integration.clone()),
    );
    if params.prompt_integration == "dotprompt"
        && let Some(Json::Text(file)) = params.extra.get("prompt_file")
    {
        attributes.insert("prompt_file".to_owned(), Attribute::Text(file.clone()));
    }
    if params.prompt_integration == "generic_prompt_management" {
        generic_attributes(params, attributes);
    }
    identity
        .attributes
        .insert(REGISTRY_KEY.to_owned(), Attribute::Text(key.to_owned()));
    identity
}

fn generic_attributes(params: &PromptLiteLLMParams, attributes: &mut IndexMap<String, Attribute>) {
    attributes.insert(
        "ignore_prompt_manager_model".to_owned(),
        Attribute::Flag(params.ignore_model),
    );
    attributes.insert(
        "ignore_prompt_manager_optional_params".to_owned(),
        Attribute::Flag(params.ignore_optional_params),
    );
    if let Some(base) = &params.api_base
        && let Ok(endpoint) = Url::parse(base)
    {
        let origin = endpoint.origin().ascii_serialization();
        let path = endpoint.path().trim_end_matches('/');
        attributes.insert(
            "api_base".to_owned(),
            Attribute::Text(format!("{origin}{path}")),
        );
    }
    let seconds = if let Some(Json::Number(number)) = params.extra.get("timeout") {
        number.to_string()
    } else {
        DEFAULT_TIMEOUT_SECONDS.to_string()
    };
    attributes.insert("timeout".to_owned(), Attribute::Text(seconds));
}

fn callback_identity(callback: &PromptManagementClient) -> CallbackIdentity {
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

impl RegistryPromptCallbacks {
    fn add(&self, identity: CallbackIdentity) {
        let mut registry = self
            .registry
            .write()
            .unwrap_or_else(PoisonError::into_inner);
        tracing::debug!("registered prompt callback");
        let _outcome = registry.register(identity, CallbackSink::Tracing, CallbackList::Callbacks);
    }

    fn remove(&self, identity: &CallbackIdentity) {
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
            if registry.list_identities(list).contains(identity) {
                let _removed = registry.remove_from_list(identity, list);
            }
        }
    }
}

impl PromptCallbackManager for RegistryPromptCallbacks {
    fn add_litellm_callback(&mut self, callback: &PromptManagementClient) {
        self.add(callback_identity(callback));
    }

    fn remove_callback_from_all_lists(&mut self, callback: &PromptManagementClient) {
        let identity = callback_identity(callback);
        // Callers holding just a client can remove its unique registered instance.
        let registry = self.registry.read().unwrap_or_else(PoisonError::into_inner);
        let mut matches = registry
            .list_identities(CallbackList::Callbacks)
            .iter()
            .filter(|entry| {
                entry.class_name == PROMPT_CALLBACK_CLASS
                    && entry.attributes.contains_key(REGISTRY_KEY)
                    && entry.attributes.get("prompt_id") == identity.attributes.get("prompt_id")
                    && entry.attributes.get("prompt_template_model")
                        == identity.attributes.get("prompt_template_model")
            });
        let registered = matches.next().cloned().filter(|_| matches.next().is_none());
        drop(registry);
        self.remove(registered.as_ref().unwrap_or(&identity));
    }
}

mod tests;
