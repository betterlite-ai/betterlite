use betterlite_config::sections::key_rotation::Settings;
use betterlite_config::types::Config;

use crate::state::shared::Shared;

// The scheduler settings the rotation job reads; the router registers the job from them.
pub struct Slot {
    pub settings: Settings,
}

impl Slot {
    #[must_use]
    pub fn new(config: &Config, _shared: &Shared) -> Self {
        Self {
            settings: config.sections.key_rotation.clone(),
        }
    }
}
