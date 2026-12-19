use crate::state::auth_end_users;
use crate::state::shared::Shared;
use betterlite_config::types::Config;

// What the key-context stage reads once: the proxy default end-user budget and ROUTER_MAX_FALLBACKS' depth
pub struct Slot {
    pub max_end_user_budget_id: Option<String>,
    pub max_fallbacks: i64,
}

impl Slot {
    #[must_use]
    pub fn new(config: &Config, shared: &Shared) -> Self {
        Self {
            max_end_user_budget_id: auth_end_users::Slot::new(config, shared)
                .max_end_user_budget_id,
            max_fallbacks: config.sections.request_body_safety.max_fallbacks,
        }
    }
}
