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

impl SelfHostedMetadata<'_> {
    fn resolve(
        &self,
        adapter: DynamicModelInfo,
        model: &str,
        api_base: Option<&str>,
        api_key: Option<&SecretString>,
    ) -> Result<Option<Box<RawValue>>, SelfHostedMetadataError> {
        match adapter {
            DynamicModelInfo::Ollama => self.ollama_info(model, api_base, api_key),
            DynamicModelInfo::Lemonade => self.lemonade_info(model, api_base, api_key),
        }
    }

    fn ollama_info(
        &self,
        model: &str,
        api_base: Option<&str>,
        api_key: Option<&SecretString>,
    ) -> Result<Option<Box<RawValue>>, SelfHostedMetadataError> {
        let resolver = OllamaModelInfo {
            settings: &self.credentials.ollama,
            globals: &self.credentials.globals,
            known: self.known,
            transport: self.client,
        };
        let Some(info) = resolver.get_model_info(model, api_base, api_key)? else {
            return Ok(None);
        };
        Ok(Some(to_raw_value(&info)?))
    }

    fn lemonade_info(
        &self,
        model: &str,
        api_base: Option<&str>,
        api_key: Option<&SecretString>,
    ) -> Result<Option<Box<RawValue>>, SelfHostedMetadataError> {
        let deployment = DeploymentCredentials { api_base, api_key };
        let info = block_in_place(|| {
            Handle::current().block_on(lemonade_model_metadata::get_model_info(
                self.client,
                &self.credentials.lemonade,
                model,
                deployment,
                MODEL_INFO_TIMEOUT,
            ))
        })?;
        Ok(Some(to_raw_value(&info)?))
    }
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
        ready(self.resolve(adapter, model, api_base, api_key))
    }
}

mod tests;
