use std::collections::BTreeMap;

use betterlite_config::sections::tier_definitions as section;
use betterlite_db::budget_permission_rows::JsonData;
use betterlite_router::complexity_scoring::tier::ComplexityTier;
use betterlite_router::tier_definitions::checks::TierChecks;
use betterlite_router::tier_definitions::error::TierDefinitionsError;
use betterlite_router::tier_definitions::model::TierSet;
use betterlite_server_base::key_fields::decode::TypedValue;
use betterlite_server_base::key_fields::error::DecodeError;

use crate::model_prompt_preview::decode_prompt_preview;

#[derive(Debug, thiserror::Error)]
pub enum LabelError {
    #[error("tier_labels must be a JSON object of tier name to display name")]
    NotAnObject,
    #[error("tier_labels values must be display-name strings")]
    NotText,
    #[error("tier_labels could not be read: {source}")]
    Decode {
        #[from]
        source: DecodeError,
    },
    #[error("tier_labels could not be validated: {source}")]
    Labels {
        #[from]
        source: TierDefinitionsError,
    },
}

// The router's labeled ladder after B374's rules: unknown tiers, blank labels, shadowed names and duplicates
// are rejected where the router would reject them, and unlabeled tiers keep their canonical names.
pub struct TierLabels(TierSet);

impl TierLabels {
    // the GET transport: the caller sends the JSON text of a tier name to display name object
    pub fn from_query_json(bytes: &[u8]) -> Result<Self, LabelError> {
        let TypedValue { json } = decode_prompt_preview(bytes)?;
        let JsonData::Object(fields) = json else {
            return Err(LabelError::NotAnObject);
        };
        let mut configured = BTreeMap::new();
        for (tier, value) in fields {
            let JsonData::String(label) = value else {
                return Err(LabelError::NotText);
            };
            configured.insert(tier, label);
        }
        Self::from_map(configured)
    }

    // the POST transport: pydantic already coerced the keys to ComplexityTier members at request parse
    pub fn from_known(configured: BTreeMap<ComplexityTier, String>) -> Result<Self, LabelError> {
        let named = configured
            .into_iter()
            .map(|(tier, label)| (tier.name().to_owned(), label))
            .collect();
        Self::from_map(named)
    }

    pub fn from_map(configured: BTreeMap<String, String>) -> Result<Self, LabelError> {
        let input = section::Config {
            tier_definitions: None,
            non_reasoning_tier: false,
            tier_labels: configured,
            tier_models: None,
        };
        Ok(Self(TierSet::resolve(&input, &TierChecks::default())?))
    }

    #[must_use]
    pub fn pairs(&self) -> Vec<(ComplexityTier, &str)> {
        self.0.labeled_tiers()
    }
}
