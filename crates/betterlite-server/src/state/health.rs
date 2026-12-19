use crate::state::shared::Shared;
use axum::Router;
use betterlite_config::types::Config;

pub struct HealthSlot {
    routes: Router,
}

impl HealthSlot {
    #[must_use]
    pub fn new(_config: &Config, _shared: &Shared) -> Self {
        Self {
            routes: Router::new(),
        }
    }

    pub(crate) fn mount(&self) -> Router {
        self.routes.clone()
    }
}
