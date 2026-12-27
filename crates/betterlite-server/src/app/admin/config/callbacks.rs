mod router;

use std::collections::BTreeMap;
use std::sync::{Arc, PoisonError, RwLock};

use async_trait::async_trait;
use betterlite_config::sections::alert_settings::types::AlertType;
use betterlite_config::sections::alert_settings::webhooks::WebhookUrl;
use betterlite_logging::registry::CallbackRegistry;
use betterlite_logging::registry::active::active_loggers;
use betterlite_logging::registry::phases::CallbackSelection;
use betterlite_router::prompt_dispatch::known_callbacks::KNOWN_CALLBACKS;
use betterlite_server_mcp::proxy_config_state::error::ConfigStateError;
use betterlite_server_mcp::proxy_config_state::save::save_config;
use betterlite_server_mcp::proxy_config_state::snapshot::ConfigWithBaseline;
use betterlite_server_ops::callback_config::CallbackConfigState;
use betterlite_server_ops::callback_config::ports::{
    AlertingState, ConfigSaver, RuntimeCallback, RuntimeCallbacks, SystemCallbackClock,
};

use crate::app::cache_secrets::routes::LoadedStoreModelInDb;
use crate::proxy_logging::state::ProxyLogging;
use crate::shared_ports::settings::ProxySettingsStore;
use crate::state::ServerState;

pub(super) fn settings(state: &ServerState) -> CallbackConfigState {
    let shared = &state.shared;
    let registry = Registry(Arc::clone(&shared.callbacks));
    let live = router::LiveSettings::from(state);
    CallbackConfigState {
        overlay: Arc::clone(&shared.config_sync.config_overlay),
        saver: Arc::<ProxySettingsStore>::clone(&shared.general_settings),
        database_connected: shared.db.is_some(),
        store_model_in_db: Arc::new(LoadedStoreModelInDb {
            config: Arc::clone(&shared.proxy_config),
        }),
        callbacks: Arc::new(registry),
        alerting: Arc::<ProxyLogging>::clone(&shared.proxy_logging),
        router: Some(Arc::new(live)),
        environment: Arc::new(shared.environment.clone()),
        audit: Arc::clone(&shared.audit.sink),
        clock: Arc::new(SystemCallbackClock),
    }
}

#[async_trait]
impl ConfigSaver for ProxySettingsStore {
    async fn save_config(&self, mut config: ConfigWithBaseline) -> Result<(), ConfigStateError> {
        let database = self.state.database.as_ref().map(|db| db.store.as_ref());
        let mut current = self.state.config.lock().await;
        save_config(&mut current, &mut config, false, database).await
    }
}

impl AlertingState for ProxyLogging {
    fn active_alert_types(&self) -> Vec<AlertType> {
        self.alert_types()
    }

    fn alert_to_webhook_url(&self) -> BTreeMap<AlertType, WebhookUrl> {
        self.slack_alerting()
            .snapshot()
            .settings
            .alert_to_webhook_url
            .unwrap_or_default()
    }
}

struct Registry(Arc<RwLock<CallbackRegistry>>);

impl RuntimeCallbacks for Registry {
    fn selection(&self) -> CallbackSelection {
        self.0
            .read()
            .unwrap_or_else(PoisonError::into_inner)
            .select()
    }

    fn objects(&self) -> Vec<RuntimeCallback> {
        let loggers = active_loggers(&self.0.read().unwrap_or_else(PoisonError::into_inner));
        loggers
            .iter()
            .map(|logger| {
                let name = logger.callback_name();
                // The native registry uses bare logger names, while a custom import keeps its module path.
                let (module, class) = name.rsplit_once('.').unwrap_or(("litellm", name));
                RuntimeCallback {
                    name: name.to_owned(),
                    module: module.to_owned(),
                    type_name: class.to_owned(),
                    class_str: self.class_str_for_name(name),
                    guardrail: logger.is_custom_guardrail(),
                    registered_integration: KNOWN_CALLBACKS.contains(&name),
                }
            })
            .collect()
    }

    fn class_str_for_name(&self, name: &str) -> Option<String> {
        KNOWN_CALLBACKS.contains(&name).then(|| name.to_owned())
    }
}
