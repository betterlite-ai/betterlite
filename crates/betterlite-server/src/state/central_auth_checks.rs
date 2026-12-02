use std::sync::Arc;

use betterlite_config::sections::central_auth_checks::Settings;
use betterlite_config::types::Config;

use crate::state::shared::Shared;

pub struct Slot {
    pub settings: Arc<Settings>,
}

impl Slot {
    #[must_use]
    pub fn new(config: &Config, _shared: &Shared) -> Self {
        Self {
            settings: Arc::new(config.sections.central_auth_checks.clone()),
        }
    }
}
