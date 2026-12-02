use betterlite_models::catalog::ModelCatalog;
use betterlite_models::lookup::capabilities::CapabilityFlag;
use betterlite_models::lookup::info::{ModelInfoError, ModelQuery};
use betterlite_models::lookup::resolve::find_info;
use betterlite_tokenizer::model_capabilities::BEDROCK_NAMES;
use thiserror::Error;

#[derive(Debug, Error)]
#[error("the {name} capability lookup for {model} failed: {source}")]
pub struct CapabilityError {
    pub name: &'static str,
    pub model: String,
    #[source]
    pub source: ModelInfoError,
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

// The capability's LiteLLM name, which a failed lookup reports.
const fn flag_name(wanted: CapabilityFlag) -> &'static str {
    match wanted {
        CapabilityFlag::Vision => "supports_vision",
        CapabilityFlag::FunctionCalling => "supports_function_calling",
        CapabilityFlag::ToolChoice => "supports_tool_choice",
        CapabilityFlag::ResponseSchema => "supports_response_schema",
        CapabilityFlag::PromptCaching => "supports_prompt_caching",
        CapabilityFlag::Reasoning => "supports_reasoning",
        CapabilityFlag::WebSearch => "supports_web_search",
        CapabilityFlag::PdfInput => "supports_pdf_input",
    }
}

fn flag(
    catalog: &ModelCatalog,
    model: &str,
    provider: &str,
    wanted: CapabilityFlag,
) -> Result<bool, CapabilityError> {
    let query = ModelQuery {
        model,
        provider: Some(provider),
    };
    let found = find_info(catalog, &BEDROCK_NAMES, &query).map_err(|error| CapabilityError {
        name: flag_name(wanted),
        model: model.to_owned(),
        source: error,
    })?;
    Ok(found.is_some_and(|info| info.capabilities.get(wanted) == Some(true)))
}

// litellm.supports_web_search, supports_reasoning and supports_response_schema over the bundled cost map.
impl GroqCapabilities for ModelCatalog {
    fn supports_web_search(&self, model: &str, provider: &str) -> Result<bool, CapabilityError> {
        flag(self, model, provider, CapabilityFlag::WebSearch)
    }

    fn supports_reasoning(&self, model: &str, provider: &str) -> Result<bool, CapabilityError> {
        flag(self, model, provider, CapabilityFlag::Reasoning)
    }

    fn supports_response_schema(
        &self,
        model: &str,
        provider: &str,
    ) -> Result<bool, CapabilityError> {
        flag(self, model, provider, CapabilityFlag::ResponseSchema)
    }
}
