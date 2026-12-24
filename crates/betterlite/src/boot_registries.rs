use std::error::Error;
use std::future;
use std::path::Path;
use std::sync::{Arc, PoisonError};

use betterlite_auth::agent_registry::AgentRegistry;
use betterlite_auth::agent_registry::AgentRegistryApi as _;
use betterlite_auth::agent_registry::AgentRegistryError;
use betterlite_config::api::vector_store_registry::RegistryEntry;
use betterlite_config::sections::settings::JsonValue;
use betterlite_core::api::vector_store_registry::store::VectorStoreRegistry;
use betterlite_models::decisions::Json;
use betterlite_server_ops::server_registries::vectors::VectorStores;

use crate::config_boot::error::ConfigBootError;
use crate::config_boot::non_llm::NonLlmRegistries;
use crate::job_scheduler::BoxFuture;

pub mod error;
mod tests;

use self::error::BootRegistryError;

pub struct BootRegistries {
    agents: Arc<AgentRegistry>,
    vectors: Arc<VectorStores>,
}

impl BootRegistries {
    #[must_use]
    // ast-grep-ignore: no-one-line-functions - B8613 builds the registry set through this fixed name
    pub const fn new(agents: Arc<AgentRegistry>, vectors: Arc<VectorStores>) -> Self {
        Self { agents, vectors }
    }

    // _init_non_llm_configs creates the store registry when it is None, then appends the entries one at a time, so a bad entry keeps the earlier ones
    fn config_vector_stores(&self, registry: &JsonValue) -> Result<(), ConfigBootError> {
        let entries: Vec<RegistryEntry> =
            serde_json::from_value(registry.clone()).map_err(vectors_step)?;
        let mut stores = self
            .vectors
            .stores
            .write()
            .unwrap_or_else(PoisonError::into_inner);
        stores
            .get_or_insert_with(VectorStoreRegistry::default)
            .load_vector_stores_from_config(&entries)
            .map_err(vectors_step)
    }
}

impl NonLlmRegistries for BootRegistries {
    fn mcp_tools<'config>(
        &'config self,
        _tools: &'config JsonValue,
        _config_file_path: Option<&'config Path>,
    ) -> BoxFuture<'config, Result<(), ConfigBootError>> {
        Box::pin(async { Err(not_built("mcp_tools")) })
    }

    fn agents<'config>(
        &'config self,
        agents: &'config JsonValue,
    ) -> BoxFuture<'config, Result<(), ConfigBootError>> {
        Box::pin(async move {
            let entries = agent_entries(agents)?;
            self.agents
                .load_agents_from_config(Some(&entries))
                .map_err(agents_step)
        })
    }

    fn mcp_servers<'config>(
        &'config self,
        _servers: &'config JsonValue,
        _mcp_aliases: Option<&'config JsonValue>,
    ) -> BoxFuture<'config, Result<(), ConfigBootError>> {
        Box::pin(async { Err(not_built("mcp_servers")) })
    }

    fn vector_stores<'config>(
        &'config self,
        registry: &'config JsonValue,
    ) -> BoxFuture<'config, Result<(), ConfigBootError>> {
        Box::pin(future::ready(self.config_vector_stores(registry)))
    }
}

fn vectors_step<Source>(source: Source) -> ConfigBootError
where
    Source: Error + Send + Sync + 'static,
{
    ConfigBootError::Step {
        step: "vector_store_registry",
        source: Box::new(source),
    }
}

fn not_built(key: &'static str) -> ConfigBootError {
    ConfigBootError::Step {
        step: key,
        source: Box::new(BootRegistryError::NotBuilt { key }),
    }
}

fn agents_step(source: AgentRegistryError) -> ConfigBootError {
    ConfigBootError::Step {
        step: "agents",
        source: Box::new(source),
    }
}

fn agent_entries(config: &JsonValue) -> Result<Vec<Json>, ConfigBootError> {
    let JsonValue::Array(items) = config else {
        return Err(agents_step(AgentRegistryError::NotAListOfDictionaries));
    };
    Ok(items.iter().map(json_value).collect())
}

fn json_value(value: &JsonValue) -> Json {
    match value {
        JsonValue::Null => Json::Null,
        JsonValue::Bool(flag) => Json::Bool(*flag),
        JsonValue::Number(number) => Json::Number(number.clone()),
        JsonValue::String(text) => Json::Text(text.clone()),
        JsonValue::Array(items) => Json::List(items.iter().map(json_value).collect()),
        JsonValue::Object(fields) => Json::Object(
            fields
                .iter()
                .map(|(key, field)| (key.clone(), json_value(field)))
                .collect(),
        ),
    }
}
