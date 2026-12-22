use std::sync::{Mutex, PoisonError};

use betterlite_models::decisions::Json;
use rand::Rng;

use super::Cause;
use crate::adaptive_classification::constants::CHOSEN_MODEL_KEY;
use crate::complexity_adaptive_placement::AdaptivePlacement;
use crate::complexity_adaptive_placement::candidates::CandidateQuery;
use crate::complexity_adaptive_placement::error::AdaptivePlacementError;
use crate::complexity_adaptive_placement::pick::PickRequest;
use crate::complexity_placement::pin::pin_model_for_tier;
use crate::complexity_placement::{Selection, TierPlacement};
use crate::complexity_scoring::tier::Tier;
use crate::context_placement::placement::Placement;
use crate::router_predicates::JsonMap;

pub struct AdaptiveRequest<'turn> {
    pub tier: &'turn Tier,
    pub prompt: &'turn str,
    pub cause: Cause,
    pub plan_floor: Option<&'turn Tier>,
    pub original_tier: Option<&'turn Tier>,
    pub context: Option<&'turn Placement>,
}

impl AdaptiveRequest<'_> {
    pub(super) fn bounds(&self) -> PickRequest<'_> {
        let constrained = self.original_tier.is_some()
            || matches!(
                self.cause,
                Cause::CapabilityClassifier | Cause::CapabilityClassifierFallback
            );
        PickRequest {
            classified_tier: self.tier,
            hard_floor: if constrained {
                Some(self.tier)
            } else {
                self.plan_floor
            },
            hard_ceiling: (self.cause == Cause::Housekeeping).then_some(self.tier),
            fit_filter: self.context.map(|fit| &fit.holdable_models),
            user_message: self.prompt,
        }
    }

    pub async fn pick(
        &self,
        adaptive: &Mutex<AdaptivePlacement>,
        placement: &TierPlacement<'_>,
        kwargs: &mut JsonMap,
        random: &mut (dyn Rng + Send),
    ) -> Result<String, AdaptivePlacementError> {
        let pick = self.bounds();
        let (sampled, candidates) = {
            let mut router = adaptive.lock().unwrap_or_else(PoisonError::into_inner);
            let draw = router.pick(&pick, placement, Some(kwargs), random)?;
            let pool = router.candidate_models(&CandidateQuery {
                classified_tier: self.tier,
                hard_floor: pick.hard_floor,
                hard_ceiling: pick.hard_ceiling,
                fit_filter: pick.fit_filter,
            })?;
            (draw.model, pool)
        };
        let selection = Selection {
            model: &sampled,
            candidates: &candidates,
        };
        let model = pin_model_for_tier(placement, self.tier, &selection, kwargs, None).await?;
        let bucket = kwargs
            .entry("metadata".to_owned())
            .or_insert_with(|| Json::Object(JsonMap::new()));
        if let Json::Object(metadata) = bucket {
            metadata.insert(CHOSEN_MODEL_KEY.to_owned(), Json::Text(model.clone()));
        }
        Ok(model)
    }
}
