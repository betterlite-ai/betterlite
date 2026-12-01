use betterlite_models::catalog::ModelCatalog;
use betterlite_models::lookup::capabilities::CapabilityFlag;
use betterlite_models::lookup::info::{ModelInfoError, ModelQuery};
use betterlite_models::lookup::resolve::find_info;
use betterlite_tokenizer::model_capabilities::BEDROCK_NAMES;
use thiserror::Error;

use super::CapabilityLookup;

const PROVIDER: &str = "perplexity";

#[derive(Debug, Error)]
pub enum LookupError {
    #[error(transparent)]
    Catalog(#[from] ModelInfoError),
}

fn flag(catalog: &ModelCatalog, model: &str, wanted: CapabilityFlag) -> Result<bool, LookupError> {
    let query = ModelQuery {
        model,
        provider: Some(PROVIDER),
    };
    let found = find_info(catalog, &BEDROCK_NAMES, &query)?;
    Ok(found.is_some_and(|info| info.capabilities.get(wanted) == Some(true)))
}

// litellm.supports_reasoning and supports_web_search over the bundled cost map.
impl CapabilityLookup for ModelCatalog {
    type Error = LookupError;

    fn supports_reasoning(&self, model: &str) -> Result<bool, Self::Error> {
        flag(self, model, CapabilityFlag::Reasoning)
    }

    fn supports_web_search(&self, model: &str) -> Result<bool, Self::Error> {
        flag(self, model, CapabilityFlag::WebSearch)
    }
}
