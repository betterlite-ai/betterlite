use std::collections::BTreeMap;
use std::sync::Arc;

use betterlite_env::EnvError;
use betterlite_server_base::audit_events::sink::AuditEventSink;
use betterlite_server_ops::config_fields::ConfigFieldState;
use betterlite_server_ops::config_fields::live_runtime::{
    LiveFieldRuntime, resolve_startup_settings,
};
use betterlite_server_ops::config_fields::ports::ConfigFieldDatabase;
use betterlite_server_ops::config_fields::rows::{
    OwnedConfigDatabase, RedisParamChangePublisher, TableConfigFieldRows,
};
use betterlite_server_ops::settings_api::live_effects::{
    LiveCostInputs, LiveCostSettings, LiveSettingPublisher,
};
use betterlite_server_ops::settings_services::ports::LitellmSettingPublisher;
use betterlite_server_spend::cost_settings_routes::port::ConfigOverlayPort as CostPort;

use crate::server::inputs::StartupOutputs;
use crate::shared_ports::settings::ProxySettingsStore;

mod tests;

// LiteLLM's one proxy_config and the litellm settings its routes publish, built once over the overlay's live config
pub(crate) struct SettingsPorts {
    pub(crate) general_settings: Arc<ProxySettingsStore>,
    pub(crate) cost_settings: Arc<dyn CostPort>,
    pub(crate) setting_publisher: Arc<dyn LitellmSettingPublisher>,
}

pub(crate) fn settings_ports(
    startup: &StartupOutputs,
    environment: &BTreeMap<String, String>,
    audit: &Arc<AuditEventSink>,
    block_unpriced: bool,
) -> Result<SettingsPorts, EnvError> {
    let sync = &startup.config_sync;
    let database = config_database(startup);
    let store = database.as_ref().map(|owned| Arc::clone(&owned.store));
    let loaded = startup.proxy_config.litellm_settings.resolved();
    let resolved = resolve_startup_settings(loaded, environment)?;
    let runtime = LiveFieldRuntime::new(Arc::clone(&sync.runtime_overrides), resolved);
    let state = ConfigFieldState {
        config: Arc::clone(&sync.live_config),
        database,
        runtime: Arc::new(runtime),
        plugins: Arc::clone(&startup.plugins),
        audit: Arc::clone(audit),
    };
    let cost = LiveCostInputs {
        overrides: Arc::clone(&sync.runtime_overrides),
        config: Arc::clone(&sync.live_config),
        database: store,
        overlay: Arc::clone(&sync.config_overlay),
        environment: environment.clone(),
        block_unpriced,
    };
    Ok(SettingsPorts {
        general_settings: Arc::new(ProxySettingsStore {
            state,
            overlay: Arc::clone(&sync.config_overlay),
        }),
        cost_settings: Arc::new(LiveCostSettings { inputs: cost }),
        setting_publisher: Arc::new(LiveSettingPublisher {
            overrides: Arc::clone(&sync.runtime_overrides),
        }),
    })
}

// the LiteLLM_Config writes over the lifespan's database, sealed with its cipher; without a database prisma_client is None
fn config_database(startup: &StartupOutputs) -> Option<ConfigFieldDatabase> {
    let sync = &startup.config_sync;
    startup
        .routed_db
        .as_ref()
        .map(|stores| ConfigFieldDatabase {
            rows: Arc::new(TableConfigFieldRows {
                stores: stores.clone(),
            }),
            store: Arc::new(OwnedConfigDatabase {
                store: Arc::clone(&stores.writer),
                cipher: Arc::clone(&sync.cipher),
                config_cache: Arc::clone(&sync.config_cache),
                config_ttl_seconds: sync.config_ttl_seconds,
                publisher: RedisParamChangePublisher {
                    cache: startup.redis.usage.clone(),
                },
            }),
        })
}
