use std::sync::Arc;

use betterlite_auth::auth_admission::ports::{ManagedAdmission, TenantDestinations};
use betterlite_config::types::Config;

use crate::state::shared::Shared;

// The admission stage's ports; None means this server has no store or exporter behind that capability.
pub struct Slot {
    pub managed: Option<Arc<dyn ManagedAdmission>>,
    pub destinations: Option<Arc<dyn TenantDestinations>>,
}

impl Slot {
    #[must_use]
    pub const fn new(_config: &Config, _shared: &Shared) -> Self {
        Self {
            managed: None,
            destinations: None,
        }
    }
}
