use std::fmt;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, Once};

use betterlite_auth::request_body_safety::{ModelGrantLookup, ModelGrants};
use betterlite_config::sections::auth_request_policy::Settings;
use betterlite_config::sections::settings::{JsonValue, SettingsStore};
use betterlite_config::types::Config;
use betterlite_server_mcp::proxy_config_state::state::ProxyConfigState;

use crate::shared_ports::settings::ProxySettingsStore;
use crate::state::request_body_safety::Slot as BodySafetySlot;
use crate::state::shared::Shared;

pub trait PolicySettings: Send + Sync {
    fn current(&self) -> Settings;
}

impl PolicySettings for Settings {
    fn current(&self) -> Settings {
        self.clone()
    }
}

// Authentication reads the last commit even while an unrelated field update owns the live lock.
pub struct RunningSettings {
    pub(crate) seed: Once,
    pub(crate) committed: Mutex<SettingsStore>,
    pub(crate) storage: AtomicBool,
    // A field write can restore the same live values after a reload read a different database row.
    pub field_revision: AtomicU64,
}

impl From<&ProxyConfigState> for RunningSettings {
    fn from(config: &ProxyConfigState) -> Self {
        Self {
            seed: Once::new(),
            committed: Mutex::new(config.general_settings.clone()),
            storage: AtomicBool::new(config.store_model_in_db),
            field_revision: AtomicU64::new(0),
        }
    }
}

impl RunningSettings {
    pub(crate) fn general(&self) -> MutexGuard<'_, SettingsStore> {
        match self.committed.lock() {
            Ok(guard) => guard,
            Err(poisoned) => poisoned.into_inner(),
        }
    }

    pub fn publish(&self, config: &ProxyConfigState) {
        self.general().clone_from(&config.general_settings);
        self.storage
            .store(config.store_model_in_db, Ordering::Release);
    }
}

pub(crate) struct LivePolicy {
    pub(crate) store: Arc<ProxySettingsStore>,
    pub(crate) snapshot: Arc<RunningSettings>,
}

impl PolicySettings for LivePolicy {
    fn current(&self) -> Settings {
        let current = self.snapshot.general();
        let list = |key: &str| {
            current.get(key).and_then(|value| {
                serde_json::from_value(value.clone()).unwrap_or_else(|_invalid| Some(Vec::new()))
            })
        };
        Settings {
            allowed_ips: list("allowed_ips"),
            use_x_forwarded_for: current.get("use_x_forwarded_for") == Some(&JsonValue::Bool(true)),
            max_request_size_mb: current
                .get("max_request_size_mb")
                .and_then(JsonValue::as_f64),
            max_response_size_mb: current
                .get("max_response_size_mb")
                .and_then(JsonValue::as_f64),
            allowed_routes: list("allowed_routes"),
        }
    }
}

#[derive(Clone)]
pub struct Slot {
    pub settings: Arc<dyn PolicySettings>,
    pub body_safety: BodySafetySlot,
}

impl fmt::Debug for Slot {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.debug_struct("Slot").finish_non_exhaustive()
    }
}

impl LivePolicy {
    pub(crate) fn slot(self: &Arc<Self>, config: &Config, shared: &Shared) -> Slot {
        Slot {
            settings: Arc::<Self>::clone(self),
            body_safety: BodySafetySlot::new(config, shared),
        }
    }
}

impl ModelGrantLookup for Slot {
    fn grants(&self, model_group: &str) -> ModelGrants<'_> {
        self.body_safety.grants(model_group)
    }
}
