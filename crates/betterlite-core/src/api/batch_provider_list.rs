pub mod call;
pub mod error;
mod resolution;
mod timeout;

#[path = "batch_provider_list/tests.rs"]
mod tests;

use betterlite_config::sections::batch_provider_list::Settings as ConfiguredSettings;
use betterlite_openai::batches::sdk::TimeoutPhases;
use betterlite_prompts::arguments::json::Json;
use betterlite_secret_managers::secret_lookup::live::LiveSecrets;
use secrecy::SecretString;
use serde::Deserialize;

use crate::api::resource_sdk_settings::ResourceSdkSettings;
use call::{BatchListWindow, BatchProviderListCall};
use error::BatchProviderListError;
use timeout::resolve_timeout;

#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(from = "String")]
pub enum BatchListProvider {
    Azure,
    HostedVllm,
    LitellmProxy,
    OpenAi,
    VertexAi,
    Xai,
    Other(String),
}

impl From<String> for BatchListProvider {
    fn from(name: String) -> Self {
        let known = [
            Self::Azure,
            Self::HostedVllm,
            Self::LitellmProxy,
            Self::OpenAi,
            Self::VertexAi,
            Self::Xai,
        ];
        let matched = known
            .into_iter()
            .find(|provider| provider.name() == name.as_str());
        matched.unwrap_or(Self::Other(name))
    }
}

impl BatchListProvider {
    #[must_use]
    pub fn name(&self) -> &str {
        match self {
            Self::Azure => "azure",
            Self::HostedVllm => "hosted_vllm",
            Self::LitellmProxy => "litellm_proxy",
            Self::OpenAi => "openai",
            Self::VertexAi => "vertex_ai",
            Self::Xai => "xai",
            Self::Other(name) => name,
        }
    }

    // LiteLLM keeps an httpx.Timeout only for openai and azure, and reads it for every other provider
    #[must_use]
    pub const fn supports_httpx_timeout(&self) -> bool {
        match self {
            Self::Azure | Self::OpenAi => true,
            Self::HostedVllm | Self::LitellmProxy | Self::VertexAi | Self::Xai | Self::Other(_) => {
                false
            }
        }
    }
}

const fn default_provider() -> BatchListProvider {
    BatchListProvider::OpenAi
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct BatchProviderListInput {
    #[serde(default = "default_provider")]
    pub provider: BatchListProvider,
    #[serde(default)]
    pub after: Option<String>,
    #[serde(default)]
    pub limit: Option<i64>,
    #[serde(default)]
    pub alist_batches: bool,
    #[serde(default)]
    pub api_key: Option<SecretString>,
    #[serde(default)]
    pub api_base: Option<String>,
    #[serde(default)]
    pub api_version: Option<String>,
    #[serde(default)]
    pub organization: Option<String>,
    #[serde(default)]
    pub timeout: Option<BatchListTimeoutValue>,
    #[serde(default)]
    pub request_timeout: Option<f64>,
    #[serde(default)]
    pub max_retries: Option<i64>,
    #[serde(default)]
    pub vertex_project: Option<String>,
    #[serde(default)]
    pub vertex_location: Option<String>,
    #[serde(default)]
    pub vertex_credentials: Option<Json>,
    #[serde(default)]
    pub azure_ad_token: Option<SecretString>,
    #[serde(default)]
    pub tenant_id: Option<String>,
    #[serde(default)]
    pub client_id: Option<String>,
    #[serde(default)]
    pub client_secret: Option<SecretString>,
    #[serde(default)]
    pub azure_scope: Option<String>,
    #[serde(default)]
    pub azure_username: Option<String>,
    #[serde(default)]
    pub azure_password: Option<SecretString>,
}

// the declared type is float | str | httpx.Timeout | None, and only a str is converted
#[derive(Debug, Clone, Deserialize)]
#[serde(untagged)]
pub enum BatchListTimeoutValue {
    Seconds(f64),
    Text(String),
    Phases(TimeoutPhases),
}

#[derive(Debug, Clone)]
pub struct BatchProviderListResult {
    pub call: BatchProviderListCall,
    pub is_async: bool,
}

#[derive(Clone)]
pub struct BatchProviderList {
    pub settings: ResourceSdkSettings,
    pub secrets: LiveSecrets,
}

impl From<ConfiguredSettings> for ResourceSdkSettings {
    fn from(settings: ConfiguredSettings) -> Self {
        Self {
            api_base: settings.api_base,
            api_version: settings.api_version,
            api_key: settings.api_key,
            openai_key: settings.openai_key,
            azure_key: settings.azure_key,
            azure_ad_token: settings.azure_ad_token,
            organization: settings.organization,
            vertex_project: settings.vertex_project,
            vertex_location: settings.vertex_location,
            openai_base_url: settings.openai_base_url,
            openai_api_base: settings.openai_api_base,
            openai_api_key: settings.openai_api_key,
            openai_organization: settings.openai_organization,
            azure_api_base: settings.azure_api_base,
            azure_api_version: settings.azure_api_version,
            azure_openai_api_key: settings.azure_openai_api_key,
            azure_api_key: settings.azure_api_key,
            vertexai_project: settings.vertexai_project,
            vertexai_location: settings.vertexai_location,
            vertexai_credentials: settings.vertexai_credentials,
        }
    }
}

impl BatchProviderList {
    pub async fn run(
        &self,
        input: &BatchProviderListInput,
    ) -> Result<BatchProviderListResult, BatchProviderListError> {
        let request = resolution::request_options(input);
        Ok(BatchProviderListResult {
            call: BatchProviderListCall {
                window: BatchListWindow {
                    after: input.after.clone(),
                    limit: input.limit,
                    timeout: resolve_timeout(input, input.provider.supports_httpx_timeout())?,
                },
                provider: resolution::provider_call(self, input, &request).await?,
            },
            is_async: input.alist_batches,
        })
    }
}
