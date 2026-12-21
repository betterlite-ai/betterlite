use std::future::{Future, ready};

use betterlite_config::types::Config;
use betterlite_models::lemonade_model_metadata::{
    self, DeploymentCredentials, LemonadeCredentials, ModelInfoReplyError,
};
use betterlite_models::model_metadata_resolution::dynamic::DynamicMetadataSource;
use betterlite_models::ollama_model_metadata::reply::OllamaMetadataError;
use betterlite_models::ollama_model_metadata::{
    KnownModelNames, LiteLlmGlobals, OllamaModelInfo, OllamaSettings,
};
use betterlite_models::provider_metadata_factory::adapters::DynamicModelInfo;
use secrecy::SecretString;
use serde::Serialize;
use serde_json::value::{RawValue, to_raw_value};
use tokio::runtime::Handle;
use tokio::task::block_in_place;

use super::ProxiedClient;
use super::model_info::MODEL_INFO_TIMEOUT;

#[derive(Clone, Debug, Default)]
pub struct SelfHostedCredentials {
    pub ollama: OllamaSettings,
    pub globals: LiteLlmGlobals,
    pub lemonade: LemonadeCredentials,
}

impl SelfHostedCredentials {
    #[must_use]
    pub fn from_config(config: &Config) -> Self {
        let settings = &config.sections.self_hosted_dispatch;
        Self {
            ollama: OllamaSettings {
                api_key: settings.ollama_api_key.clone(),
                api_base: settings.ollama_api_base.clone(),
            },
            // litellm.openai_key stays out of the chain so the OpenAI key never reaches an Ollama server
            globals: LiteLlmGlobals {
                api_key: settings.api_key.clone(),
                openai_key: None,
                secret_manager_api_key: None,
            },
            lemonade: LemonadeCredentials {
                api_base: config.sections.lemonade_model_metadata.api_base.clone(),
                api_key: settings.lemonade_api_key.clone(),
                lemonade_key: settings.lemonade_key.clone(),
            },
        }
    }
}

#[derive(Debug, thiserror::Error)]
pub enum SelfHostedMetadataError {
    #[error("the Ollama model info lookup failed: {0}")]
    Ollama(#[from] OllamaMetadataError),
    #[error("the Lemonade model info lookup failed: {0}")]
    Lemonade(#[from] ModelInfoReplyError),
    #[error(transparent)]
    Encode(#[from] serde_json::Error),
}

pub struct SelfHostedMetadata<'call> {
    pub client: &'call ProxiedClient,
    pub credentials: &'call SelfHostedCredentials,
    pub known: &'call dyn KnownModelNames,
}

fn encode_record<T>(info: &T) -> Result<Option<Box<RawValue>>, SelfHostedMetadataError>
where
    T: Serialize,
{
    to_raw_value(info)
        .map(Some)
        .map_err(SelfHostedMetadataError::Encode)
}

impl DynamicMetadataSource for SelfHostedMetadata<'_> {
    type Error = SelfHostedMetadataError;

    fn get_model_info(
        &self,
        adapter: DynamicModelInfo,
        model: &str,
        api_base: Option<&str>,
        api_key: Option<&SecretString>,
    ) -> impl Future<Output = Result<Option<Box<RawValue>>, SelfHostedMetadataError>> + Send {
        let resolver = OllamaModelInfo {
            settings: &self.credentials.ollama,
            globals: &self.credentials.globals,
            known: self.known,
            transport: self.client,
        };
        let result = match adapter {
            DynamicModelInfo::Ollama => resolver
                .get_model_info(model, api_base, api_key)
                .map_err(SelfHostedMetadataError::Ollama)
                .and_then(|record| record.map_or(Ok(None), |info| encode_record(&info))),
            DynamicModelInfo::Lemonade => block_in_place(|| {
                Handle::current().block_on(lemonade_model_metadata::get_model_info(
                    self.client,
                    &self.credentials.lemonade,
                    model,
                    DeploymentCredentials { api_base, api_key },
                    MODEL_INFO_TIMEOUT,
                ))
            })
            .map_err(SelfHostedMetadataError::Lemonade)
            .and_then(|info| encode_record(&info)),
        };
        ready(result)
    }
}

mod tests;
