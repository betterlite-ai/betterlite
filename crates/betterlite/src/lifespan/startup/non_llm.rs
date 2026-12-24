use std::path::Path;
use std::sync::Arc;

use betterlite_config::types::Config;
use betterlite_models::resolution::CatalogTables;
use betterlite_secret_managers::secret_lookup::live::LiveSecrets;
use betterlite_server::server::chat_setup::vertex_embedding::credential_parts;
use betterlite_server_passthrough::pass_through_credentials::catalog_provider_resolver;

use super::shared::Resolved;
use crate::lifespan::config_load::non_llm::{LoadedNonLlm, NonLlmInputs, load_non_llm};
use crate::lifespan::error::LifespanError;

// load_config's credential list and _init_non_llm_configs: after the prompts, before the database step reads the agents
pub(super) async fn load(
    config: &Config,
    config_path: Option<&str>,
    resolved: &Resolved,
) -> Result<LoadedNonLlm, LifespanError> {
    let (clock, executor) = credential_parts(config, &resolved.chat.client, &resolved.aws);
    let tables = CatalogTables::new(Arc::clone(&resolved.chat.model_cost.load().catalog));
    let secrets = LiveSecrets {
        lookup: Arc::clone(&resolved.secrets),
        environment: Arc::clone(&resolved.environment),
    };
    let inputs = NonLlmInputs {
        config,
        config_file_path: config_path.map(Path::new),
        clock,
        executor,
        resolve_provider: catalog_provider_resolver(tables),
        secrets,
    };
    load_non_llm(inputs).await.map_err(LifespanError::from)
}
