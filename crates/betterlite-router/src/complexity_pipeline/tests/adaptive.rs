use super::{Cause, rstest};
use crate::complexity_pipeline::adaptive::AdaptiveRequest;
use crate::complexity_scoring::tier::{ComplexityTier, Tier};

#[rstest]
#[case::capability(Cause::CapabilityClassifier, None, Some(&HIGH), None)]
#[case::fallback(Cause::CapabilityClassifierFallback, None, Some(&HIGH), None)]
#[case::context(Cause::LlmClassifier, Some(&LOW), Some(&HIGH), None)]
#[case::ceiling(Cause::Housekeeping, None, Some(&LOW), Some(&HIGH))]
fn complexity_pipeline_boundaries(
    #[case] cause: Cause,
    #[case] original_tier: Option<&Tier>,
    #[case] floor: Option<&Tier>,
    #[case] ceiling: Option<&Tier>,
) {
    let query = AdaptiveRequest {
        tier: &HIGH,
        prompt: "ask",
        cause,
        plan_floor: Some(&LOW),
        original_tier,
        context: None,
    };
    let pick = query.bounds();
    assert_eq!(pick.hard_floor, floor);
    assert_eq!(pick.hard_ceiling, ceiling);
}
const LOW: Tier = Tier::BuiltIn(ComplexityTier::Simple);
const HIGH: Tier = Tier::BuiltIn(ComplexityTier::Reasoning);
