pub mod health;
pub mod http;
pub mod settings;
mod store;
mod tests;

use std::sync::{Arc, Mutex};
use std::time::Duration;

use betterlite_config::sections::mcp_env_values::PayloadRules;
use betterlite_config::types::Config;
use betterlite_db::stored_cipher::DbCipher;
use betterlite_mcp::credential_contracts::byok_cache::SystemClock;
use betterlite_mcp::oauth_metadata_cache::OAuthMetadataCache;
use betterlite_mcp::sso_assertions::cache::{CacheState, SsoAssertionCache};
use betterlite_reporting::safe_proxy_config::ConfigValue;
use betterlite_secrets::secret_codec::OsNonces;
use betterlite_secrets::secret_codec::diagnostics::TracingDiagnostics;
use betterlite_server_ops::server_registries::mcp::McpRegistry;

use self::health::{McpHealth, Sources};
use self::settings::McpSettings;
use crate::app::mcp::oauth_flows::cipher::StoredSealCipher;
use crate::state::shared::Shared;

const ID_JAG_AUTH_TYPE: &str = "oauth2_id_jag";

// The registry owns DCR hydration so config loads and later OAuth requests use the same database slot.
#[derive(Clone)]
pub struct McpCore {
    pub registry: Arc<McpRegistry>,
    pub health: Arc<McpHealth>,
    pub health_sources: Sources,
    pub oauth_metadata: OAuthMetadataCache,
    pub decryptor: Arc<StoredSealCipher>,
    pub settings: Arc<McpSettings>,
    pub payload: Arc<PayloadRules>,
    pub sso_assertions: Arc<SsoAssertionCache>,
    pub config_declares_id_jag: bool,
}

impl McpCore {
    #[must_use]
    pub fn build(config: &Config, shared: &Shared) -> Self {
        let cache = &config.sections.mcp_sso_assertion_cache;
        let health_sources = Sources::default();
        Self {
            health: health::service(shared, &health_sources),
            health_sources,
            oauth_metadata: shared.mcp_registry.oauth_metadata.clone(),
            decryptor: Arc::new(StoredSealCipher {
                cipher: DbCipher {
                    settings: config.general_settings.cipher.clone(),
                    nonces: OsNonces,
                    diagnostics: TracingDiagnostics,
                },
            }),
            registry: store::registry(shared),
            settings: Arc::new(McpSettings::new(
                config,
                shared.auth_cache.management_object_ttl(),
            )),
            payload: Arc::new(config.sections.mcp_env_values.clone()),
            sso_assertions: Arc::new(SsoAssertionCache {
                ttl: Duration::from_secs(cache.ttl_seconds),
                max_size: cache.max_size,
                clock: Box::new(SystemClock),
                state: Mutex::new(CacheState::default()),
            }),
            config_declares_id_jag: declares_id_jag(config),
        }
    }
}

// ema_assertion_retention_enabled's config half: a config file server declared with auth_type oauth2_id_jag
fn declares_id_jag(config: &Config) -> bool {
    let Some(ConfigValue::Object(servers)) = config.document.values.get("mcp_servers") else {
        return false;
    };
    servers.values().any(|server| match server {
        ConfigValue::Object(fields) => matches!(
            fields.get("auth_type"),
            Some(ConfigValue::Text(auth_type)) if auth_type == ID_JAG_AUTH_TYPE
        ),
        ConfigValue::Null
        | ConfigValue::Bool(_)
        | ConfigValue::Number(_)
        | ConfigValue::Text(_)
        | ConfigValue::List(_) => false,
    })
}
