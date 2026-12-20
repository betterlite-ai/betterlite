use crate::state::auth_resource_grants;
use crate::state::shared::Shared;
use betterlite_config::types::Config;

// LiteLLM gates the cached-session reads on a database, the UI blob flag, the default budget and the key-abbreviation minimum
pub struct Slot {
    pub database: bool,
    pub ui_login: bool,
    pub max_end_user_budget_id: Option<String>,
    pub minimum_custom_key_length: i64,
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
            minimum_custom_key_length: config
                .sections
                .auth_context_sources
                .minimum_custom_key_length,
        }
    }
}
