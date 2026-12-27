use std::collections::BTreeSet;
use std::sync::Arc;

use betterlite_router::cooldown_state::filter::HealthInputs;
use betterlite_router::cooldown_state::health::DeploymentHealthCache;
use betterlite_router::router_core::services::HealthInputsFuture;

// the Runtime's health cache and the three router settings that gate the route's health filter
pub(super) struct HealthReads {
    pub(super) cache: Arc<DeploymentHealthCache>,
    pub(super) enabled: bool,
    pub(super) has_allowed_fails_policy: bool,
    pub(super) scoped_groups: Option<BTreeSet<String>>,
}

impl HealthReads {
    // LiteLLM returns before the snapshot read when routing is off or an allowed_fails_policy covers every group
    pub(super) fn inputs(&self) -> HealthInputsFuture<'_> {
        Box::pin(async move {
            let filters =
                self.enabled && (!self.has_allowed_fails_policy || self.scoped_groups.is_some());
            let unhealthy = if filters {
                self.cache.unhealthy().await
            } else {
                BTreeSet::new()
            };
            HealthInputs {
                enabled: self.enabled,
                has_allowed_fails_policy: self.has_allowed_fails_policy,
                scoped_groups: self.scoped_groups.clone(),
                unhealthy,
            }
        })
    }
}
