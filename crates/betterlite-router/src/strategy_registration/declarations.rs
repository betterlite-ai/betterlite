use betterlite_config::sections::Sections;
use betterlite_config::sections::quality_router as quality_section;
use betterlite_config::sections::semantic_router as semantic_section;
use betterlite_config::types::Config;
use rust_decimal::Decimal;

use super::complexity::ComplexityDeclaration;
use super::error::RegistrationError;
use super::registry::StrategyKey;
use crate::adaptive_classification::config::{
    AdaptiveRouterConfig, AdaptiveRouterPreferences, DeploymentConfig, resolve,
};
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

// what a model_list entry tells the adaptive constructors about the model it serves
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ModelFact {
    pub model_name: String,
    pub preferences: Option<AdaptiveRouterPreferences>,
    pub params_cost: Option<Decimal>,
    pub info_cost: Option<Decimal>,
}

// the rest of the model_list the constructors read, in model_list order
pub struct CatalogFacts {
    pub quality: Vec<quality_section::Deployment>,
    pub models: Vec<ModelFact>,
}

pub struct Declarations {
    pub markers: Vec<MarkerDeployment>,
    pub facts: CatalogFacts,
}

// every strategy marker of a loaded config with the facts its constructor reads; the sections are index-aligned
pub fn declarations(config: &Config) -> Result<Declarations, RegistrationError> {
    let sections = &config.sections;
    let adaptive = resolve(&sections.adaptive_classification)?;
    let mut markers = Vec::new();
    let mut models = Vec::with_capacity(config.model_list.len());
    for (index, deployment) in config.model_list.iter().enumerate() {
        let declared = adaptive.get(index).cloned().flatten();
        models.push(model_fact(
            sections,
            index,
            &deployment.model_name,
            declared.as_ref(),
        ));
        let model = deployment.litellm_params.model.clone().unwrap_or_default();
        let Some(kind) = classify_strategy_router_model(&model) else {
            continue;
        };
        let tags = sections
            .tag_matchers
            .deployments
            .get(index)
            .and_then(|declared_tags| declared_tags.tags.clone());
        markers.push(MarkerDeployment {
            key: StrategyKey {
                model_name: deployment.model_name.clone(),
                tags: tags.unwrap_or_default(),
            },
            model,
            marker: marker(sections, index, kind, declared),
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
    adaptive: Option<DeploymentConfig>,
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
            config: sections
                .quality_router
                .deployments
                .get(index)
                .and_then(|deployment| deployment.config.clone()),
            default_model: None,
        }),
        StrategyRouterKind::Adaptive => {
            Marker::Adaptive(adaptive.and_then(|deployment| deployment.config))
        }
    }
}

fn model_fact(
    sections: &Sections,
    index: usize,
    model_name: &str,
    adaptive: Option<&DeploymentConfig>,
) -> ModelFact {
    ModelFact {
        model_name: model_name.to_owned(),
        preferences: adaptive.and_then(|deployment| deployment.preferences.clone()),
        params_cost: sections
            .deployment_pricing_params
            .deployments
            .get(index)
            .and_then(|pricing| pricing.input_token),
        info_cost: sections
            .quality_router
            .deployments
            .get(index)
            .and_then(|deployment| deployment.input_cost_per_token),
    }
}

// a section with no entry for the deployment reads as its declared defaults, as ComplexityRouterConfig() does
fn complexity(sections: &Sections, index: usize) -> ComplexityDeclaration {
    let scoring = sections
        .complexity_scoring
        .deployments
        .get(index)
        .cloned()
        .flatten();
    ComplexityDeclaration {
        default_model: None,
        configured: scoring.is_some(),
        fallback_tier: None,
        settings: entry(&sections.complexity_config.deployments, index),
        tiers: entry(&sections.tier_definitions.deployments, index),
        dimensions: sections
            .custom_dimensions
            .deployments
            .get(index)
            .cloned()
            .unwrap_or_default(),
        scoring: scoring.unwrap_or_default(),
        classifier: entry(&sections.llm_classifier.deployments, index),
        capability: sections
            .capability_forecast
            .deployments
            .get(index)
            .cloned()
            .flatten(),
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
