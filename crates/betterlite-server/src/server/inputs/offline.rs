#![cfg(any(test, feature = "testing"))]

use std::path::PathBuf;
use std::sync::Arc;

use async_trait::async_trait;
use axum::Router;
use betterlite_cache::backend::memory::local::LocalMemoryOps;
use betterlite_cache::dual_cache::DualCache;
use betterlite_config::sections::config_param_cache::Settings as ParamCacheSettings;
use betterlite_config::sections::settings::JsonValue;
use betterlite_db::stored_cipher::DbCipher;
use betterlite_secrets::secret_codec::diagnostics::TracingDiagnostics;
use betterlite_secrets::secret_codec::{Algorithm, CipherSettings, OsNonces};
use betterlite_server_mcp::proxy_config_state::snapshot::ConfigWithBaseline;
use betterlite_server_mcp::proxy_config_state::state::ProxyConfigState;
use betterlite_server_ops::config_overlay_port::{ConfigOverlayPort, ConfigOverlayPortError};
use betterlite_server_ops::coord_redis_boot::env_refs::EnvironmentSecrets;
use betterlite_server_ops::server_registries::offline::pass_through_state;
use tokio::sync::Mutex as AsyncMutex;

use super::ServerInputs;
use crate::server::{ServerError, application, prepare};
use crate::state::auth_request_policy::RunningSettings;
use crate::state::shared::SharedConfigSync;

// Use the serving router and its full middleware stack without binding a socket in lifespan tests.
pub async fn application_from_startup(inputs: ServerInputs) -> Result<Router, ServerError> {
    let ready = prepare(inputs).await?;
    let (router, _state) =
        application(&ready.config, ready.chat, ready.shared, &ready.tasks).await?;
    Ok(router)
}

// a proxy with no stored config rows reloads to the empty config and has no stored pass-through endpoints to serve
struct NoStoredConfig;

#[async_trait]
impl ConfigOverlayPort for NoStoredConfig {
    async fn reload_config(&self) -> Result<ConfigWithBaseline, ConfigOverlayPortError> {
        Ok(ConfigWithBaseline::default())
    }

    async fn serve_pass_through_endpoints(
        &self,
        _db_endpoints: &[JsonValue],
    ) -> Result<(), ConfigOverlayPortError> {
        Ok(())
    }
}

impl SharedConfigSync {
    // the group a test builds a ServerState over: no pass-through routes or credentials, no stored config, no overrides and no signing key
    #[must_use]
    pub fn offline(config_cache: Arc<DualCache<LocalMemoryOps>>) -> Self {
        let config = ProxyConfigState::new(PathBuf::new(), false);
        Self {
            policy: Arc::new(RunningSettings::from(&config)),
            settings_secrets: Arc::new(EnvironmentSecrets),
            search_reload: None,
            pass_through: Arc::new(pass_through_state()),
            config_overlay: Arc::new(NoStoredConfig),
            runtime_overrides: Arc::default(),
            live_config: Arc::new(AsyncMutex::new(config)),
            cipher: Arc::new(DbCipher {
                settings: CipherSettings {
                    signing_key: None,
                    algorithm: Algorithm::XSalsa20Poly1305,
                },
                nonces: OsNonces,
                diagnostics: TracingDiagnostics,
            }),
            config_cache,
            config_ttl_seconds: ParamCacheSettings::default().ttl_seconds,
        }
    }
}
