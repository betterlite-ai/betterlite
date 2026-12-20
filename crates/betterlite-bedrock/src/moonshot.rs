pub mod reply;

mod tests;

use crate::aws_settings::AUTHENTICATION_PARAMS;
use crate::bedrock_settings::{BedrockError, ErrorHeaders, HeaderError};
use crate::invoke_primitives::config::Params;
use crate::openai_invoke;
use betterlite_models::catalog::ModelCatalog;
use betterlite_models::lookup::info::{ModelInfoError, ModelQuery};
use betterlite_models::lookup::resolve::find_info;
use betterlite_openai::chat_content::{ChatContent, Mode};
use betterlite_openai::edenai_chat::ReasoningLookup;
use betterlite_openai::openai_base_config::{
    CatalogCapabilities, ConfigFamily, Headers, OpenAiConfig, OpenAiSettings,
};
use betterlite_openai::small_chat_hosts::moonshot::{self, MoonshotError, TransformInput};
use betterlite_prompts::arguments::json::Object;
use betterlite_tokenizer::model_capabilities::BEDROCK_NAMES;

pub const PROVIDER: &str = "bedrock";

pub struct Config {
    pub invoke: Params,
    pub gpt: OpenAiConfig,
}

impl Default for Config {
    fn default() -> Self {
        Self {
            invoke: Params::new(),
            gpt: OpenAiConfig {
                family: ConfigFamily::Other,
                api_key: None,
                headers: Headers::new(),
                settings: OpenAiSettings::default(),
            },
        }
    }
}

impl TryFrom<OpenAiSettings> for Config {
    type Error = serde_json::Error;

    fn try_from(settings: OpenAiSettings) -> Result<Self, Self::Error> {
        // Invoke stores its defaults as raw parameters, GPT keeps the typed settings.
        let invoke = serde_json::from_slice(&serde_json::to_vec(&settings)?)?;
        let mut gpt = Self::default().gpt;
        gpt.settings = settings;
        Ok(Self { invoke, gpt })
    }
}

pub struct Catalog<'models> {
    pub openai: &'models CatalogCapabilities,
    pub models: &'models ModelCatalog,
}

impl ReasoningLookup for Catalog<'_> {
    type Error = ModelInfoError;

    fn supports_reasoning(&self, model: &str) -> Result<bool, Self::Error> {
        let query = ModelQuery {
            model,
            provider: Some(moonshot::PROVIDER),
        };
        let info = find_info(self.models, &BEDROCK_NAMES, &query)?;
        Ok(info
            .and_then(|entry| entry.capabilities.supports_reasoning)
            .unwrap_or(false))
    }
}

impl Config {
    pub const ERROR_CLASS: fn(String, u16, ErrorHeaders) -> Result<BedrockError, HeaderError> =
        openai_invoke::error_class;

    #[must_use]
    pub fn supported_params(
        &self,
        model: &str,
        catalog: &CatalogCapabilities,
    ) -> Vec<&'static str> {
        let mut names = self.gpt.supported_params(model, catalog);
        names.retain(|name| !matches!(*name, "functions" | "stop"));
        names
    }

    pub fn map_params(
        &self,
        model: &str,
        requested: &Object,
        existing: &mut Object,
        catalog: &Catalog<'_>,
    ) {
        let names = self.supported_params(model, catalog.openai);
        let mut selected = Object::new();
        for (key, value) in requested {
            if !names.contains(&key.as_str()) {
                continue;
            }
            // Native preview filtering would otherwise discard both of these Bedrock options.
            if matches!(key.as_str(), "tools" | "tool_choice") {
                existing.insert(key.clone(), value.clone());
            } else {
                selected.insert(key.clone(), value.clone());
            }
        }
        moonshot::map_openai_params(catalog, model, &selected, existing, catalog.openai);
    }
}

#[must_use]
pub fn model_id(model: &str) -> &str {
    let route = model.strip_prefix("bedrock/").unwrap_or(model);
    let id = route.strip_prefix("invoke/").unwrap_or(route);
    if id.starts_with("arn:") {
        return id;
    }
    id.split_once('/').map_or(id, |(_, suffix)| suffix)
}

pub fn transform_request(
    catalog: &Catalog<'_>,
    input: &ChatContent<'_>,
    mode: Mode,
) -> Result<Object, MoonshotError> {
    let mut inference = input
        .optional_params
        .iter()
        .filter(|(name, _)| !AUTHENTICATION_PARAMS.contains(&name.as_str()))
        .map(|(name, value)| (name.clone(), value.clone()))
        .collect();
    let request = TransformInput {
        model: model_id(input.model),
        messages: input.messages,
        optional_params: &mut inference,
        environment: input.environment,
        downloads: input.downloads,
    };
    moonshot::transform_request(catalog, request, mode)
}

#[must_use]
pub fn extract_reasoning(content: &str) -> (Option<&str>, &str) {
    let Some((reasoning, answer)) = content
        .strip_prefix("<reasoning>")
        .and_then(|tagged| tagged.split_once("</reasoning>"))
    else {
        return (None, content);
    };
    // The pinned strip also recognizes the four ASCII information separators.
    let whitespace = |ch: char| ch.is_whitespace() || ('\u{1c}'..='\u{1f}').contains(&ch);
    (
        Some(reasoning.trim_matches(whitespace)),
        answer.trim_matches(whitespace),
    )
}
