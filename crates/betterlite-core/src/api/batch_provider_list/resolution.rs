use betterlite_prompts::arguments::json::Json;
use betterlite_secret_managers::secret_lookup::live::LiveSecrets;
use secrecy::{ExposeSecret as _, SecretString};

use super::call::{
    AzureBatchListCall, AzureBatchListParams, BatchListProviderCall, OpenAiBatchListCall,
    VertexBatchListCall, XaiBatchListCall,
};
use super::error::BatchProviderListError;
use super::{BatchListProvider, BatchProviderList, BatchProviderListInput};
use crate::api::resource_sdk_settings::{ResourceSdkRequestOptions, ResourceSdkSettings};
use crate::genai_setup::params::VertexCredentials;

pub(super) fn request_options(input: &BatchProviderListInput) -> ResourceSdkRequestOptions {
    ResourceSdkRequestOptions {
        api_base: input.api_base.clone(),
        api_version: input.api_version.clone(),
        api_key: input.api_key.clone(),
        organization: input.organization.clone(),
        vertex_project: input.vertex_project.clone(),
        vertex_location: input.vertex_location.clone(),
        vertex_credentials: match input.vertex_credentials.as_ref() {
            Some(Json::Text(path)) => Some(SecretString::from(path.clone())),
            _ => None,
        },
    }
}

// LiteLLM declares vertex_credentials as a path string or an inline service-account object
async fn resolve_vertex_credentials(
    request: &ResourceSdkRequestOptions,
    input: &BatchProviderListInput,
    secrets: &LiveSecrets,
) -> Result<Option<VertexCredentials>, BatchProviderListError> {
    let credentials = input.vertex_credentials.as_ref();
    if let Some(Json::Object(account)) = credentials {
        return Ok(Some(VertexCredentials::ServiceAccount(account.clone())));
    }
    if let Some(Json::Bool(_) | Json::Number(_) | Json::List(_)) = credentials {
        return Err(BatchProviderListError::InvalidVertexCredentials);
    }
    // a path string is already on the request options, so the shared chain resolves it
    let path = ResourceSdkSettings::vertex_credential_text(request, secrets).await?;
    Ok(path.map(|text| VertexCredentials::Path(text.expose_secret().to_owned())))
}

fn azure_params(input: &BatchProviderListInput) -> AzureBatchListParams {
    AzureBatchListParams {
        api_key: input.api_key.clone(),
        api_base: input.api_base.clone(),
        api_version: input.api_version.clone(),
        max_retries: input.max_retries,
        timeout: input.timeout.clone(),
        azure_ad_token: input.azure_ad_token.clone(),
        tenant_id: input.tenant_id.clone(),
        client_id: input.client_id.clone(),
        client_secret: input.client_secret.clone(),
        azure_scope: input.azure_scope.clone(),
        azure_username: input.azure_username.clone(),
        azure_password: input.azure_password.clone(),
    }
}

impl BatchProviderList {
    pub(super) async fn provider_call(
        &self,
        input: &BatchProviderListInput,
        request: &ResourceSdkRequestOptions,
    ) -> Result<BatchListProviderCall, BatchProviderListError> {
        let provider = match &input.provider {
            BatchListProvider::Xai => BatchListProviderCall::Xai(Box::new(XaiBatchListCall {
                api_base: input.api_base.clone(),
                api_key: input.api_key.clone(),
            })),
            BatchListProvider::Azure => {
                let azure = self
                    .settings
                    .azure_credentials(request, &self.secrets)
                    .await?;
                BatchListProviderCall::Azure(Box::new(AzureBatchListCall {
                    api_base: azure.api_base,
                    api_key: azure.api_key,
                    api_version: azure.api_version,
                    max_retries: input.max_retries,
                    litellm_params: azure_params(input),
                }))
            }
            BatchListProvider::VertexAi => self.vertex_call(input, request).await?,
            BatchListProvider::OpenAi
            | BatchListProvider::HostedVllm
            | BatchListProvider::LitellmProxy => self.openai_call(request, input.max_retries),
            BatchListProvider::Other(provider) => {
                return Err(BatchProviderListError::UnsupportedProvider {
                    provider: provider.clone(),
                });
            }
        };
        Ok(provider)
    }

    async fn vertex_call(
        &self,
        input: &BatchProviderListInput,
        request: &ResourceSdkRequestOptions,
    ) -> Result<BatchListProviderCall, BatchProviderListError> {
        let target = self.settings.vertex_target(request, &self.secrets).await?;
        let vertex_credentials = resolve_vertex_credentials(request, input, &self.secrets).await?;
        Ok(BatchListProviderCall::VertexAi(Box::new(
            VertexBatchListCall {
                api_base: input.api_base.clone().unwrap_or_default(),
                vertex_project: target.project,
                vertex_location: target.location,
                vertex_credentials,
                max_retries: input.max_retries,
            },
        )))
    }

    fn openai_call(
        &self,
        request: &ResourceSdkRequestOptions,
        max_retries: Option<i64>,
    ) -> BatchListProviderCall {
        BatchListProviderCall::OpenAiCompatible(Box::new(OpenAiBatchListCall {
            api_base: self.settings.openai_base(request),
            api_key: self.settings.openai_api_key(request).cloned(),
            organization: self
                .settings
                .openai_organization(request)
                .map(str::to_owned),
            max_retries,
        }))
    }
}
