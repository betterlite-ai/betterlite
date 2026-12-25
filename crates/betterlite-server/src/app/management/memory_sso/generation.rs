use std::collections::BTreeMap;
use std::sync::Arc;

use betterlite_auth::resolved_key::auth::AuthError;
use betterlite_config::loader::ConfigError;
use betterlite_config::microsoft_group_sync::{GraphSettingsError, load_graph_settings};
use betterlite_db::migration_ledger::lock::LockError;
use betterlite_http::tls::TlsError;
use betterlite_server_management::config_override_support::environment::RuntimeEnvironment;
use betterlite_server_management::sso::{self, settings::Generation};
use betterlite_server_management::sso_browser_session::custom::HookError;
use thiserror::Error;
use tokio::sync::watch;

use super::ports::sso_ports;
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
    #[error("the SSO services cannot be built")]
    Ports(#[source] Box<SsoPortsError>),
    #[error("the SSO configuration is invalid")]
    Config(#[source] Box<ConfigError>),
}

#[derive(Debug, Error)]
pub enum SsoPortsError {
    #[error("the SAML metadata client cannot be built")]
    Fetcher(#[from] TlsError),
    #[error("the SSO user writes have no randomness for their retries")]
    Jitter(#[from] LockError),
    #[error("the SSO user creation caller cannot be built")]
    Admin(#[from] AuthError),
    #[error("the SSO user creation caller cannot be read")]
    Caller(#[from] serde_json::Error),
}

// B063's settings generation and both SSO routers, built once after the auth slots install, so a bad SSO setup stops startup
pub async fn load(state: &Arc<ServerState>) -> Result<(), SsoLoadError> {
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
    let settings = watch::Sender::new(generation);
    let ports = sso_ports(state).map_err(|error| SsoLoadError::Ports(Box::new(error)))?;
    // one services value, so the keyed and public routers share the assertion cache, the CLI cache and the user writes
    let services = ports.services(settings.subscribe());
    let mounted = sso::mount(&services).map_err(|error| SsoLoadError::Config(Box::new(error)))?;
    let loaded = SharedSso {
        keyed: mounted.keyed,
        public: mounted.public,
        stores: mounted.stores,
        urls: mounted.urls,
        entropy: mounted.entropy,
        settings,
        environment,
    };
    if shared.sso.set(loaded).is_err() {
        tracing::warn!("the SSO settings were loaded twice; the first generation stays");
    }
    Ok(())
}
