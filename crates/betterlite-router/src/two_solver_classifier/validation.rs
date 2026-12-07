use crate::tier_definitions::checks::{ClassifierFallback, ClassifierKind};
use crate::tier_definitions::model::{TierPool, TierSet};

use super::config::Config;
use super::error::TwoSolverError;

// ComplexityRouterConfig._validate_llm_v2 reads these from the router's resolved configuration
pub struct RouterInputs<'input> {
    pub classifier_type: ClassifierKind,
    pub classifier_fallback: ClassifierFallback,
    pub adaptive: bool,
    pub classification_prompt: Option<&'input str>,
    pub classification_examples: Option<&'input str>,
    pub classifier_prompt_override: bool,
    pub tiers: &'input TierSet,
}

// ComplexityRouterConfig._validate_llm_v2: llm_v2 owns the classifier type, its tiers and its prompt
pub fn validate_router(
    configured: Option<&Config>,
    input: &RouterInputs<'_>,
) -> Result<(), TwoSolverError> {
    if input.classifier_type != ClassifierKind::LlmV2 {
        return if configured.is_some() {
            Err(TwoSolverError::ConfigWithoutType)
        } else {
            Ok(())
        };
    }
    let Some(config) = configured else {
        return Err(TwoSolverError::ConfigRequired);
    };
    check_router_options(input)?;
    check_tier_order(config, input.tiers)?;
    check_tier_models(config, input.tiers)
}

fn check_router_options(input: &RouterInputs<'_>) -> Result<(), TwoSolverError> {
    if input.classifier_fallback != ClassifierFallback::Heuristic {
        return Err(TwoSolverError::FallbackOverride);
    }
    if input.adaptive || input.tiers.definitions.is_some() || input.tiers.non_reasoning {
        return Err(TwoSolverError::BuiltInTiersOnly);
    }
    if input.classification_prompt.is_some()
        || input.classification_examples.is_some()
        || input.classifier_prompt_override
    {
        return Err(TwoSolverError::PromptOverride);
    }
    Ok(())
}

fn check_tier_order(config: &Config, tiers: &TierSet) -> Result<(), TwoSolverError> {
    let names = tiers.tier_names();
    let Some(efficient_index) = names
        .iter()
        .position(|name| *name == config.efficient_tier.as_str())
    else {
        return Err(TwoSolverError::UnknownTier {
            field: "efficient_tier",
            tier: config.efficient_tier.clone(),
        });
    };
    let Some(capable_index) = names
        .iter()
        .position(|name| *name == config.capable_tier.as_str())
    else {
        return Err(TwoSolverError::UnknownTier {
            field: "capable_tier",
            tier: config.capable_tier.clone(),
        });
    };
    if efficient_index >= capable_index {
        return Err(TwoSolverError::TierOrder);
    }
    Ok(())
}

fn active_pools<'tiers>(
    config: &Config,
    tiers: &'tiers TierSet,
) -> Result<Vec<(&'tiers str, &'tiers TierPool)>, TwoSolverError> {
    let active: Vec<(&str, &TierPool)> = tiers
        .pools
        .iter()
        .filter(|(_name, pool)| !pool.is_empty())
        .map(|(name, pool)| (name.as_str(), pool))
        .collect();
    let exactly_two = active.len() == 2
        && active
            .iter()
            .any(|(name, _pool)| *name == config.efficient_tier.as_str())
        && active
            .iter()
            .any(|(name, _pool)| *name == config.capable_tier.as_str());
    if !exactly_two {
        return Err(TwoSolverError::TierSetMismatch);
    }
    Ok(active)
}

fn check_tier_models(config: &Config, tiers: &TierSet) -> Result<(), TwoSolverError> {
    let active = active_pools(config, tiers)?;
    let mut models: Vec<&str> = Vec::with_capacity(active.len());
    for (name, pool) in &active {
        let [entry] = pool.models() else {
            return Err(TwoSolverError::TierModelGroup {
                tier: (*name).to_owned(),
            });
        };
        if entry.model_name.trim().is_empty() {
            return Err(TwoSolverError::TierModelGroup {
                tier: (*name).to_owned(),
            });
        }
        if models
            .first()
            .is_some_and(|first| *first == entry.model_name.as_str())
        {
            return Err(TwoSolverError::SameTierModel {
                model: entry.model_name.clone(),
            });
        }
        models.push(entry.model_name.as_str());
    }
    Ok(())
}
