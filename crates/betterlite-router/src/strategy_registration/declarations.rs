use betterlite_config::sections::Sections;
use betterlite_config::sections::quality_router as quality_section;
use betterlite_config::sections::semantic_router as semantic_section;
use betterlite_config::types::Config;

use super::complexity::ComplexityDeclaration;
use super::complexity::gateway::TypesafeSecrets;
use super::error::RegistrationError;
use super::registry::StrategyKey;
use crate::adaptive_classification::config::{AdaptiveRouterConfig, resolve};
use crate::complexity_adaptive_placement::facts::ModelDeclaration;
use crate::strategy_router_kind::{StrategyRouterKind, classify_strategy_router_model};

pub struct MarkerDeployment {
    pub key: StrategyKey,
    // litellm_params.model, which the release guard reads
    pub model: String,
    pub marker: Marker,
}

pub enum Marker {
    Semantic(semantic_section::Deployment),
    Complexity(Box<ComplexityDeclaration>),
    Quality(QualityDeclaration),
    Adaptive(Option<AdaptiveRouterConfig>),
}

pub struct QualityDeclaration {
    pub config: Option<quality_section::RouterConfig>,
    // quality_router_default_model, which no config section reads yet
    pub default_model: Option<String>,
}

// the rest of the model_list the constructors read, in model_list order
pub struct CatalogFacts {
    pub quality: Vec<quality_section::Deployment>,
    pub models: Vec<ModelDeclaration>,
}

pub struct Declarations {
    pub markers: Vec<MarkerDeployment>,
    pub facts: CatalogFacts,
}

// every strategy marker of a loaded config with the facts its constructor reads; the sections are index-aligned
pub fn declarations(config: &Config) -> Result<Declarations, RegistrationError> {
    let sections = &config.sections;
    let mut adaptive = resolve(&sections.adaptive_classification)?.into_iter();
    let mut markers = Vec::new();
    let mut models = Vec::with_capacity(config.model_list.len());
    for (index, deployment) in config.model_list.iter().enumerate() {
        let (router, preferences) = adaptive
            .next()
            .flatten()
            .map_or((None, None), |row| (row.config, row.preferences));
        let quality = sections.quality_router.deployments.get(index);
        let pricing = sections.deployment_pricing_params.deployments.get(index);
        models.push(ModelDeclaration {
            model_name: deployment.model_name.clone(),
            preferences,
            params_cost: pricing.and_then(|row| row.input_token),
            info_cost: quality.and_then(|row| row.input_cost_per_token),
        });
        let Some(model) = &deployment.litellm_params.model else {
            continue;
        };
        let Some(kind) = classify_strategy_router_model(model) else {
            continue;
        };
        let tags = sections.tag_matchers.deployments.get(index);
        markers.push(MarkerDeployment {
            key: StrategyKey {
                model_name: deployment.model_name.clone(),
                tags: tags.and_then(|row| row.tags.clone()).unwrap_or_default(),
            },
            model: model.clone(),
            marker: marker(sections, index, kind, quality, router),
        });
    }
    Ok(Declarations {
        markers,
        facts: CatalogFacts {
            quality: sections.quality_router.deployments.clone(),
            models,
        },
    })
}

fn marker(
    sections: &Sections,
    index: usize,
    kind: StrategyRouterKind,
    quality: Option<&quality_section::Deployment>,
    adaptive: Option<AdaptiveRouterConfig>,
) -> Marker {
    match kind {
        StrategyRouterKind::Semantic => Marker::Semantic(
            sections
                .semantic_router
                .deployments
                .get(index)
                .cloned()
                .flatten()
                .unwrap_or(semantic_section::Deployment {
                    config_path: None,
                    config_json: None,
                    default_model: None,
                    embedding_model: None,
                    max_input_chars: None,
                }),
        ),
        StrategyRouterKind::Complexity => Marker::Complexity(Box::new(complexity(sections, index))),
        StrategyRouterKind::Quality => Marker::Quality(QualityDeclaration {
            config: quality.and_then(|row| row.config.clone()),
            default_model: None,
        }),
        StrategyRouterKind::Adaptive => Marker::Adaptive(adaptive),
    }
}

// a section with no entry for the deployment reads as its declared defaults, as ComplexityRouterConfig() does
fn complexity(sections: &Sections, index: usize) -> ComplexityDeclaration {
    let scoring = &sections.complexity_scoring.deployments;
    let placement = &sections.complexity_placement.deployments;
    let predictor = &sections.tier_artifact_predictor.deployments;
    let reminders = &sections.classifier_message_text.deployments;
    let capability = &sections.capability_forecast.deployments;
    let two_solver = &sections.two_solver_classifier.deployments;
    let jev = &sections.jev_classifier.deployments;
    let dimensions = &sections.custom_dimensions.deployments;
    ComplexityDeclaration {
        default_model: None,
        configured: scoring.get(index).is_some_and(Option::is_some),
        fallback_tier: None,
        classification_prompt: None,
        classification_examples: None,
        settings: entry(&sections.complexity_config.deployments, index),
        tiers: entry(&sections.tier_definitions.deployments, index),
        dimensions: dimensions.get(index).cloned().unwrap_or_default(),
        scoring: entry(scoring, index),
        placement: placement
            .get(index)
            .and_then(|row| row.map(|settings| settings.config))
            .unwrap_or_default(),
        predictor: predictor.get(index).cloned().flatten(),
        gates: entry(&sections.complexity_placement_gates.deployments, index),
        context_window: entry(&sections.context_placement.deployments, index),
        reminders: reminders.get(index).cloned().flatten(),
        classifier: entry(&sections.llm_classifier.deployments, index),
        capability: capability.get(index).cloned().flatten(),
        two_solver: two_solver.get(index).cloned().flatten(),
        jev: jev.get(index).cloned().flatten(),
        typesafe: TypesafeSecrets::default(),
        sessions: entry(&sections.complexity_sessions.deployments, index),
        turns: entry(&sections.complexity_turn_overrides.deployments, index),
        adaptive: entry(&sections.complexity_adaptive_placement.deployments, index),
        context: entry(&sections.classifier_context.deployments, index),
        // no section reads the classifier model's supports_vision yet
        classifier_vision: false,
    }
}

fn entry<T>(deployments: &[Option<T>], index: usize) -> T
where
    T: Clone + Default,
{
    deployments
        .get(index)
        .cloned()
        .flatten()
        .unwrap_or_default()
}
