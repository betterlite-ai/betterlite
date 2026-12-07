use crate::complexity_scoring::classify::PromptInput;
use crate::complexity_scoring::decision::RoutingDecisionCause;
use crate::complexity_scoring::tier::Tier;
use crate::complexity_turn_overrides::settings::active_tier;
use crate::llm_classifier::error::ClassifierError;
use crate::llm_classifier::outcome::{Classification, ClassifierOutcome};
use crate::llm_classifier::service::ClassifierRequest;
use crate::tier_definitions::checks::ClassifierFallback;

use super::service::JevClassifierService;
use super::verdict::JevClassification;

// _classifier_failure_outcome over B331's outcome types: fallback_tier, default_model, then the scorer
pub(super) fn fallback(
    service: &JevClassifierService,
    request: &ClassifierRequest<'_>,
    signal: Option<&str>,
) -> Result<JevClassification, ClassifierError> {
    let outcome = failure_outcome(service, request, signal)?;
    Ok(JevClassification {
        outcome,
        verdict: None,
    })
}

fn failure_outcome(
    service: &JevClassifierService,
    request: &ClassifierRequest<'_>,
    signal: Option<&str>,
) -> Result<ClassifierOutcome, ClassifierError> {
    let tiers = &service.settings.tier_set;
    if let Some(fallback_tier) = tiers.fallback.as_deref() {
        let tier = active_tier(tiers, fallback_tier)
            .unwrap_or_else(|_error| Tier::Named(fallback_tier.to_owned()));
        let classification = Classification {
            tier,
            score: None,
            signals: vec![format!("classifier-fallback:{fallback_tier}")],
            cause: RoutingDecisionCause::ClassifierFallback,
            classifier_cost: None,
        };
        return Ok(ClassifierOutcome::Classified(
            classification.with_signal(signal),
        ));
    }
    if service.settings.classifier_fallback == ClassifierFallback::DefaultModel {
        return Ok(ClassifierOutcome::DefaultModelFallback {
            signal: signal.map(str::to_owned),
        });
    }
    let outcome = service.scorer.score_and_classify(&PromptInput {
        prompt: request.prompt,
        system_prompt: request.system_prompt,
    })?;
    Ok(ClassifierOutcome::Classified(
        Classification::scored(&outcome).with_signal(signal),
    ))
}
