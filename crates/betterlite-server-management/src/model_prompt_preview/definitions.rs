use std::collections::BTreeMap;

use betterlite_config::sections::tier_definitions as section;
use betterlite_router::tier_definitions::checks::{ClassifierFallback, ClassifierKind, TierChecks};
use betterlite_router::tier_definitions::error::TierDefinitionsError;
use betterlite_router::tier_definitions::model::{TierDefinition, TierSet};

const COMPANION_NAME: &str = "preview companion tier";
const COMPANION_DESCRIPTION: &str =
    "the synthetic tier a prompt preview resolves beside the caller's entry";
const COMPANION_MODEL: &str = "preview-companion-model";

#[derive(Debug, thiserror::Error)]
pub enum DefinitionError {
    #[error(transparent)]
    Definition(#[from] TierDefinitionsError),
    #[error("the tier definition preview resolved no definition for the caller's entry")]
    Unresolved,
}

// LiteLLM normalizes every TierDefinition as the request body parses (TierDefinition._normalize), before the
// endpoint and outside every config-only rule. B374 owns that normalization inside TierSet::resolve, so one
// entry is resolved beside a synthetic companion that satisfies the ladder rules a preview body is exempt from.
pub fn normalize_definition(
    raw: &section::TierDefinition,
) -> Result<TierDefinition, DefinitionError> {
    let name = raw.name.trim().to_owned();
    let companion = companion_name(&name);
    let config = section::Config {
        tier_definitions: Some(vec![raw.clone(), companion_definition(&companion)]),
        non_reasoning_tier: false,
        tier_labels: BTreeMap::new(),
        tier_models: Some(synthetic_pools(&name, &companion)),
    };
    let checks = TierChecks {
        classifier_type: ClassifierKind::Llm,
        classifier_fallback: ClassifierFallback::Heuristic,
        fallback_tier: Some(companion.as_str()),
        classification_prompt: None,
        classification_examples: None,
        llm_system_prompt: None,
        classification_rubric: None,
        order_features: &[],
    };
    let resolved = TierSet::resolve(&config, &checks)?;
    let mut definitions = resolved
        .definitions
        .ok_or(DefinitionError::Unresolved)?
        .into_iter();
    let Some(definition) = definitions.next() else {
        return Err(DefinitionError::Unresolved);
    };
    let Some(_companion) = definitions.next() else {
        return Err(DefinitionError::Unresolved);
    };
    Ok(definition)
}

// a second name satisfies the two-tier minimum the config parser enforces; it never collides with the caller's.
// One trailing underscore is enough: the caller's name can only equal the companion's own name here.
fn companion_name(name: &str) -> String {
    let mut companion = COMPANION_NAME.to_owned();
    if companion.to_lowercase() == name.to_lowercase() {
        companion.push('_');
    }
    companion
}

fn companion_definition(companion: &str) -> section::TierDefinition {
    section::TierDefinition {
        name: companion.to_owned(),
        description: Some(COMPANION_DESCRIPTION.to_owned()),
    }
}

fn synthetic_pools(name: &str, companion: &str) -> BTreeMap<String, section::TierPool> {
    let mut pools = BTreeMap::new();
    for tier in [name, companion] {
        pools.insert(
            tier.to_owned(),
            section::TierPool::Single(section::TierEntry::Model(COMPANION_MODEL.to_owned())),
        );
    }
    pools
}
