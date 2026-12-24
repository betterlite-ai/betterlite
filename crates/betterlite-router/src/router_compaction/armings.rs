use std::collections::BTreeMap;

use betterlite_config::sections::Sections;
use betterlite_config::sections::router_compaction::{ContextCompaction, ContextCompactionConfig};
use betterlite_config::types::Config;
use thiserror::Error;

use crate::strategy_router_kind::{StrategyRouterKind, classify_strategy_router_model};
use crate::tier_definitions::checks::{ClassifierFallback, ClassifierKind, TierChecks};
use crate::tier_definitions::error::TierDefinitionsError;
use crate::tier_definitions::model::TierSet;

#[derive(Debug, Error)]
pub enum ArmingsError {
    #[error("the tier definitions of {model} do not resolve: {source}")]
    Tiers {
        model: String,
        #[source]
        source: Box<TierDefinitionsError>,
    },
}

// what a complexity marker arms: its context_compaction, its tier members and its escalation flag
#[derive(Clone, Debug, PartialEq)]
pub struct ComplexityArming {
    pub compaction: ContextCompaction,
    pub candidates: Vec<String>,
    pub escalation: bool,
}

#[derive(Clone, Debug, PartialEq)]
pub struct Arming {
    pub kind: StrategyRouterKind,
    pub complexity: Option<ComplexityArming>,
}

// one entry per marker model_name, as the pre-routing hook looks its strategy up
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Armings {
    pub rows: BTreeMap<String, Arming>,
}

impl Armings {
    pub fn from_config(config: &Config) -> Result<Self, ArmingsError> {
        let mut rows = BTreeMap::new();
        for (index, deployment) in config.model_list.iter().enumerate() {
            let Some(model) = &deployment.litellm_params.model else {
                continue;
            };
            let Some(kind) = classify_strategy_router_model(model) else {
                continue;
            };
            if rows.contains_key(&deployment.model_name) {
                continue;
            }
            let complexity = if kind == StrategyRouterKind::Complexity {
                Some(complexity_arming(
                    &config.sections,
                    index,
                    &deployment.model_name,
                )?)
            } else {
                None
            };
            rows.insert(deployment.model_name.clone(), Arming { kind, complexity });
        }
        Ok(Self { rows })
    }
}

// a deployment with no complexity_router_config reads ComplexityRouterConfig()'s defaults
fn complexity_arming(
    sections: &Sections,
    index: usize,
    model: &str,
) -> Result<ComplexityArming, ArmingsError> {
    let compaction = sections
        .router_compaction
        .deployments
        .get(index)
        .cloned()
        .flatten()
        .unwrap_or_else(|| ContextCompaction::On(ContextCompactionConfig::default()));
    let escalation = sections
        .context_placement
        .deployments
        .get(index)
        .and_then(Option::as_ref)
        .is_some_and(|row| row.enabled);
    Ok(ComplexityArming {
        compaction,
        candidates: candidate_names(sections, index, model)?,
        escalation,
    })
}

fn tier_checks(sections: &Sections, index: usize) -> TierChecks<'static> {
    let classifier = sections
        .llm_classifier
        .deployments
        .get(index)
        .cloned()
        .flatten()
        .unwrap_or_default();
    TierChecks {
        classifier_type: ClassifierKind::from(classifier.classifier_type),
        classifier_fallback: ClassifierFallback::from(classifier.classifier_fallback),
        fallback_tier: None,
        classification_prompt: None,
        classification_examples: None,
        llm_system_prompt: None,
        classification_rubric: None,
        order_features: &[],
    }
}

fn candidate_names(
    sections: &Sections,
    index: usize,
    model: &str,
) -> Result<Vec<String>, ArmingsError> {
    let tiers = sections
        .tier_definitions
        .deployments
        .get(index)
        .cloned()
        .flatten()
        .unwrap_or_default();
    let checks = tier_checks(sections, index);
    let set = TierSet::resolve(&tiers, &checks).map_err(|source| ArmingsError::Tiers {
        model: model.to_owned(),
        source: Box::new(source),
    })?;
    let mut candidates: Vec<String> = Vec::new();
    for pool in set.pools.values() {
        for entry in pool.models() {
            if !candidates.contains(&entry.model_name) {
                candidates.push(entry.model_name.clone());
            }
        }
    }
    Ok(candidates)
}
