use betterlite_config::sections::batch_provider_read::Settings;
use betterlite_openai::api::batch_records::RetrieveBatchRequest;
use betterlite_openai::batches::sdk::Timeout;
use betterlite_prompts::arguments::json::Json;
use betterlite_secret_managers::secret_lookup::live::LiveSecrets;
use secrecy::{ExposeSecret as _, SecretString};

use super::BatchProviderReadInput;
use super::call::{
    AnthropicBatchReadCall, AwsCredentials, AzureBatchReadCall, AzureReadParams,
    OpenAiBatchReadCall, ProviderConfigReadCall, VertexBatchReadCall, VertexReadCredentials,
};
use super::error::ReadCallError;
use crate::api::resource_sdk_settings::live_chains::live_value;
use crate::api::resource_sdk_settings::{ResourceSdkRequestOptions, ResourceSdkSettings};

// base_llm_http_handler.retrieve_batch, which the configured Bedrock and Mistral providers reach
pub(super) fn provider_config(
    input: &BatchProviderReadInput,
    model: &str,
    timeout: Timeout,
    aws: AwsCredentials,
) -> ProviderConfigReadCall {
    ProviderConfigReadCall {
        provider: input.provider.clone(),
        model: model.to_owned(),
        batch_id: input.batch_id.clone(),
        headers: input
            .extra_headers
            .clone()
            .unwrap_or_default()
            .into_iter()
            .collect(),
        api_base: input.optional_params.api_base.clone(),
        api_key: input.optional_params.api_key.clone(),
        aws,
        timeout,
        is_async: input.aretrieve_batch,
    }
}

// the shared chains resolved once for the provider branch that reads them
pub(super) struct Resolution<'read> {
    input: &'read BatchProviderReadInput,
    settings: &'read Settings,
    resources: ResourceSdkSettings,
    options: ResourceSdkRequestOptions,
    request: RetrieveBatchRequest,
}

impl<'read> Resolution<'read> {
    pub(super) fn new(input: &'read BatchProviderReadInput, settings: &'read Settings) -> Self {
        let params = &input.optional_params;
        // an inline service-account object is resolved separately; a path is the shared chain's input
        let path = match params.vertex_credentials.as_ref() {
            Some(Json::Text(path)) => Some(SecretString::from(path.clone())),
            _ => None,
        };
        let options = ResourceSdkRequestOptions {
            api_base: params.api_base.clone(),
            api_version: params.api_version.clone(),
            api_key: params.api_key.clone(),
            organization: params.organization.clone(),
            vertex_project: params.vertex_project.clone(),
            vertex_location: params.vertex_location.clone(),
            vertex_credentials: path,
        };
        Self {
            input,
            settings,
            resources: ResourceSdkSettings::from(&settings.resources),
            options,
            request: RetrieveBatchRequest {
                batch_id: Some(input.batch_id.clone()),
                extra_headers: input.extra_headers.clone(),
                extra_body: input.extra_body.clone(),
                timeout: None,
            },
        }
    }

    // OpenAIBatchesAPI.retrieve_batch
    pub(super) fn openai(&self, timeout: Timeout) -> OpenAiBatchReadCall {
        let api_base = self.resources.openai_base(&self.options);
        let api_key = self.resources.openai_api_key(&self.options).cloned();
        let organization = self.resources.openai_organization(&self.options);
        OpenAiBatchReadCall {
            request: self.request.clone(),
            api_base,
            api_key,
            organization: organization.map(str::to_owned),
            timeout,
            max_retries: self.input.optional_params.max_retries,
            is_async: self.input.aretrieve_batch,
        }
    }

    // AzureBatchesAPI.retrieve_batch
    pub(super) async fn azure(
        &self,
        timeout: Timeout,
        secrets: &LiveSecrets,
    ) -> Result<AzureBatchReadCall, ReadCallError> {
        let params = &self.input.optional_params;
        let credentials = self
            .resources
            .azure_credentials(&self.options, secrets)
            .await
            .map_err(ReadCallError::Secret)?;
        Ok(AzureBatchReadCall {
            request: self.request.clone(),
            api_base: credentials.api_base,
            api_key: credentials.api_key,
            api_version: credentials.api_version,
            timeout,
            max_retries: params.max_retries,
            // the client constructor reads the raw kwargs, not the resolved chain
            litellm_params: AzureReadParams {
                api_key: params.api_key.clone(),
                api_base: params.api_base.clone(),
                api_version: params.api_version.clone(),
                max_retries: params.max_retries,
                timeout: params.timeout.clone(),
                azure_ad_token: params.azure_ad_token.clone(),
                tenant_id: params.tenant_id.clone(),
                client_id: params.client_id.clone(),
                client_secret: params.client_secret.clone(),
                azure_scope: params.azure_scope.clone(),
                azure_username: params.azure_username.clone(),
                azure_password: params.azure_password.clone(),
            },
            is_async: self.input.aretrieve_batch,
        })
    }

    // VertexAIBatchPrediction.retrieve_batch
    pub(super) async fn vertex(
        &self,
        timeout: Timeout,
        secrets: &LiveSecrets,
    ) -> Result<VertexBatchReadCall, ReadCallError> {
        let params = &self.input.optional_params;
        let target = self
            .resources
            .vertex_target(&self.options, secrets)
            .await
            .map_err(ReadCallError::Secret)?;
        Ok(VertexBatchReadCall {
            batch_id: self.input.batch_id.clone(),
            api_base: params.api_base.clone().unwrap_or_default(),
            vertex_project: target.project,
            vertex_location: target.location,
            vertex_credentials: self.vertex_credentials(secrets).await?,
            timeout,
            max_retries: params.max_retries,
            is_async: self.input.aretrieve_batch,
        })
    }

    // LiteLLM declares vertex_credentials as a path string or the inline service-account fields
    async fn vertex_credentials(
        &self,
        secrets: &LiveSecrets,
    ) -> Result<Option<VertexReadCredentials>, ReadCallError> {
        match self.input.optional_params.vertex_credentials.as_ref() {
            Some(Json::Object(account)) => Ok(Some(VertexReadCredentials::ServiceAccount(
                Box::new(account.clone()),
            ))),
            Some(Json::Bool(_) | Json::Number(_) | Json::List(_)) => {
                Err(ReadCallError::InvalidVertexCredentials)
            }
            Some(Json::Text(_) | Json::Null) | None => {
                let path = ResourceSdkSettings::vertex_credential_text(&self.options, secrets)
                    .await
                    .map_err(ReadCallError::Secret)?;
                Ok(path.map(VertexReadCredentials::Path))
            }
        }
    }

    // AnthropicBatchesHandler.retrieve_batch
    pub(super) async fn anthropic(
        &self,
        timeout: Timeout,
        secrets: &LiveSecrets,
    ) -> Result<AnthropicBatchReadCall, ReadCallError> {
        let params = &self.input.optional_params;
        let shared = &self.settings.resources;
        let bases = [params.api_base.as_deref(), shared.api_base.as_deref()];
        let base_names = ["ANTHROPIC_API_BASE", "ANTHROPIC_BASE_URL"];
        let api_base = live_value(secrets, &bases, &base_names)
            .await
            .map_err(ReadCallError::Secret)?;
        // the branch falls back through litellm.azure_key as well, a copy-paste the source keeps
        let keys = [
            params.api_key.as_ref().map(SecretString::expose_secret),
            shared.api_key.as_ref().map(SecretString::expose_secret),
            shared.azure_key.as_ref().map(SecretString::expose_secret),
        ];
        let api_key = live_value(secrets, &keys, &["ANTHROPIC_API_KEY"])
            .await
            .map_err(ReadCallError::Secret)?;
        Ok(AnthropicBatchReadCall {
            batch_id: self.input.batch_id.clone(),
            api_base: api_base.map(|base| base.expose_secret().to_owned()),
            api_key,
            timeout,
            max_retries: params.max_retries,
            is_async: self.input.aretrieve_batch,
        })
    }
}
