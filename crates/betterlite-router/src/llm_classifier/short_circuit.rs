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

// _classify_heuristic_first and _classify_hybrid: only a signaled, image-free verdict stays local
#[derive(Debug, Clone, Copy)]
enum Gate {
    HeuristicFirst,
    Hybrid,
}

impl Gate {
    const fn cause(self) -> RoutingDecisionCause {
        match self {
            Self::HeuristicFirst => RoutingDecisionCause::HeuristicFirstShortCircuit,
            Self::Hybrid => RoutingDecisionCause::HybridShortCircuit,
        }
    }
}

impl ClassifierService {
    pub(super) async fn heuristic_first(
        &self,
        request: &ClassifierRequest<'_>,
    ) -> Result<ClassifierOutcome, ClassifierError> {
        self.short_circuit(request, Gate::HeuristicFirst).await
    }

    pub(super) async fn hybrid(
        &self,
        request: &ClassifierRequest<'_>,
    ) -> Result<ClassifierOutcome, ClassifierError> {
        self.short_circuit(request, Gate::Hybrid).await
    }

    // the heuristic pass both cheap paths share, then the verdict or the LLM call that replaces it
    async fn short_circuit(
        &self,
        request: &ClassifierRequest<'_>,
        gate: Gate,
    ) -> Result<ClassifierOutcome, ClassifierError> {
        let scored = self.scorer.score_and_classify(&PromptInput {
            prompt: request.prompt,
            system_prompt: request.system_prompt,
        })?;
        let images = image_parts(
            request.messages,
            self.settings.gate,
            Some(&self.settings.vision),
        )?;
        let mut classification = Classification::scored(&scored);
        if self.short_circuited(&scored, &images, gate)? {
            classification.cause = gate.cause();
            return Ok(ClassifierOutcome::Classified(classification));
        }
        self.with_llm(request, Some(classification)).await
    }

    // a signaled tier at or below the threshold, or a signaled score clear of every boundary
    fn short_circuited(
        &self,
        scored: &ClassificationOutcome,
        images: &[ImagePart],
        gate: Gate,
    ) -> Result<bool, ClassifierError> {
        if scored.signals.is_empty() || !images.is_empty() {
            return Ok(false);
        }
        match gate {
            Gate::HeuristicFirst => {
                let Some(threshold) = self.settings.heuristic_first_max_tier.as_ref() else {
                    return Ok(false);
                };
                let severity = tier_severity(&self.settings.tier_set, &scored.tier)?;
                Ok(severity <= tier_severity(&self.settings.tier_set, threshold)?)
            }
            Gate::Hybrid => Ok(self.settings.hybrid_boundary_margin.is_some_and(|margin| {
                !within_boundary_margin(scored.score, self.settings.boundaries, margin)
            })),
        }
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
