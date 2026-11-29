use std::collections::BTreeSet;
use std::sync::Arc;

use betterlite_models::prompt_spec::PromptSpec;
use betterlite_prompts::registry::mutation::prompt_registry_mutation::callbacks::PromptCallbackManager;
use betterlite_prompts::registry::mutation::prompt_registry_mutation::methods::PromptRegistryMutation as _;
use betterlite_prompts::registry::prompt_endpoint_contracts::rows::PromptRow;
use betterlite_prompts::registry::prompt_endpoint_contracts::spec_conversion::create_versioned_prompt_spec;
use betterlite_prompts::registry::prompt_registry::InMemoryPromptRegistry;
use betterlite_prompts::registry::prompt_registry_helpers::registry_key_for_prompt;
use tokio::sync::{Mutex, RwLock};

use super::DbObjectSync;
use super::ports::DbObjectStore;

mod tests;

// The one prompt registry and the callback manager LiteLLM's process-wide logging manager stands for
pub struct Prompts {
    pub registry: Arc<RwLock<InMemoryPromptRegistry>>,
    pub callbacks: Arc<Mutex<dyn PromptCallbackManager + Send>>,
}

// _init_prompts_in_db: the keys held before the read drive the deletion sweep, which only runs when every row parsed
pub(super) async fn load_prompts(sync: &DbObjectSync, db: &dyn DbObjectStore) {
    let held_keys = {
        let registry = sync.prompts.registry.read().await;
        registry
            .in_memory_prompts
            .keys()
            .cloned()
            .collect::<Vec<String>>()
    };
    let rows = match db.get_all_prompts_from_db().await {
        Ok(rows) => rows,
        Err(error) => {
            tracing::debug!(
                "litellm.proxy.proxy_server.py::ProxyConfig:_init_prompts_in_db - {error}"
            );
            return;
        }
    };
    let parsed = parse_rows(&rows);
    let mut registry = sync.prompts.registry.write().await;
    let mut callbacks = sync.prompts.callbacks.lock().await;
    for spec in &parsed {
        if let Err(error) = registry.sync_prompt_from_db(spec, &mut *callbacks) {
            tracing::error!(
                "litellm.proxy.proxy_server.py::ProxyConfig:_init_prompts_in_db - failed to sync prompt {}: {error}",
                spec.prompt_id
            );
        }
    }
    if parsed.len() == rows.len() {
        sweep_deleted_prompts(&mut registry, &mut *callbacks, &held_keys, &parsed);
    }
}

// B4059's row conversion, where a malformed row logs and is skipped so the remaining rows still sync
fn parse_rows(rows: &[PromptRow]) -> Vec<PromptSpec> {
    let mut parsed = Vec::with_capacity(rows.len());
    for row in rows {
        match create_versioned_prompt_spec(row) {
            Ok(spec) => parsed.push(spec),
            Err(error) => {
                tracing::error!(
                    "litellm.proxy.proxy_server.py::ProxyConfig:_init_prompts_in_db - failed to parse prompt row {}: {error}",
                    row.prompt_id
                );
            }
        }
    }
    parsed
}

// An unparsable row still exists in the database, so the caller sweeps only after every row produced a spec
fn sweep_deleted_prompts(
    registry: &mut InMemoryPromptRegistry,
    callbacks: &mut dyn PromptCallbackManager,
    held_keys: &[String],
    parsed: &[PromptSpec],
) {
    let produced: BTreeSet<String> = parsed.iter().map(registry_key_for_prompt).collect();
    for key in held_keys {
        let is_database = registry
            .in_memory_prompts
            .get(key)
            .is_some_and(|spec| spec.prompt_info.prompt_type == "db");
        if is_database && !produced.contains(key) {
            registry.remove_prompt(key, callbacks);
        }
    }
}
