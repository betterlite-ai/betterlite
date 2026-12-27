use betterlite_config::sections::settings::JsonValue;
use betterlite_server_mcp::proxy_config_state::state::ProxyConfigState;
use std::sync::Arc;
use tokio::sync::Mutex;

use betterlite_auth::request_body_safety::{ModelGrantLookup, ModelGrants};
use betterlite_config::sections::auth_request_policy::Settings;
use betterlite_config::types::Config;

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

struct LivePolicy {
    startup: Settings,
    live: Arc<Mutex<ProxyConfigState>>,
}

impl PolicySettings for LivePolicy {
    fn current(&self) -> Settings {
        let mut settings = self.startup.clone();
        let Ok(current) = self.live.try_lock() else {
            // A synchronous authentication check must never bypass a pending restriction.
            settings.allowed_ips = Some(Vec::new());
            return settings;
        };
        if let Some(value) = current.general_settings.get("allowed_ips") {
            settings.allowed_ips =
                serde_json::from_value(value.clone()).unwrap_or_else(|_invalid| Some(Vec::new()));
        }
        if let Some(JsonValue::Bool(forwarded)) =
            current.general_settings.get("use_x_forwarded_for")
        {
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

impl Slot {
    #[must_use]
    pub fn new(config: &Config, shared: &Shared) -> Self {
        Self {
            settings: Arc::new(LivePolicy {
                startup: config.sections.auth_request_policy.clone(),
                live: Arc::clone(&shared.config_sync.live_config),
            }),
            body_safety: BodySafetySlot::new(config, shared),
        }
    }
}

impl ModelGrantLookup for Slot {
    fn grants(&self, model_group: &str) -> ModelGrants<'_> {
        self.body_safety.grants(model_group)
    }
}
