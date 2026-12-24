use std::collections::BTreeMap;
use std::sync::Arc;

use betterlite_config::microsoft_group_sync::{GraphSettingsError, load_graph_settings};
use betterlite_server_management::config_override_support::environment::RuntimeEnvironment;
use betterlite_server_management::sso::settings::Generation;
use betterlite_server_management::sso_browser_session::custom::HookError;
use thiserror::Error;
use tokio::sync::watch;

use crate::state::ServerState;
use crate::state::shared::SharedSso;

#[derive(Debug, Error)]
pub enum SsoLoadError {
    #[error("the loaded config cannot be read for the Microsoft group sync settings")]
    Source(#[from] serde_json::Error),
    #[error("the Microsoft group sync settings are invalid")]
    Graph(#[source] Box<GraphSettingsError>),
    #[error("the custom SSO hook cannot be loaded")]
    Hook(#[source] Box<HookError>),
}

// B063's settings generation over the file config, loaded once before the routes mount since mount cannot await
pub async fn load(state: &ServerState) -> Result<(), SsoLoadError> {
    let shared = &state.shared;
    let file = &shared.proxy_config;
    let source = serde_json::to_string(&file.snapshot)?;
    let graph = load_graph_settings(&source, &shared.environment)
        .map_err(|error| SsoLoadError::Graph(Box::new(error)))?;
    let runtime = RuntimeEnvironment {
        boot: shared.environment.clone(),
        overlay: BTreeMap::new(),
    };
    let config = Arc::new(state.config.clone());
    let general = file.general_settings.clone();
    let (generation, environment) =
        Generation::load(config, general, runtime, graph, &shared.python_hooks)
            .await
            .map_err(|error| SsoLoadError::Hook(Box::new(error)))?;
    let loaded = SharedSso {
        settings: watch::Sender::new(generation),
        environment,
    };
    if shared.sso.set(loaded).is_err() {
        tracing::warn!("the SSO settings were loaded twice; the first generation stays");
    }
    Ok(())
}
