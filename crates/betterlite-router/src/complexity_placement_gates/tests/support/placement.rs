use crate::complexity_placement::TierPlacement;
use crate::context_placement::ContextPlacement;

use super::{AFFINITY, PROBE, Run};

pub(super) fn tier_placement<'gate>(
    run: &'gate Run<'gate>,
    context: &'gate ContextPlacement<'gate>,
) -> TierPlacement<'gate> {
    TierPlacement {
        config: &run.placement_config,
        tiers: &run.world.tiers,
        default_model: run.world.default_model.as_deref(),
        context,
        claims: &run.claims,
        model_name: PROBE,
        tier_affinity_config: AFFINITY,
        deployment_pin: false,
        session_affinity_ttl_seconds: 3600,
    }
}
