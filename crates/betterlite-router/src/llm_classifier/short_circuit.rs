use crate::classifier_context::images::{ImagePart, image_parts};
use crate::complexity_math::within_boundary_margin;
use crate::complexity_scoring::classify::{ClassificationOutcome, PromptInput, Scorer};
use crate::complexity_scoring::decision::RoutingDecisionCause;
use crate::complexity_scoring::tier::Tier;
use crate::complexity_turn_overrides::settings::{active_tier, tier_severity};
use crate::tier_definitions::checks::ClassifierFallback;
use crate::tier_definitions::model::TierSet;

use super::error::ClassifierError;
use super::outcome::{Classification, ClassifierOutcome};
use super::service::{ClassifierRequest, ClassifierService};

// _classify_heuristic_first and _classify_hybrid: only a signaled, image-free verdict stays local
#[derive(Debug, Clone, Copy)]
pub(super) enum Gate {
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

// the heuristic pass both cheap paths share, then the verdict or the LLM call that replaces it
pub(super) async fn short_circuit(
    service: &ClassifierService,
    request: &ClassifierRequest<'_>,
    gate: Gate,
) -> Result<ClassifierOutcome, ClassifierError> {
    let scored = service.scorer.score_and_classify(&PromptInput {
        prompt: request.prompt,
        system_prompt: request.system_prompt,
    })?;
    let images = image_parts(
        request.messages,
        service.settings.gate,
        Some(&service.settings.vision),
    )?;
    let mut classification = Classification::scored(&scored);
    if short_circuited(service, &scored, &images, gate)? {
        classification.cause = gate.cause();
        return Ok(ClassifierOutcome::Classified(classification));
    }
    service.with_llm(request, Some(classification)).await
}

// a signaled tier at or below the threshold, or a signaled score clear of every boundary
fn short_circuited(
    service: &ClassifierService,
    scored: &ClassificationOutcome,
    images: &[ImagePart],
    gate: Gate,
) -> Result<bool, ClassifierError> {
    if scored.signals.is_empty() || !images.is_empty() {
        return Ok(false);
    }
    match gate {
        Gate::HeuristicFirst => {
            let Some(threshold) = service.settings.heuristic_first_max_tier.as_ref() else {
                return Ok(false);
            };
            let severity = tier_severity(&service.settings.tier_set, &scored.tier)?;
            Ok(severity <= tier_severity(&service.settings.tier_set, threshold)?)
        }
        Gate::Hybrid => Ok(service
            .settings
            .hybrid_boundary_margin
            .is_some_and(|margin| {
                !within_boundary_margin(scored.score, service.settings.boundaries, margin)
            })),
    }
}

// the settings and scorer both classifier services lend the shared fallback ladder
pub(crate) trait FallbackSource {
    fn fallback_settings(&self) -> (&TierSet, ClassifierFallback);
    fn local_scorer(&self) -> &Scorer;
}

impl FallbackSource for ClassifierService {
    fn fallback_settings(&self) -> (&TierSet, ClassifierFallback) {
        (&self.settings.tier_set, self.settings.classifier_fallback)
    }

    fn local_scorer(&self) -> &Scorer {
        &self.scorer
    }
}

// the already scored outcome when there is one, else the local scorer's
pub(super) fn resolve_scored<Source>(
    service: &Source,
    request: &ClassifierRequest<'_>,
    scored: Option<Classification>,
) -> Result<Classification, ClassifierError>
where
    Source: FallbackSource,
{
    let scorer = service.local_scorer();
    match scored {
        Some(classification) => Ok(classification),
        None => Ok(Classification::scored(&scorer.score_and_classify(
            &PromptInput {
                prompt: request.prompt,
                system_prompt: request.system_prompt,
            },
        )?)),
    }
}

// _classifier_failure_outcome: fallback_tier, then default_model, then the scored heuristic
pub(crate) fn failure_outcome<Source>(
    service: &Source,
    request: &ClassifierRequest<'_>,
    scored: Option<Classification>,
    signal: Option<&str>,
) -> Result<ClassifierOutcome, ClassifierError>
where
    Source: FallbackSource,
{
    let (tiers, classifier_fallback) = service.fallback_settings();
    if let Some(fallback_tier) = tiers.fallback.as_deref() {
        let tier = active_tier(tiers, fallback_tier)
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
    if classifier_fallback == ClassifierFallback::DefaultModel {
        return Ok(ClassifierOutcome::DefaultModelFallback {
            signal: signal.map(str::to_owned),
        });
    }
    let classification = resolve_scored(service, request, scored)?;
    Ok(ClassifierOutcome::Classified(
        classification.with_signal(signal),
    ))
}
