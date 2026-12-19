use betterlite_config::loader::EnvironmentLookup;
use betterlite_models::identity::provider_id::ProviderId;
use betterlite_models::provider_metadata_factory::adapters::StatelessAdapter;
use betterlite_models::provider_metadata_factory::selection::{ProviderModelMetadata, select};
use betterlite_openai::hosted_vllm::passthrough::model_info::VllmModelInfo;
use betterlite_openai::openai_base_config::Headers;
use secrecy::SecretString;

// BaseLLMModelInfo's two methods the factory route calls, with the model fixed at None
pub trait ProviderInfo: Send + Sync {
    fn get_api_base(&self) -> Option<String>;
    fn validate_environment(&self, api_key: Option<&SecretString>) -> Headers;
}

// ProviderConfigManager.get_provider_model_info(model=None): None is a provider with no config, the error an LlmProviders name that does not exist
pub trait ProviderInfoLookup: Send + Sync {
    fn provider_info(
        &self,
        provider: &str,
    ) -> Result<Option<Box<dyn ProviderInfo + '_>>, UnknownProvider>;
}

#[derive(Debug, thiserror::Error)]
#[error("the provider {provider} is not a known provider")]
pub struct UnknownProvider {
    pub provider: String,
}

// B2220 selects these config classes, but their api base and header rules are the provider crates' and no current caller of the factory route reaches them
pub struct DefaultProviderInfo;

impl ProviderInfo for DefaultProviderInfo {
    fn get_api_base(&self) -> Option<String> {
        None
    }

    // this config has no ported header rule, so every input answers the same empty map
    #[cfg_attr(test, mutants::skip)]
    fn validate_environment(&self, _api_key: Option<&SecretString>) -> Headers {
        Headers::new()
    }
}

// VLLMModelInfo: VLLM_API_BASE when the environment sets it, and the x-api-key header from the key
pub struct VllmProviderInfo<'environment> {
    pub environment: &'environment (dyn EnvironmentLookup + Sync),
}

impl ProviderInfo for VllmProviderInfo<'_> {
    fn get_api_base(&self) -> Option<String> {
        VllmModelInfo {
            environment: self.environment,
        }
        .get_api_base(None)
        .ok()
    }

    fn validate_environment(&self, api_key: Option<&SecretString>) -> Headers {
        let mut headers = Headers::new();
        VllmModelInfo {
            environment: self.environment,
        }
        .validate_environment(&mut headers, api_key);
        headers
    }
}

// the factory answers which config classes exist; VLLM is the one whose api base and headers this module ports
pub struct KnownProviderConfigs<'environment> {
    pub environment: &'environment (dyn EnvironmentLookup + Sync),
}

impl ProviderInfoLookup for KnownProviderConfigs<'_> {
    fn provider_info(
        &self,
        provider: &str,
    ) -> Result<Option<Box<dyn ProviderInfo + '_>>, UnknownProvider> {
        let known = provider
            .parse::<ProviderId>()
            .map_err(|_error| UnknownProvider {
                provider: provider.to_owned(),
            })?;
        match select(None, known) {
            None => Ok(None),
            Some(ProviderModelMetadata::Stateless(StatelessAdapter::Vllm)) => {
                Ok(Some(Box::new(VllmProviderInfo {
                    environment: self.environment,
                })))
            }
            Some(
                ProviderModelMetadata::FireworksAi(_)
                | ProviderModelMetadata::Xai
                | ProviderModelMetadata::Ollama
                | ProviderModelMetadata::Lemonade(_)
                | ProviderModelMetadata::AzureAi(_)
                | ProviderModelMetadata::Stateless(
                    StatelessAdapter::OpenAi
                    | StatelessAdapter::Gemini
                    | StatelessAdapter::VertexAi
                    | StatelessAdapter::LitellmProxy
                    | StatelessAdapter::Topaz
                    | StatelessAdapter::Anthropic
                    | StatelessAdapter::Clarifai
                    | StatelessAdapter::EdenAi
                    | StatelessAdapter::Bedrock,
                ),
            ) => Ok(Some(Box::new(DefaultProviderInfo))),
        }
    }
}
