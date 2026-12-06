use std::collections::BTreeMap;

use betterlite_config::sections::tier_definitions as section;
use betterlite_router::classifier_verdict::error::ClassifierVerdictError;
use betterlite_router::classifier_verdict::normalize::{OperatorSection, normalize_section};
use betterlite_router::classifier_verdict::rubric::ClassificationRubric;
use betterlite_router::complexity_scoring::tier::ComplexityTier;
use betterlite_router::tier_definitions::model::TierDefinition;
use serde::Deserialize;

use crate::model_prompt_preview::definitions::{DefinitionError, normalize_definition};

// LiteLLM's DEFAULT_CLASSIFIER_CONTEXT_WINDOW_SIZE, which the config section keeps as a usize
pub const DEFAULT_CONTEXT_WINDOW_SIZE: i64 = 3;

// pydantic's request model binding: a field the model refuses is a 422 before the endpoint body runs
#[derive(Debug, thiserror::Error)]
pub enum RequestError {
    #[error("context_window_size must be greater than or equal to 0")]
    NegativeWindow,
    #[error("tier_labels names {tier}, which is not a built-in tier")]
    UnknownTier { tier: String },
}

#[derive(Debug, Clone, PartialEq, Eq, Default, Deserialize)]
#[serde(default)]
pub struct PreviewRequest {
    pub tier_definitions: Option<Vec<NormalizedDefinition>>,
    pub tier_labels: Option<RequestTierLabels>,
    pub classification_rubric: Option<ClassificationRubric>,
    pub context_window_size: WindowSize,
    pub classification_prompt: Option<PromptText>,
    pub classification_examples: Option<ExampleText>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(try_from = "i64")]
pub struct WindowSize(pub i64);

impl Default for WindowSize {
    fn default() -> Self {
        Self(DEFAULT_CONTEXT_WINDOW_SIZE)
    }
}

impl TryFrom<i64> for WindowSize {
    type Error = RequestError;

    fn try_from(value: i64) -> Result<Self, Self::Error> {
        if value < 0 {
            return Err(RequestError::NegativeWindow);
        }
        Ok(Self(value))
    }
}

// LiteLLM's request model parses each entry through TierDefinition._normalize, so a bad entry is a 422
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(try_from = "section::TierDefinition")]
pub struct NormalizedDefinition {
    pub definition: TierDefinition,
}

impl TryFrom<section::TierDefinition> for NormalizedDefinition {
    type Error = DefinitionError;

    fn try_from(raw: section::TierDefinition) -> Result<Self, Self::Error> {
        Ok(Self {
            definition: normalize_definition(&raw)?,
        })
    }
}

// pydantic's dict[ComplexityTier, str] binding rejects an unknown key or a non-string value at parse
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(try_from = "BTreeMap<String, String>")]
pub struct RequestTierLabels(pub BTreeMap<ComplexityTier, String>);

impl TryFrom<BTreeMap<String, String>> for RequestTierLabels {
    type Error = RequestError;

    fn try_from(raw: BTreeMap<String, String>) -> Result<Self, Self::Error> {
        let mut labels = BTreeMap::new();
        for (tier, label) in raw {
            let Some(known) = ComplexityTier::built_in(&tier) else {
                return Err(RequestError::UnknownTier { tier });
            };
            labels.insert(known, label);
        }
        Ok(Self(labels))
    }
}

// pydantic trims and length-checks the operator sections as the request model binds them
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(try_from = "String")]
pub struct PromptText(pub String);

impl TryFrom<String> for PromptText {
    type Error = ClassifierVerdictError;

    fn try_from(text: String) -> Result<Self, Self::Error> {
        Ok(Self(normalized_section(OperatorSection::Prompt, &text)?))
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(try_from = "String")]
pub struct ExampleText(pub String);

impl TryFrom<String> for ExampleText {
    type Error = ClassifierVerdictError;

    fn try_from(text: String) -> Result<Self, Self::Error> {
        Ok(Self(normalized_section(OperatorSection::Examples, &text)?))
    }
}

fn normalized_section(
    section: OperatorSection,
    text: &str,
) -> Result<String, ClassifierVerdictError> {
    match normalize_section(section, Some(text))? {
        Some(normalized) => Ok(normalized),
        None => Ok(text.to_owned()),
    }
}
