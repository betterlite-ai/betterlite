use std::path::Path;
use std::sync::{Arc, RwLock};

use betterlite_config::types::Config;
use betterlite_logging::registry::CallbackRegistry;
use betterlite_prompts::registry::mutation::prompt_registry_mutation::callbacks::PromptCallbackManager;
use betterlite_prompts::registry::prompt_registry::{
    InMemoryPromptRegistry, RegistryPromptCallbacks,
};
use betterlite_prompts::startup_init::init::init_prompts;
use indexmap::IndexMap;
use tokio::sync::{Mutex, RwLock as AsyncRwLock};

use super::error::ConfigLoadError;
use crate::db_object_sync::prompts::Prompts;

pub async fn load_prompts(
    config: &Config,
    config_file_path: Option<&Path>,
    callbacks: Arc<RwLock<CallbackRegistry>>,
) -> Result<Prompts, ConfigLoadError> {
    let registry = Arc::new(AsyncRwLock::new(InMemoryPromptRegistry {
        callbacks: Arc::downgrade(&callbacks),
        registrations: IndexMap::new(),
        in_memory_prompts: IndexMap::new(),
        prompt_id_to_custom_prompt: IndexMap::new(),
    }));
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
