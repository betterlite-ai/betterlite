use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, PoisonError};

use async_trait::async_trait;
use betterlite_auth::request_body_safety::{ModelGrantLookup, ModelGrants};
use betterlite_config::sections::auth_request_policy::Settings;
use betterlite_config::sections::settings::{JsonValue, SettingsStore};
use betterlite_config::types::Config;
use betterlite_server_mcp::proxy_config_state::state::ProxyConfigState;

use crate::shared_ports::settings::ProxySettingsStore;
use crate::state::request_body_safety::Slot as BodySafetySlot;
use crate::state::shared::Shared;
use betterlite_server_ops::deployment_sync_port::SettingsObserver;

pub trait PolicySettings: Send + Sync {
    fn current(&self) -> Settings;
}

impl PolicySettings for Settings {
    fn current(&self) -> Settings {
        self.clone()
    }
}

// Authentication reads the last commit even while an unrelated field update owns the live lock.
pub(crate) struct LivePolicy {
    startup: Settings,
    pub(crate) store: Arc<ProxySettingsStore>,
    pub(crate) committed: Mutex<SettingsStore>,
    pub(crate) storage: AtomicBool,
}

impl LivePolicy {
    pub(crate) fn new(config: &Config, shared: &Shared) -> Self {
        let initial = &shared.proxy_config;
        Self {
            startup: config.sections.auth_request_policy.clone(),
            store: Arc::clone(&shared.general_settings),
            committed: Mutex::new(initial.general_settings.clone()),
            storage: AtomicBool::new(config.sections.cost_adjustments.store_model_in_db),
        }
    }

    pub(crate) fn publish(&self, config: &ProxyConfigState) {
        let mut snapshot = self
            .committed
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        if *snapshot != config.general_settings {
            snapshot.clone_from(&config.general_settings);
        }
        self.storage
            .store(config.store_model_in_db, Ordering::Release);
    }

    pub(crate) fn slot(self: &Arc<Self>, config: &Config, shared: &Shared) -> Slot {
        Slot {
            settings: Arc::<Self>::clone(self),
            body_safety: BodySafetySlot::new(config, shared),
        }
    }
}

#[async_trait]
impl SettingsObserver for LivePolicy {
    async fn publish_settings(&self) {
        let config = self.store.state.config.lock().await;
        self.publish(&config);
    }
}

impl PolicySettings for LivePolicy {
    fn current(&self) -> Settings {
        let mut settings = self.startup.clone();
        let current = self
            .committed
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        if let Some(value) = current.get("allowed_ips") {
            settings.allowed_ips =
                serde_json::from_value(value.clone()).unwrap_or_else(|_invalid| Some(Vec::new()));
        }
        if let Some(JsonValue::Bool(forwarded)) = current.get("use_x_forwarded_for") {
            settings.use_x_forwarded_for = *forwarded;
        }
        settings
    }
}

#[derive(Clone)]
pub struct Slot {
    pub settings: Arc<dyn PolicySettings>,
    pub body_safety: BodySafetySlot,
}

impl ModelGrantLookup for Slot {
    fn grants(&self, model_group: &str) -> ModelGrants<'_> {
        self.body_safety.grants(model_group)
    }
}
