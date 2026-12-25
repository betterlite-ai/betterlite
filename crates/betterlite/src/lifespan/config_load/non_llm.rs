use std::path::Path;
use std::sync::{Arc, PoisonError};

use betterlite_auth::agent_registry::AgentRegistry;
use betterlite_auth::auth_model_lists::credential::CredentialSnapshot;
use betterlite_config::types::Config;
use betterlite_models::decisions::Json;
use betterlite_models::model_registration::JsonObject;
use betterlite_reporting::safe_proxy_config::ConfigValue;
use betterlite_secret_managers::secret_lookup::live::LiveSecrets;
use betterlite_server_management::python_hooks::PythonHooks;
use betterlite_server_ops::server_registries::PassThroughState;
use betterlite_server_ops::server_registries::mcp::McpRegistry;
use betterlite_server_ops::server_registries::vectors::VectorStores;
use betterlite_server_passthrough::pass_through_credentials::ProviderResolver;
use betterlite_server_passthrough::pass_through_credentials::vertex::vertex_config_from;
use betterlite_vertex::credential_sources::sdk::CredentialClock;
use betterlite_vertex::token_cache::executor::CredentialExecutor;
use tokio::runtime::Handle;

use super::error::ConfigLoadError;
use super::values::{credential_entries, json_object, json_value};
use crate::boot_registries::BootRegistries;
use crate::config_boot::config_values::credential_list;
use crate::config_boot::error::ConfigBootError;
use crate::config_boot::non_llm::load_non_llm_configs;

pub struct NonLlmInputs<'config> {
    pub config: &'config Config,
    pub config_file_path: Option<&'config Path>,
    pub clock: Arc<dyn CredentialClock>,
    pub executor: Arc<dyn CredentialExecutor>,
    pub resolve_provider: ProviderResolver,
    pub secrets: LiveSecrets,
    pub mcp: Arc<McpRegistry>,
    pub python_hooks: Arc<PythonHooks>,
}

pub struct LoadedNonLlm {
    pub agents: Arc<AgentRegistry>,
    // the one VectorStores config boot fills, handed on to the database loaders, Started and Shared
    pub vector_stores: Arc<VectorStores>,
    pub pass_through: Arc<PassThroughState>,
    pub mcp: Arc<McpRegistry>,
}

fn vertex_config(config: &Config) -> Result<Option<JsonObject>, ConfigLoadError> {
    let Some(value) = config.document.values.get("default_vertex_config") else {
        return Ok(None);
    };
    let ConfigValue::Object(fields) = value else {
        if matches!(value, ConfigValue::Null) {
            return Ok(None);
        }
        return Err(ConfigLoadError::ConfigBoot(Box::new(
            ConfigBootError::FieldType {
                field: "default_vertex_config",
                expected: "a mapping",
            },
        )));
    };
    fields
        .iter()
        .map(|(key, field)| {
            serde_json::from_value::<Json>(json_value(field))
                .map(|converted| (key.clone(), converted))
                .map_err(|source| {
                    ConfigLoadError::ConfigBoot(Box::new(ConfigBootError::Step {
                        step: "converting default_vertex_config",
                        source: Box::new(source),
                    }))
                })
        })
        .collect::<Result<JsonObject, ConfigLoadError>>()
        .map(Some)
}

pub async fn load_non_llm(inputs: NonLlmInputs<'_>) -> Result<LoadedNonLlm, ConfigLoadError> {
    let raw = json_object(&inputs.config.document.values);
    let items =
        credential_list(&raw).map_err(|source| ConfigLoadError::ConfigBoot(Box::new(source)))?;
    let snapshot = CredentialSnapshot::new(credential_entries(items));
    let agents = Arc::new(AgentRegistry::default());
    let vector_stores = Arc::new(VectorStores::default());
    let registries = boot_registries(&inputs, &agents, &vector_stores);
    let vertex = vertex_config(inputs.config)?;
    let environment = inputs.secrets.environment.lock().await.clone();
    let lookup = Arc::clone(&inputs.secrets.lookup);
    let state = Arc::new(PassThroughState::new(
        inputs.clock,
        inputs.executor,
        inputs.resolve_provider,
        snapshot,
        inputs.secrets,
    ));
    let record = Handle::current()
        .spawn_blocking(move || vertex_config_from(vertex, &environment, &lookup))
        .await
        .map_err(|source| ConfigLoadError::VertexConfigTask { source })?
        .map_err(|source| ConfigLoadError::VertexDefault(Box::new(source)))?;
    state
        .credentials
        .write()
        .unwrap_or_else(PoisonError::into_inner)
        .set_default_vertex_config(record);
    load_non_llm_configs(&raw, inputs.config_file_path, &registries)
        .await
        .map_err(|source| ConfigLoadError::ConfigBoot(Box::new(source)))?;
    Ok(LoadedNonLlm {
        agents,
        vector_stores,
        pass_through: state,
        mcp: inputs.mcp,
    })
}

// one McpRegistry and the one PythonHooks reach the boot, so a config tool or server lands where every reader looks
fn boot_registries(
    inputs: &NonLlmInputs<'_>,
    agents: &Arc<AgentRegistry>,
    vectors: &Arc<VectorStores>,
) -> BootRegistries {
    BootRegistries::new(
        Arc::clone(agents),
        inputs.config.sections.mcp_tools.entries.clone(),
        Arc::clone(&inputs.mcp),
        Arc::clone(&inputs.python_hooks),
        Arc::clone(vectors),
    )
}
