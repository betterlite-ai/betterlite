use crate::state::auth_resource_grants;
use crate::state::shared::Shared;
use betterlite_config::types::Config;

// LiteLLM runs the cached-session reads only with a database, attempts UI blobs unless the flag is false, and reads the proxy default budget
pub struct Slot {
    pub database: bool,
    pub ui_login: bool,
    pub max_end_user_budget_id: Option<String>,
}

impl Slot {
    #[must_use]
    pub fn new(config: &Config, shared: &Shared) -> Self {
        Self {
            database: auth_resource_grants::Slot::new(config, shared).database,
            ui_login: !matches!(
                config.sections.auth_cached_sessions.experimental_ui_login,
                Some(false)
            ),
            max_end_user_budget_id: config
                .sections
                .auth_end_users
                .max_end_user_budget_id
                .clone(),
        }
    }
}
