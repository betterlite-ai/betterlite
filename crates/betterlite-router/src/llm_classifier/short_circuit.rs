use crate::classifier_context::error::ClassifierContextError;
use crate::classifier_context::images::{ImagePart, image_parts};
use crate::complexity_math::within_boundary_margin;
use crate::complexity_scoring::classify::{ClassificationOutcome, PromptInput};
use crate::complexity_scoring::decision::RoutingDecisionCause;
use crate::complexity_scoring::tier::Tier;
use crate::complexity_turn_overrides::settings::{active_tier, tier_severity};
use crate::tier_definitions::checks::ClassifierFallback;

use super::error::ClassifierError;
use super::outcome::{Classification, ClassifierOutcome};
use super::service::{ClassifierRequest, ClassifierService};

impl ClassifierService {
    // _classify_heuristic_first: only a signaled tier at or below the threshold skips the call
    pub(super) async fn heuristic_first(
        &self,
        request: &ClassifierRequest<'_>,
    ) -> Result<ClassifierOutcome, ClassifierError> {
        let scored = self.score(request)?;
        let decided = match self.settings.heuristic_first_max_tier.as_ref() {
            Some(threshold) => {
                !scored.signals.is_empty()
                    && self.cheap_images(request)?.is_empty()
                    && tier_severity(&self.settings.tier_set, &scored.tier)?
                        <= tier_severity(&self.settings.tier_set, threshold)?
            }
            None => false,
        };
        if decided {
            let mut classification = Classification::scored(&scored);
            classification.cause = RoutingDecisionCause::HeuristicFirstShortCircuit;
            return Ok(ClassifierOutcome::Classified(classification));
        }
        let fallback = Classification::scored(&scored);
        self.with_llm(request, Some(fallback)).await
    }

    // _classify_hybrid: only a signaled score away from every boundary keeps the heuristic tier
    pub(super) async fn hybrid(
        &self,
        request: &ClassifierRequest<'_>,
    ) -> Result<ClassifierOutcome, ClassifierError> {
        let scored = self.score(request)?;
        let decided = match self.settings.hybrid_boundary_margin {
            Some(margin) => {
                !scored.signals.is_empty()
                    && self.cheap_images(request)?.is_empty()
                    && !within_boundary_margin(scored.score, self.settings.boundaries, margin)
            }
            None => false,
        };
        if decided {
            let mut classification = Classification::scored(&scored);
            classification.cause = RoutingDecisionCause::HybridShortCircuit;
            return Ok(ClassifierOutcome::Classified(classification));
        }
        let fallback = Classification::scored(&scored);
        self.with_llm(request, Some(fallback)).await
    }

    // _classifier_image_parts without the payload, so the cheap paths see the same images the call would
    fn cheap_images(
        &self,
        request: &ClassifierRequest<'_>,
    ) -> Result<Vec<ImagePart>, ClassifierError> {
        let images = image_parts(
            request.messages,
            self.settings.gate,
            Some(&self.settings.vision),
        )
        .map_err(ClassifierContextError::from)?;
        Ok(images)
    }

    fn score(
        &self,
        request: &ClassifierRequest<'_>,
    ) -> Result<ClassificationOutcome, ClassifierError> {
        let scored = self.scorer.score_and_classify(&PromptInput {
            prompt: request.prompt,
            system_prompt: request.system_prompt,
        })?;
        Ok(scored)
    }

    pub(super) fn scored_only(
        &self,
        request: &ClassifierRequest<'_>,
    ) -> Result<ClassifierOutcome, ClassifierError> {
        self.scored_outcome(request, None)
    }

    pub(super) fn scored_outcome(
        &self,
        request: &ClassifierRequest<'_>,
        scored: Option<Classification>,
    ) -> Result<ClassifierOutcome, ClassifierError> {
        let classification = match scored {
            Some(scored) => scored,
            None => Classification::scored(&self.score(request)?),
        };
        Ok(ClassifierOutcome::Classified(classification))
    }

    // _classifier_failure_outcome: fallback_tier, then default_model, then the scored heuristic
    pub(super) fn failure_outcome(
        &self,
        request: &ClassifierRequest<'_>,
        scored: Option<Classification>,
        signal: Option<&str>,
    ) -> Result<ClassifierOutcome, ClassifierError> {
        if let Some(fallback_tier) = self.settings.tier_set.fallback.as_deref() {
            let tier = active_tier(&self.settings.tier_set, fallback_tier)
                .unwrap_or_else(|_error| Tier::Named(fallback_tier.to_owned()));
            let signal_text = format!("classifier-fallback:{fallback_tier}");
            let classification = Classification {
                tier,
                score: None,
                signals: vec![signal_text],
                cause: RoutingDecisionCause::ClassifierFallback,
                classifier_cost: None,
            };
            return Ok(ClassifierOutcome::Classified(
                classification.with_signal(signal),
            ));
        }
        if self.settings.classifier_fallback == ClassifierFallback::DefaultModel {
            return Ok(ClassifierOutcome::DefaultModelFallback {
                signal: signal.map(str::to_owned),
            });
        }
        let classification = match scored {
            Some(scored) => scored,
            None => Classification::scored(&self.score(request)?),
        };
        Ok(ClassifierOutcome::Classified(
            classification.with_signal(signal),
        ))
    }
}
