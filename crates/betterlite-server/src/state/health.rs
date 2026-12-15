use crate::state::shared::Shared;
use betterlite_config::types::Config;

pub struct HealthSlot;

impl HealthSlot {
    #[must_use]
    pub const fn new(_config: &Config, _shared: &Shared) -> Self {
        // the health area fills this slot
        Self
    }
}
