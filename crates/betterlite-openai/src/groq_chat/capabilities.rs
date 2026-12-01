use betterlite_models::catalog::ModelCatalog;
use betterlite_models::lookup::capabilities::CapabilityFlag;
use betterlite_models::lookup::info::ModelQuery;
use betterlite_models::lookup::resolve::find_info;
use betterlite_tokenizer::model_capabilities::BEDROCK_NAMES;
use thiserror::Error;

#[derive(Debug, Error)]
#[error("the {name} capability lookup for {model} failed: {message}")]
pub struct CapabilityError {
    pub name: &'static str,
    pub model: String,
    pub message: String,
}

// B2221 owns the catalog reads behind these; a failing lookup is reported so the caller decides between a debug log and an error
pub trait GroqCapabilities {
    fn supports_web_search(&self, model: &str, provider: &str) -> Result<bool, CapabilityError>;
    fn supports_reasoning(&self, model: &str, provider: &str) -> Result<bool, CapabilityError>;
    fn supports_response_schema(
        &self,
        model: &str,
        provider: &str,
    ) -> Result<bool, CapabilityError>;
}

fn flag(
    catalog: &ModelCatalog,
    name: &'static str,
    model: &str,
    provider: &str,
    wanted: CapabilityFlag,
) -> Result<bool, CapabilityError> {
    let query = ModelQuery {
        model,
        provider: Some(provider),
    };
    let found = find_info(catalog, &BEDROCK_NAMES, &query).map_err(|error| CapabilityError {
        name,
        model: model.to_owned(),
        message: error.to_string(),
    })?;
    Ok(found.is_some_and(|info| info.capabilities.get(wanted) == Some(true)))
}

// litellm.supports_web_search, supports_reasoning and supports_response_schema over the bundled cost map.
impl GroqCapabilities for ModelCatalog {
    fn supports_web_search(&self, model: &str, provider: &str) -> Result<bool, CapabilityError> {
        flag(
            self,
            "supports_web_search",
            model,
            provider,
            CapabilityFlag::WebSearch,
        )
    }

    fn supports_reasoning(&self, model: &str, provider: &str) -> Result<bool, CapabilityError> {
        flag(
            self,
            "supports_reasoning",
            model,
            provider,
            CapabilityFlag::Reasoning,
        )
    }

    fn supports_response_schema(
        &self,
        model: &str,
        provider: &str,
    ) -> Result<bool, CapabilityError> {
        flag(
            self,
            "supports_response_schema",
            model,
            provider,
            CapabilityFlag::ResponseSchema,
        )
    }
}
