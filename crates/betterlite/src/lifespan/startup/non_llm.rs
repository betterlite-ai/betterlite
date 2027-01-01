use std::path::Path;
use std::sync::Arc;

use betterlite_config::types::Config;
use betterlite_models::resolution::CatalogTables;
use betterlite_secret_managers::secret_lookup::live::LiveSecrets;
use betterlite_server::server::chat_setup::vertex_embedding::credential_parts;
use betterlite_server_management::python_hooks::PythonHooks;
use betterlite_server_ops::config_overlay_port::runtime_overrides::RuntimeOverrides;
use betterlite_server_ops::server_registries::mcp::{McpRegistry, McpRegistryInputs};
use betterlite_server_passthrough::pass_through_credentials::catalog_provider_resolver;
use tokio_util::task::TaskTracker;

use super::shared::Resolved;
use crate::lifespan::config_load::non_llm::{LoadedNonLlm, NonLlmInputs, load_non_llm};
use crate::lifespan::error::{LifespanError, StepError};

// load_config's credential list and _init_non_llm_configs: after the prompts, before the database step reads the agents
pub(super) async fn load(
    config: &Config,
    config_path: Option<&str>,
    resolved: &Resolved,
    python_hooks: &Arc<PythonHooks>,
    (tasks, overrides): (&TaskTracker, &Arc<RuntimeOverrides>),
) -> Result<LoadedNonLlm, LifespanError> {
    let (clock, executor) = credential_parts(config, &resolved.chat.client, &resolved.aws);
    let tables = CatalogTables::new(Arc::clone(&resolved.chat.model_cost));
    let secrets = LiveSecrets {
        lookup: Arc::clone(&resolved.secrets),
        environment: Arc::clone(&resolved.environment),
    };
    // the one MCP registry, made beside the agent registry; the database step hands it the store once it opens
    let environment = resolved.environment.lock().await.clone();
    let mcp_inputs = McpRegistryInputs {
        config,
        db: None,
        http: Arc::new(resolved.chat.client.clone()),
        environment: &environment,
        tasks: tasks.clone(),
    };
    let mcp = McpRegistry::over_store(mcp_inputs, Arc::clone(overrides))
        .map_err(|error| StepError::new("mcp_registry", error))?;
    let inputs = NonLlmInputs {
        config,
        config_file_path: config_path.map(Path::new),
        clock,
        executor,
        resolve_provider: catalog_provider_resolver(tables),
        secrets,
        mcp: Arc::new(mcp),
        python_hooks: Arc::clone(python_hooks),
    };
    load_non_llm(inputs).await.map_err(LifespanError::from)
}
