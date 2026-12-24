use std::sync::Arc;

use crate::route_read_through::ModelReadThrough;
use crate::state::shared::Shared;
use betterlite_config::types::Config;

pub struct Slot {
    pub read_through: Option<Arc<dyn ModelReadThrough>>,
}

impl Slot {
    #[must_use]
    pub fn new(_config: &Config, shared: &Shared) -> Self {
        Self {
            read_through: shared.model_sync.model_read_through.clone(),
        }
    }
}

mod tests;
