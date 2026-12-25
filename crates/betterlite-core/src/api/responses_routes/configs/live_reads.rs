use std::collections::BTreeMap;

use betterlite_models::identity::provider_id::ProviderId;
use betterlite_models::json_provider_registry::JSONProviderRegistry;
use betterlite_openai::json_provider_policy::responses::ResponsesPolicy;
use betterlite_openai::response_events::{
    ApiKeySources, ResponsesProvider, get_complete_url, validate_environment,
};
use secrecy::{ExposeSecret, SecretString};

use crate::api::responses_compact_http::error::ConfigFailure;
use crate::api::responses_create_http::config::{CreateParams, Headers};
use crate::api::responses_read_http::config::NoWorkloadIdentity;

use super::subscription::failure;
use super::{Kind, ResponsesProviderConfig};

impl ResponsesProviderConfig<'_> {
    pub(super) const fn provider(&self) -> ProviderId {
        if let Some(provider) = self.json_provider {
            return provider;
        }
        match self.kind {
            Kind::OpenAi => ProviderId::Openai,
            Kind::HostedVllm => ProviderId::HostedVllm,
            Kind::Chatgpt => ProviderId::Chatgpt,
            Kind::GithubCopilot => ProviderId::GithubCopilot,
        }
    }

    // get_secret_str(A) or get_secret_str(B) through the live reader, never asked while the call sets the value
    async fn read_unset(
        &self,
        call_value: Option<&str>,
        names: &[&str],
    ) -> Result<Option<SecretString>, ConfigFailure> {
        if call_value.is_some_and(|value| !value.is_empty()) {
            return Ok(None);
        }
        self.secrets
            .first_str(names)
            .await
            .map_err(|source| failure(500, &source))
    }

    // the sync policies read their name through EnvironmentLookup, so the one answer goes in under that name
    pub(super) async fn read_as_map(
        &self,
        call_value: Option<&str>,
        name: &str,
    ) -> Result<BTreeMap<String, String>, ConfigFailure> {
        let secret = self.read_unset(call_value, &[name]).await?;
        Ok(secret
            .map(|value| (name.to_owned(), value.expose_secret().to_owned()))
            .into_iter()
            .collect())
    }

    pub(super) fn descriptor_policy(&self) -> Option<ResponsesPolicy> {
        let provider = self.json_provider?;
        let descriptor = JSONProviderRegistry::load()
            .get(&provider.to_string())?
            .clone();
        Some(ResponsesPolicy { descriptor })
    }

    pub(super) async fn openai_base(&self, params: &CreateParams) -> Result<String, ConfigFailure> {
        let call_base = params.api_base.as_deref();
        if self.json_provider.is_some() {
            let Some(policy) = self.descriptor_policy() else {
                return Ok(get_complete_url(call_base, None, None, None));
            };
            let read = match policy.descriptor.config.api_base_env.as_deref() {
                Some(name) => self.read_as_map(call_base, name).await?,
                None => BTreeMap::new(),
            };
            return Ok(policy.complete_url(call_base, &read));
        }
        let base = self
            .read_unset(call_base, &["OPENAI_BASE_URL", "OPENAI_API_BASE"])
            .await?;
        Ok(get_complete_url(
            call_base,
            None,
            base.as_ref().map(ExposeSecret::expose_secret),
            None,
        ))
    }

    pub(super) async fn openai_environment(
        &self,
        headers: Headers,
        params: &CreateParams,
    ) -> Result<Headers, ConfigFailure> {
        let call_key = params.api_key.as_ref().map(ExposeSecret::expose_secret);
        if let Some(policy) = self.descriptor_policy() {
            let read = self
                .read_as_map(call_key, &policy.descriptor.config.api_key_env)
                .await?;
            return Ok(policy.validate_environment(headers, params.api_key.as_ref(), &read));
        }
        // a JSON provider missing from the registry names no key variable
        let environment = match self.json_provider {
            Some(_) => None,
            None => self.read_unset(call_key, &["OPENAI_API_KEY"]).await?,
        };
        let sources = ApiKeySources {
            litellm_params: params.api_key.as_ref(),
            litellm: None,
            openai: None,
            environment: environment.as_ref(),
        };
        Ok(validate_environment(
            headers,
            sources,
            params.api_base.as_deref(),
            ResponsesProvider::OpenAi,
            &mut NoWorkloadIdentity,
        ))
    }
}
