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
        let (scored, images) = self.cheap_score(request)?;
        let signaled = !scored.signals.is_empty() && images.is_empty();
        let decided = match self.settings.heuristic_first_max_tier.as_ref() {
            Some(threshold) if signaled => {
                tier_severity(&self.settings.tier_set, &scored.tier)?
                    <= tier_severity(&self.settings.tier_set, threshold)?
            }
            Some(_threshold) | None => false,
        };
        self.cheap_verdict(
            request,
            scored,
            decided,
            RoutingDecisionCause::HeuristicFirstShortCircuit,
        )
        .await
    }

    // _classify_hybrid: only a signaled score away from every boundary keeps the heuristic tier
    pub(super) async fn hybrid(
        &self,
        request: &ClassifierRequest<'_>,
    ) -> Result<ClassifierOutcome, ClassifierError> {
        let (scored, images) = self.cheap_score(request)?;
        let margin = self.settings.hybrid_boundary_margin;
        let decided = match margin {
            Some(margin) => {
                !scored.signals.is_empty()
                    && images.is_empty()
                    && !within_boundary_margin(scored.score, self.settings.boundaries, margin)
            }
            None => false,
        };
        self.cheap_verdict(
            request,
            scored,
            decided,
            RoutingDecisionCause::HybridShortCircuit,
        )
        .await
    }

    // the heuristic pass both cheap paths share: the scored tier and the inline images it must see
    fn cheap_score(
        &self,
        request: &ClassifierRequest<'_>,
    ) -> Result<(ClassificationOutcome, Vec<ImagePart>), ClassifierError> {
        let scored = self.scorer.score_and_classify(&PromptInput {
            prompt: request.prompt,
            system_prompt: request.system_prompt,
        })?;
        let images = image_parts(
            request.messages,
            self.settings.gate,
            Some(&self.settings.vision),
        )
        .map_err(ClassifierContextError::from)?;
        Ok((scored, images))
    }

    // the shared tail: the cheap verdict, or the LLM call that replaces it
    async fn cheap_verdict(
        &self,
        request: &ClassifierRequest<'_>,
        scored: ClassificationOutcome,
        decided: bool,
        cause: RoutingDecisionCause,
    ) -> Result<ClassifierOutcome, ClassifierError> {
        let mut classification = Classification::scored(&scored);
        if decided {
            classification.cause = cause;
            return Ok(ClassifierOutcome::Classified(classification));
        }
        self.with_llm(request, Some(classification)).await
    }

    // the already scored outcome when there is one, else the local scorer's
    pub(super) fn resolve_scored(
        &self,
        request: &ClassifierRequest<'_>,
        scored: Option<Classification>,
    ) -> Result<Classification, ClassifierError> {
        match scored {
            Some(scored) => Ok(scored),
            None => Ok(Classification::scored(&self.scorer.score_and_classify(
                &PromptInput {
                    prompt: request.prompt,
                    system_prompt: request.system_prompt,
                },
            )?)),
        }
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
        let classification = self.resolve_scored(request, scored)?;
        Ok(ClassifierOutcome::Classified(
            classification.with_signal(signal),
        ))
    }
}
