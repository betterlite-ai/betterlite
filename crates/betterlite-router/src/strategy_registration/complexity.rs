use std::collections::BTreeMap;
use std::sync::Mutex;

use betterlite_config::sections::capability_forecast as capability_section;
use betterlite_config::sections::classifier_context as context_section;
use betterlite_config::sections::classifier_message_text::MarkerPair;
use betterlite_config::sections::complexity_adaptive_placement as placement_section;
use betterlite_config::sections::complexity_config as settings_section;
use betterlite_config::sections::complexity_placement as tier_placement;
use betterlite_config::sections::complexity_placement_gates as gates_section;
use betterlite_config::sections::complexity_scoring as scoring_section;
use betterlite_config::sections::complexity_sessions as sessions_section;
use betterlite_config::sections::complexity_turn_overrides as turns_section;
use betterlite_config::sections::context_placement as window_section;
use betterlite_config::sections::custom_dimensions as dimensions_section;
use betterlite_config::sections::jev_classifier as jev_section;
use betterlite_config::sections::llm_classifier as llm_section;
use betterlite_config::sections::tier_artifact_predictor as predictor;
use betterlite_config::sections::tier_definitions as tier_section;
use betterlite_config::sections::two_solver_classifier as solver_section;
use sha2::{Digest as _, Sha256};

use super::Ports;
use super::declarations::CatalogFacts;
use super::error::RegistrationError;
use super::registry::StrategyKey;
use crate::complexity_adaptive_placement::{
    AdaptivePlacement, facts::ModelFacts, settings::PlacementSettings,
};
use crate::complexity_config::checks::{Checks, Declared, Feature, StallWindow};
use crate::complexity_config::{Resolved, resolve};
use crate::complexity_scoring::config::Config as ScoringConfig;
use crate::complexity_turn_overrides::settings::Settings as TurnSettings;
use crate::routing_plugins::TierPlugins;
use crate::semantic_router::service::RouteEmbedder;
use crate::tier_definitions::checks::{ClassifierFallback, ClassifierKind};
use crate::tier_definitions::model::TierSet;

pub mod classifier;
pub mod gateway;

use self::classifier::{Classifier, classifier};

// one complexity router deployment's sections; None in a section reads as that section's declared defaults
#[derive(Debug, Clone)]
pub struct ComplexityDeclaration {
    // complexity_router_default_model, which no config section reads yet
    pub default_model: Option<String>,
    // whether complexity_router_config is set, the only case the tiers name a default model
    pub configured: bool,
    // complexity_router_config fields not yet exposed by a config section
    pub fallback_tier: Option<String>,
    pub classification_prompt: Option<String>,
    pub classification_examples: Option<String>,
    pub placement: tier_placement::Config,
    pub predictor: Option<predictor::Config>,
    pub gates: gates_section::Config,
    pub context_window: window_section::Config,
    pub reminders: Option<Vec<MarkerPair>>,
    pub settings: settings_section::Config,
    pub tiers: tier_section::Config,
    pub dimensions: Vec<dimensions_section::Config>,
    pub scoring: scoring_section::Config,
    pub classifier: llm_section::Config,
    pub capability: Option<capability_section::Config>,
    // llm_v2_config and jev_classifier_config, which the gateway's classifier builder reads
    pub two_solver: Option<solver_section::Config>,
    pub jev: Option<jev_section::Config>,
    pub typesafe: gateway::TypesafeSecrets,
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
    // Rollback must rebuild the previous deployment even when its manager is unavailable.
    pub typesafe: gateway::TypesafeSecrets,
    // the resolved scoring config the classifier was built from, which the placement gates read too
    pub scoring: ScoringConfig,
    pub fallback: ClassifierFallback,
    pub plugins: Option<TierPlugins>,
    pub tier_affinity_config: String,
    pub sessions: sessions_section::Config,
    pub turns: TurnSettings,
    pub placement: tier_placement::Config,
    pub gates: gates_section::Config,
    pub context_window: window_section::Config,
    pub adaptive: Option<Mutex<AdaptivePlacement>>,
}

// init_complexity_router_deployment and ComplexityRouter.__init__: validate, pick the default model, build the classifier
pub(super) fn build<E>(
    ports: &Ports<E>,
    key: &StrategyKey,
    declared: &ComplexityDeclaration,
    facts: &CatalogFacts,
) -> Result<ComplexityStrategy, RegistrationError>
where
    E: RouteEmbedder + 'static,
{
    let resolved = resolve_config(declared)?;
    let (default_model, fallback) = resolve_fallback(declared, &resolved.tiers)?;
    let (built, scoring) = classifier(ports, declared, &resolved)?;
    // a pin key names the tier pools it was decided over, so an edited pool never replays an old pin
    let pools = serde_json::to_vec(&declared.tiers.tier_models)?;
    let kind = ClassifierKind::from(declared.classifier.classifier_type);
    let turns =
        TurnSettings::from_config(&declared.turns, &resolved, kind, declared.reminders.clone());
    let adaptive = adaptive(ports, declared, &resolved, facts)?;
    Ok(ComplexityStrategy {
        model_name: key.model_name.clone(),
        plugins: ports.plugins.get(key).cloned(),
        default_model,
        resolved,
        classifier: built,
        typesafe: declared.typesafe.clone(),
        scoring,
        fallback,
        tier_affinity_config: hex::encode(Sha256::digest(pools)),
        sessions: declared.sessions,
        placement: declared.placement,
        gates: declared.gates,
        context_window: declared.context_window.clone(),
        turns,
        adaptive,
    })
}

fn resolve_fallback(
    declared: &ComplexityDeclaration,
    tiers: &TierSet,
) -> Result<(String, ClassifierFallback), RegistrationError> {
    let default_model = declared
        .default_model
        .clone()
        .or_else(|| derived_default(tiers).filter(|_model| declared.configured))
        .ok_or(RegistrationError::MissingComplexityDefault)?;
    let fallback = ClassifierFallback::from(declared.classifier.classifier_fallback);
    if fallback == ClassifierFallback::DefaultModel && default_model.is_empty() {
        return Err(RegistrationError::FallbackWithoutDefault);
    }
    Ok((default_model, fallback))
}

// the adaptive placement a complexity router with adaptive: true keeps for its whole life
fn adaptive<E>(
    ports: &Ports<E>,
    declared: &ComplexityDeclaration,
    resolved: &Resolved,
    facts: &CatalogFacts,
) -> Result<Option<Mutex<AdaptivePlacement>>, RegistrationError>
where
    E: RouteEmbedder + 'static,
{
    if !declared.adaptive.adaptive {
        return Ok(None);
    }
    let models = ModelFacts::from_declarations(&facts.models);
    let settings = PlacementSettings::resolve(&declared.adaptive)?;
    let sampler = (ports.sampler)();
    let placement = AdaptivePlacement::new(settings, &resolved.tiers, &models, sampler)?;
    Ok(Some(Mutex::new(placement)))
}

// ComplexityRouterConfig.model_validate over the sections the cross-field rules read
fn resolve_config(declared: &ComplexityDeclaration) -> Result<Resolved, RegistrationError> {
    let llm = declared.classifier.classifier_llm_config.as_ref();
    let rules = declared.turns.keyword_tier_rules.iter().flatten();
    let keyword_rule_tiers: Vec<String> = rules.map(|rule| rule.tier.clone()).collect();
    let rubric = llm
        .and_then(|config| config.classification_rubric)
        .map(|name| match name {
            llm_section::Rubric::Legacy => "legacy",
            llm_section::Rubric::Agentic => "agentic",
            llm_section::Rubric::Chat => "chat",
            llm_section::Rubric::Business => "business",
        });
    let features = features(declared);
    let weights = &declared.scoring.dimension_weights;
    let checks = Checks {
        classifier_type: ClassifierKind::from(declared.classifier.classifier_type),
        classifier_fallback: ClassifierFallback::from(declared.classifier.classifier_fallback),
        fallback_tier: declared.fallback_tier.as_deref(),
        classification_prompt: declared.classification_prompt.as_deref(),
        classification_examples: declared.classification_examples.as_deref(),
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
        dimension_weights: weights.as_ref().unwrap_or(&BTreeMap::new()),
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
