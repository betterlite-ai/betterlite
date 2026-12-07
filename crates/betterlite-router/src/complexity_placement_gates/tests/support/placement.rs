use crate::complexity_placement::TierPlacement;
use crate::context_placement::ContextPlacement;

use super::{AFFINITY, PROBE, Run};

impl<'run> Run<'run> {
    pub(super) fn placement<'gate>(
        &'gate self,
        context: &'gate ContextPlacement<'gate>,
    ) -> TierPlacement<'gate> {
        TierPlacement {
            config: &self.placement_config,
            tiers: &self.world.tiers,
            default_model: self.world.default_model.as_deref(),
            context,
            claims: &self.claims,
            model_name: PROBE,
            tier_affinity_config: AFFINITY,
            deployment_pin: false,
            session_affinity_ttl_seconds: 3600,
        }
    }
}
