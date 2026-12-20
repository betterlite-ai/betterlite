use std::collections::BTreeMap;

use betterlite_config::sections::capability_forecast as capability_section;
use betterlite_config::sections::classifier_context as context_section;
use betterlite_config::sections::complexity_adaptive_placement as placement_section;
use betterlite_config::sections::complexity_config as settings_section;
use betterlite_config::sections::complexity_scoring as scoring_section;
use betterlite_config::sections::complexity_sessions as sessions_section;
use betterlite_config::sections::complexity_turn_overrides as turns_section;
use betterlite_config::sections::custom_dimensions as dimensions_section;
use betterlite_config::sections::llm_classifier as llm_section;
use betterlite_config::sections::tier_definitions as tier_section;
use sha2::{Digest as _, Sha256};

use super::Ports;
use super::error::RegistrationError;
use crate::complexity_config::checks::{Checks, Declared, Feature, StallWindow};
use crate::complexity_config::{Resolved, resolve};
use crate::complexity_scoring::classify::Scorer;
use crate::complexity_scoring::config::Config as ScoringConfig;
use crate::semantic_router::service::RouteEmbedder;
use crate::tier_definitions::checks::{ClassifierFallback, ClassifierKind};
use crate::tier_definitions::model::TierSet;

pub mod classifier;

use self::classifier::{Classifier, ClassifierParts, classifier};

// one complexity router deployment's sections; None in a section reads as that section's declared defaults
#[derive(Debug, Clone, PartialEq)]
pub struct ComplexityDeclaration {
    // complexity_router_default_model, which no config section reads yet
    pub default_model: Option<String>,
    // whether complexity_router_config is set, the only case the tiers name a default model
    pub configured: bool,
    // complexity_router_config.fallback_tier, which no config section reads yet
    pub fallback_tier: Option<String>,
    pub settings: settings_section::Config,
    pub tiers: tier_section::Config,
    pub dimensions: Vec<dimensions_section::Config>,
    pub scoring: scoring_section::Config,
    pub classifier: llm_section::Config,
    pub capability: Option<capability_section::Config>,
    pub sessions: sessions_section::Config,
    pub turns: turns_section::Config,
    pub adaptive: placement_section::Config,
    pub context: context_section::Config,
    // whether the classifier model's model info declares vision support
    pub classifier_vision: bool,
}

// what ComplexityRouter.__init__ builds eagerly; the request path reads these through B366's pipeline
pub struct ComplexityStrategy {
    pub model_name: String,
    pub default_model: String,
    pub resolved: Resolved,
    pub classifier: Classifier,
    pub tier_affinity_config: String,
    pub deployment_pin: bool,
    pub adaptive: bool,
}

// init_complexity_router_deployment and ComplexityRouter.__init__: validate, pick the default model, build the classifier
pub(super) fn build<E>(
    ports: &Ports<E>,
    model_name: &str,
    declared: &ComplexityDeclaration,
) -> Result<ComplexityStrategy, RegistrationError>
where
    E: RouteEmbedder + 'static,
{
    let resolved = resolved(declared)?;
    let derived = declared
        .configured
        .then(|| derived_default(&resolved.tiers))
        .flatten();
    let default_model = declared
        .default_model
        .clone()
        .or(derived)
        .ok_or(RegistrationError::MissingComplexityDefault)?;
    let fallback = ClassifierFallback::from(declared.classifier.classifier_fallback);
    if fallback == ClassifierFallback::DefaultModel && default_model.is_empty() {
        return Err(RegistrationError::FallbackWithoutDefault);
    }
    let scoring = ScoringConfig::resolve(&declared.scoring)?;
    let boundaries = scoring.tier_boundaries;
    let parts = ClassifierParts {
        declared,
        resolved: &resolved,
        boundaries,
        scorer: Scorer::new(scoring)?,
    };
    let built = classifier(ports, parts)?;
    // a pin key names the tier pools it was decided over, so an edited pool never replays an old pin
    let pools = serde_json::to_string(&declared.tiers)?;
    Ok(ComplexityStrategy {
        model_name: model_name.to_owned(),
        default_model,
        resolved,
        classifier: built,
        tier_affinity_config: hex::encode(Sha256::digest(pools.as_bytes())),
        deployment_pin: declared.sessions.uses_deployment_pin(),
        adaptive: declared.adaptive.adaptive,
    })
}

// ComplexityRouterConfig.model_validate over the sections the cross-field rules read
fn resolved(declared: &ComplexityDeclaration) -> Result<Resolved, RegistrationError> {
    let llm = declared.classifier.classifier_llm_config.as_ref();
    let keyword_rule_tiers: Vec<String> = declared
        .turns
        .keyword_tier_rules
        .iter()
        .flatten()
        .map(|rule| rule.tier.clone())
        .collect();
    let rubric = llm
        .and_then(|config| config.classification_rubric)
        .map(|rubric| match rubric {
            llm_section::Rubric::Legacy => "legacy",
            llm_section::Rubric::Agentic => "agentic",
            llm_section::Rubric::Chat => "chat",
            llm_section::Rubric::Business => "business",
        });
    let features = features(declared);
    let weights = declared
        .scoring
        .dimension_weights
        .clone()
        .unwrap_or_else(BTreeMap::new);
    let checks = Checks {
        classifier_type: ClassifierKind::from(declared.classifier.classifier_type),
        classifier_fallback: ClassifierFallback::from(declared.classifier.classifier_fallback),
        fallback_tier: declared.fallback_tier.as_deref(),
        classification_prompt: None,
        classification_examples: None,
        llm_system_prompt: llm.and_then(|config| config.system_prompt.as_deref()),
        classification_rubric: rubric,
        keyword_rule_tiers: &keyword_rule_tiers,
        embedding_model: declared.turns.embedding_model.as_deref(),
        stall_escalation: StallWindow {
            window: declared.turns.stall_escalation_window,
            repeat_threshold: declared.turns.stall_repeat_threshold,
        },
        features: &features,
    };
    resolve(&Declared {
        settings: declared.settings.clone(),
        tiers: declared.tiers.clone(),
        dimensions: &declared.dimensions,
        dimension_weights: &weights,
        checks,
    })
    .map_err(RegistrationError::from)
}

// the router capabilities the cross-field rules gate on, each from the section that owns its key
fn features(declared: &ComplexityDeclaration) -> Vec<Feature> {
    let sessions = &declared.sessions;
    let turns = &declared.turns;
    [
        (declared.adaptive.adaptive, Feature::Adaptive),
        (sessions.plugins_configured.0, Feature::Plugins),
        (sessions.session_affinity, Feature::SessionAffinity),
        (
            sessions.classification_mode == sessions_section::ClassificationMode::UserTurn,
            Feature::UserTurnClassification,
        ),
        (turns.stall_escalation_enabled, Feature::StallEscalation),
        (
            turns.keyword_matching == turns_section::KeywordMatching::Semantic,
            Feature::SemanticKeywordMatching,
        ),
    ]
    .into_iter()
    .filter_map(|(enabled, feature)| enabled.then_some(feature))
    .collect()
}

// LiteLLM's `or` chain: the fallback tier's pool, else MEDIUM's, else SIMPLE's, skipping an empty pool, first model of a list
fn derived_default(tiers: &TierSet) -> Option<String> {
    let fallback = tiers
        .fallback
        .as_deref()
        .and_then(|tier| tiers.pools.get(tier));
    [
        fallback,
        tiers.pools.get("MEDIUM"),
        tiers.pools.get("SIMPLE"),
    ]
    .into_iter()
    .flatten()
    .find(|pool| !pool.is_empty())
    .and_then(|pool| pool.models().first())
    .map(|entry| entry.model_name.clone())
}
