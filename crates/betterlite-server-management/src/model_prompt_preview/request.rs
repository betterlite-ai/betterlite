use std::collections::BTreeMap;

use betterlite_config::sections::tier_definitions as section;
use betterlite_router::classifier_verdict::normalize::{OperatorSection, normalize_section};
use betterlite_router::classifier_verdict::rubric::ClassificationRubric;
use betterlite_router::complexity_scoring::tier::ComplexityTier;
use betterlite_router::tier_definitions::model::TierDefinition;
use serde::Deserialize;
use serde::Deserializer;
use serde::de::Error as _;

use crate::model_prompt_preview::definitions::normalize_definition;

// LiteLLM's DEFAULT_CLASSIFIER_CONTEXT_WINDOW_SIZE, which the config section keeps as a usize
pub const DEFAULT_CONTEXT_WINDOW_SIZE: i64 = 3;

#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(default)]
pub struct PreviewRequest {
    pub tier_definitions: Option<Vec<NormalizedDefinition>>,
    pub tier_labels: Option<RequestTierLabels>,
    pub classification_rubric: Option<ClassificationRubric>,
    #[serde(deserialize_with = "deserialize_context_window_size")]
    pub context_window_size: i64,
    #[serde(deserialize_with = "deserialize_classification_prompt")]
    pub classification_prompt: Option<String>,
    #[serde(deserialize_with = "deserialize_classification_examples")]
    pub classification_examples: Option<String>,
}

impl Default for PreviewRequest {
    fn default() -> Self {
        Self {
            tier_definitions: None,
            tier_labels: None,
            classification_rubric: None,
            context_window_size: DEFAULT_CONTEXT_WINDOW_SIZE,
            classification_prompt: None,
            classification_examples: None,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NormalizedDefinition {
    pub definition: TierDefinition,
}

// LiteLLM's request model parses each entry through TierDefinition._normalize, so a bad entry is a 422
impl<'de> Deserialize<'de> for NormalizedDefinition {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: Deserializer<'de>,
    {
        let raw = section::TierDefinition::deserialize(deserializer)?;
        Ok(Self {
            definition: normalize_definition(&raw).map_err(D::Error::custom)?,
        })
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RequestTierLabels(pub BTreeMap<ComplexityTier, String>);

// pydantic's dict[ComplexityTier, str] binding: an unknown key or a non-string value is a 422 at request parse
impl<'de> Deserialize<'de> for RequestTierLabels {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: Deserializer<'de>,
    {
        let raw = BTreeMap::<String, String>::deserialize(deserializer)?;
        let mut labels = BTreeMap::new();
        for (tier, label) in raw {
            let Some(known) = ComplexityTier::built_in(&tier) else {
                return Err(D::Error::custom(format!(
                    "tier_labels names {tier}, which is not a built-in tier"
                )));
            };
            labels.insert(known, label);
        }
        Ok(Self(labels))
    }
}

fn deserialize_context_window_size<'de, D>(deserializer: D) -> Result<i64, D::Error>
where
    D: Deserializer<'de>,
{
    let value = i64::deserialize(deserializer)?;
    if value < 0 {
        return Err(D::Error::custom(
            "context_window_size must be greater than or equal to 0",
        ));
    }
    Ok(value)
}

fn deserialize_classification_prompt<'de, D>(deserializer: D) -> Result<Option<String>, D::Error>
where
    D: Deserializer<'de>,
{
    let value = Option::<String>::deserialize(deserializer)?;
    normalize_section(OperatorSection::Prompt, value.as_deref()).map_err(D::Error::custom)
}

fn deserialize_classification_examples<'de, D>(deserializer: D) -> Result<Option<String>, D::Error>
where
    D: Deserializer<'de>,
{
    let value = Option::<String>::deserialize(deserializer)?;
    normalize_section(OperatorSection::Examples, value.as_deref()).map_err(D::Error::custom)
}
