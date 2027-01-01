use std::convert::Infallible;

use betterlite_models::full_model_metadata::parameters::SupportedParameterSource;
use betterlite_models::identity::provider_id::ProviderId;
use betterlite_models::model_metadata_resolution::names::ModelCostMap;
use betterlite_models::resolution::{
    ProviderIdentity, ResolutionContext, ResolutionRequest, resolve,
};
use betterlite_openai::openai_base_config::CatalogCapabilities;
use betterlite_provider::api::chat_params::ChatParams;

const OLLAMA_PARAMS: &[&str] = &[
    "max_tokens",
    "stream",
    "top_p",
    "temperature",
    "seed",
    "frequency_penalty",
    "stop",
    "response_format",
    "max_completion_tokens",
    "reasoning_effort",
];

const OLLAMA_CHAT_PARAMS: &[&str] = &[
    "max_tokens",
    "max_completion_tokens",
    "stream",
    "top_p",
    "temperature",
    "seed",
    "frequency_penalty",
    "stop",
    "tools",
    "tool_choice",
    "functions",
    "response_format",
    "reasoning_effort",
];

pub(super) struct RouterParameters<'call, 'resolution> {
    pub openai: Option<&'call CatalogCapabilities>,
    pub resolution: &'call ResolutionContext<'resolution>,
    pub cost_map: &'call ModelCostMap,
}

impl SupportedParameterSource for RouterParameters<'_, '_> {
    type Error = Infallible;

    fn supported_openai_params(
        &self,
        model: &str,
        custom_llm_provider: Option<&str>,
    ) -> Result<Option<Vec<String>>, Infallible> {
        let chat = ChatParams {
            resolution: self.resolution,
            cost_map: self.cost_map,
        };
        if let Some(catalog) = self.openai {
            return Ok(chat.supported_with_catalog(model, custom_llm_provider, None, catalog));
        }
        let request = ResolutionRequest {
            model,
            custom_llm_provider,
            api_base: None,
            api_key: None,
        };
        let provider = resolve(&request, self.resolution)
            .ok()
            .map(|resolved| resolved.provider);
        let parameters = match provider {
            Some(ProviderIdentity::Known(ProviderId::Ollama)) => Some(OLLAMA_PARAMS),
            Some(ProviderIdentity::Known(ProviderId::OllamaChat)) => Some(OLLAMA_CHAT_PARAMS),
            Some(
                ProviderIdentity::Anyscale
                | ProviderIdentity::Custom(_)
                | ProviderIdentity::Known(_),
            )
            | None => {
                return chat.supported_openai_params(model, custom_llm_provider);
            }
        };
        Ok(parameters.map(|names| names.iter().map(|name| (*name).to_owned()).collect()))
    }
}
