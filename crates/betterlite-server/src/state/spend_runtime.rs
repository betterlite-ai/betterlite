mod tests;

use std::sync::Arc;

use crate::spend::runtime::SpendRuntimeSlot;
use crate::state::shared::Shared;
use betterlite_config::types::Config;

pub struct Slot {
    // the lifespan start's one slot: start is the only installer, so the server never builds a runtime of its own
    pub runtime: SpendRuntimeSlot,
}

impl Slot {
    #[must_use]
    pub fn new(_config: &Config, shared: &Shared) -> Self {
        Self {
            runtime: Arc::clone(&shared.spend_runtime),
        }
    }
}
