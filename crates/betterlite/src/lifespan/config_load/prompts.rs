use std::path::Path;
use std::sync::Arc;

use betterlite_config::types::Config;
use betterlite_logging::registry::CallbackRegistry;
use betterlite_logging::registry::identity::{Attribute, CallbackIdentity};
use betterlite_logging::registry::phases::CallbackList;
use betterlite_logging::registry::sink::CallbackSink;
use betterlite_models::prompt_contracts::PromptManagementClient;
use betterlite_prompts::registry::mutation::prompt_registry_mutation::callbacks::PromptCallbackManager;
use betterlite_prompts::registry::prompt_registry::InMemoryPromptRegistry;
use betterlite_prompts::startup_init::init::init_prompts;
use indexmap::IndexMap;
use tokio::sync::{Mutex, RwLock, RwLockWriteGuard};

use super::error::ConfigLoadError;
use crate::db_object_sync::prompts::Prompts;

const PROMPT_CALLBACK_CLASS: &str = "CustomPromptManagement";

pub struct RegistryPromptCallbacks {
    pub registry: Arc<RwLock<CallbackRegistry>>,
}

fn lock_registry<'registry>(
    registry: &'registry Arc<RwLock<CallbackRegistry>>,
    operation: &str,
) -> Option<RwLockWriteGuard<'registry, CallbackRegistry>> {
    match registry.try_write() {
        Ok(guard) => Some(guard),
        Err(error) => {
            tracing::error!(
                error = ?error,
                operation = %operation,
                "the prompt callback registry operation was skipped because its lock is busy"
            );
            None
        }
    }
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

impl PromptCallbackManager for RegistryPromptCallbacks {
    fn add_litellm_callback(&mut self, callback: &PromptManagementClient) {
        let Some(mut registry) = lock_registry(&self.registry, "adding a prompt callback") else {
            return;
        };
        let identity = callback_identity(callback);
        let _outcome = registry.register(identity, CallbackSink::Tracing, CallbackList::Callbacks);
    }

    fn remove_callback_from_all_lists(&mut self, callback: &PromptManagementClient) {
        let Some(mut registry) = lock_registry(&self.registry, "removing a prompt callback") else {
            return;
        };
        let identity = callback_identity(callback);
        for list in [
            CallbackList::Callbacks,
            CallbackList::Success,
            CallbackList::Failure,
        ] {
            let _removed = registry.remove_from_list(&identity, list);
        }
    }
}

pub async fn load_prompts(
    config: &Config,
    config_file_path: Option<&Path>,
    callbacks: Arc<RwLock<CallbackRegistry>>,
) -> Result<Prompts, ConfigLoadError> {
    let registry = Arc::new(RwLock::new(InMemoryPromptRegistry::default()));
    let manager = RegistryPromptCallbacks {
        registry: callbacks,
    };
    let prompt_callbacks: Arc<Mutex<dyn PromptCallbackManager + Send>> =
        Arc::new(Mutex::new(manager));
    let entries = &config.sections.prompts.prompts;
    if !entries.is_empty() {
        let mut inner = registry.write().await;
        let mut callback_manager = prompt_callbacks.lock().await;
        init_prompts(
            &mut inner,
            entries,
            config_file_path,
            &mut *callback_manager,
        )
        .map_err(|source| ConfigLoadError::Prompts(Box::new(source)))?;
    }
    Ok(Prompts {
        registry,
        callbacks: prompt_callbacks,
    })
}
