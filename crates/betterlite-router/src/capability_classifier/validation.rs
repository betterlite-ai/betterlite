use betterlite_config::sections::llm_classifier as llm_section;
use thiserror::Error;

use crate::capability_forecast::config::Config;
use crate::tier_definitions::checks::{ClassifierFallback, ClassifierKind};
use crate::tier_definitions::model::TierSet;

// ComplexityRouterConfig's capability validators, in the order LiteLLM runs them
#[derive(Debug, Error)]
pub enum ValidationError {
    #[error(
        "capability_classifier_config requires classifier_type 'capability'; otherwise it has no effect"
    )]
    RequiresCapabilityType,
    #[error("capability_classifier_config is required when classifier_type is 'capability'")]
    MissingCapabilityConfig,
    #[error(
        "classifier_type 'capability' uses the built-in tier map and cannot be combined with tier_definitions"
    )]
    TierDefinitions,
    #[error("{field} {tier:?} is not an active tier: it must name one of {active}")]
    UnknownTier {
        field: &'static str,
        tier: String,
        active: String,
    },
    #[error("{field} {tier:?} has no model configured in tiers")]
    EmptyTierPool { field: &'static str, tier: String },
    #[error("capable_tier must be a higher tier than efficient_tier")]
    CapableNotHigher,
    #[error(
        "classifier_type 'capability' uses the packaged capability card; classifier_llm_config.system_prompt and classification_rubric are not supported"
    )]
    LlmPrompt,
    #[error(
        "classifier_type 'capability' uses the packaged capability card; classification_prompt and classification_examples are not supported"
    )]
    ClassificationPrompt,
    #[error(
        "classifier_type 'capability' always fails closed to capable_tier; classifier_fallback cannot override it"
    )]
    Fallback,
}

// _validate_capability_classifier_config: the type names the capability path and the path needs the config
pub fn validate_config(
    classifier_type: ClassifierKind,
    capability: Option<&Config>,
) -> Result<(), ValidationError> {
    if classifier_type != ClassifierKind::Capability {
        return match capability {
            Some(_configured) => Err(ValidationError::RequiresCapabilityType),
            None => Ok(()),
        };
    }
    if capability.is_none() {
        return Err(ValidationError::MissingCapabilityConfig);
    }
    Ok(())
}

// _validate_capability_classifier_tiers: both tiers are active, backed by a pool, and ascend
pub fn validate_tiers(capability: &Config, tiers: &TierSet) -> Result<(), ValidationError> {
    // the packaged card emits the built-in ladder, so a custom tier set has no label it could emit
    if tiers.definitions.is_some() {
        return Err(ValidationError::TierDefinitions);
    }
    let names = tiers.tier_names();
    for (field, tier) in [
        ("efficient_tier", &capability.efficient_tier),
        ("capable_tier", &capability.capable_tier),
    ] {
        if !names.contains(&tier.as_str()) {
            return Err(ValidationError::UnknownTier {
                field,
                tier: tier.clone(),
                active: names.join(", "),
            });
        }
        if tiers.pools.get(tier).is_none_or(|pool| pool.is_empty()) {
            return Err(ValidationError::EmptyTierPool {
                field,
                tier: tier.clone(),
            });
        }
    }
    match (
        names
            .iter()
            .position(|name| *name == capability.efficient_tier),
        names
            .iter()
            .position(|name| *name == capability.capable_tier),
    ) {
        (Some(efficient), Some(capable)) if capable > efficient => Ok(()),
        _ => Err(ValidationError::CapableNotHigher),
    }
}

// _validate_capability_classifier_prompt_policy: the packaged card owns the prompt and the fallback
pub fn validate_prompt_policy(
    llm: Option<&llm_section::LlmConfig>,
    classification_prompt: Option<&str>,
    classification_examples: Option<&str>,
    fallback: ClassifierFallback,
) -> Result<(), ValidationError> {
    if let Some(config) = llm
        && (config.system_prompt.is_some() || config.classification_rubric.is_some())
    {
        return Err(ValidationError::LlmPrompt);
    }
    if classification_prompt.is_some() || classification_examples.is_some() {
        return Err(ValidationError::ClassificationPrompt);
    }
    if fallback != ClassifierFallback::Heuristic {
        return Err(ValidationError::Fallback);
    }
    Ok(())
}
