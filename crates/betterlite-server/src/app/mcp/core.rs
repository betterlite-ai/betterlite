pub mod credential_table;
pub mod http;
pub mod settings;
mod tests;

use std::sync::{Arc, Mutex};
use std::time::Duration;

use betterlite_config::sections::mcp_env_values::PayloadRules;
use betterlite_config::types::Config;
use betterlite_db::database_replica::availability::Availability;
use betterlite_mcp::credential_contracts::byok_cache::SystemClock;
use betterlite_mcp::sso_assertions::cache::{CacheState, SsoAssertionCache};
use betterlite_redis::config_sync::publish::redis_config_change_publisher;
use betterlite_reporting::safe_proxy_config::ConfigValue;
use betterlite_server_ops::server_registries::mcp::McpRegistry;

use self::credential_table::CredentialTable;
use self::settings::McpSettings;
use crate::state::shared::Shared;

const ID_JAG_AUTH_TYPE: &str = "oauth2_id_jag";

// the registry-side MCP values; the DCR hydration and the OAuth metadata cache stay the registry's own, so nothing holds a second copy
#[derive(Clone)]
pub struct McpCore {
    pub registry: Arc<McpRegistry>,
    pub settings: Arc<McpSettings>,
    pub payload: Arc<PayloadRules>,
    pub sso_assertions: Arc<SsoAssertionCache>,
    pub config_declares_id_jag: bool,
    // None without a database, as LiteLLM's prisma_client is
    pub credentials: Option<Arc<CredentialTable>>,
}

impl McpCore {
    #[must_use]
    pub fn build(config: &Config, shared: &Shared) -> Self {
        let cache = &config.sections.mcp_sso_assertion_cache;
        Self {
            registry: Arc::clone(&shared.mcp_registry),
            settings: Arc::new(McpSettings::new(config, &shared.environment)),
            payload: Arc::new(config.sections.mcp_env_values.clone()),
            sso_assertions: Arc::new(SsoAssertionCache {
                ttl: Duration::from_secs(cache.ttl_seconds),
                max_size: cache.max_size,
                clock: Box::new(SystemClock),
                state: Mutex::new(CacheState::default()),
            }),
            config_declares_id_jag: declares_id_jag(config),
            credentials: shared.db.as_ref().map(|db| {
                Arc::new(CredentialTable {
                    db: Arc::clone(db),
                    availability: Arc::new(Availability::default()),
                    publish: redis_config_change_publisher(shared.redis.usage.clone()),
                    cipher: Arc::clone(&shared.mcp_registry.parts.cipher),
                })
            }),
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
