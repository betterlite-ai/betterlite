use std::collections::BTreeMap;

use betterlite_foundry::chat::sources::NoSources;
use betterlite_foundry::credentials::AZURE_AI_API_KEY_VAR;
use betterlite_foundry::rerank::auth::{ValidateEnvironmentRequest, validate_environment};
use betterlite_foundry::rerank::reply::transform_reply;
use betterlite_foundry::rerank::url::complete_url;
use betterlite_openai::api::rerank_contracts::records::RerankResponse;
use betterlite_openai::cohere_rerank::{self, RerankVersion};
use betterlite_prompts::arguments::json::Object;
use betterlite_secret_managers::secret_lookup::error::SecretLookupError;
use betterlite_secret_managers::secret_lookup::live::LiveSecrets;
use secrecy::SecretString;

use super::error::HostedConfigError;
use crate::api::rerank_contracts::{
    BaseRerankConfig, EnvironmentRequest, Headers, MapCohereRerankParams, Params, ResponseTransform,
};
use crate::embedding_rerank_providers::rerank::LIMITS;
use crate::embedding_rerank_providers::rerank::config::V1_PARAMS;

// LiteLLM's AzureAIRerankConfig: Cohere's v1 body on B556's Foundry URL, auth and reply
#[derive(Default)]
pub struct AzureAiRerankConfig {
    // the AZURE_AI_API_KEY answer read at the call, only when the dispatcher handed no key
    pub environment_key: Option<SecretString>,
    pub global_key: Option<SecretString>,
    // what the Entra fallback reads; AZURE_AI_API_KEY is left out, since its live answer is environment_key
    pub environment: BTreeMap<String, String>,
    pub api_base: Option<String>,
}

impl BaseRerankConfig for AzureAiRerankConfig {
    type Error = HostedConfigError;

    fn validate_environment(
        &self,
        request: EnvironmentRequest<'_>,
    ) -> Result<Headers, Self::Error> {
        let params = litellm_object(request.litellm_params)?;
        let headers = validate_environment(&ValidateEnvironmentRequest {
            headers: request.headers.clone(),
            api_key: request.api_key.or(self.environment_key.as_ref()),
            params: params.as_ref(),
            environment: &self.environment,
            global_api_key: self.global_key.as_ref(),
            refresh_enabled: false,
            sources: &NoSources,
        })?;
        // get_complete_url raises right after the headers are built, so its base errors keep LiteLLM's order and text
        complete_url(self.api_base.as_deref())?;
        Ok(headers)
    }

    // B556's transform_request wraps this v1 transform; the parameters reach it already mapped
    fn transform_rerank_request(
        &self,
        model: &str,
        optional_rerank_params: &Params,
        _headers: &Headers,
        _litellm_params: Option<&Params>,
    ) -> Result<Params, Self::Error> {
        Ok(cohere_rerank::transform_rerank_request(
            RerankVersion::V1,
            model,
            optional_rerank_params,
        )?)
    }

    fn transform_rerank_response(
        &self,
        model_response: RerankResponse,
        request: ResponseTransform<'_>,
    ) -> Result<RerankResponse, Self::Error> {
        let raw = request.raw_response;
        let reply = transform_reply(
            raw.status_code,
            &raw.body,
            LIMITS,
            model_response.hidden_params,
        )?;
        Ok(RerankResponse {
            id: reply.id,
            results: reply.results,
            meta: reply.meta,
            hidden_params: reply.hidden_params,
        })
    }

    fn get_complete_url(
        &self,
        api_base: Option<&str>,
        _model: &str,
        _optional_params: Option<&Params>,
    ) -> String {
        complete_url(api_base).unwrap_or_default()
    }

    // no caller in the rerank plan reads this list; the wire params come from map_cohere_rerank_params
    #[cfg_attr(test, mutants::skip)]
    fn supported_rerank_params(&self, _model: &str) -> Vec<String> {
        V1_PARAMS.split_whitespace().map(str::to_owned).collect()
    }

    fn map_cohere_rerank_params(
        &self,
        request: MapCohereRerankParams<'_>,
    ) -> Result<Params, Self::Error> {
        let options: &Params = request.non_default_params;
        Ok(cohere_rerank::map_rerank_params(
            RerankVersion::V1,
            options,
            options,
        ))
    }
}

// litellm_params as the mapping the Entra fallback reads its credentials from
fn litellm_object(params: Option<&Params>) -> Result<Option<Object>, HostedConfigError> {
    let Some(given) = params else {
        return Ok(None);
    };
    let value = serde_json::to_value(given).map_err(HostedConfigError::Params)?;
    serde_json::from_value(value)
        .map(Some)
        .map_err(HostedConfigError::Params)
}

// validate_environment's `if api_key is None` read, at the call; litellm.azure_key comes after it in B556's auth
pub async fn azure_ai_rerank_config(
    api_key: Option<&SecretString>,
    api_base: Option<&str>,
    environment: &BTreeMap<String, String>,
    global_key: Option<&SecretString>,
    secrets: &LiveSecrets,
) -> Result<AzureAiRerankConfig, SecretLookupError> {
    let environment_key = if api_key.is_none() {
        secrets.secret_str(AZURE_AI_API_KEY_VAR).await?
    } else {
        None
    };
    let mut entra_environment = environment.clone();
    entra_environment.remove(AZURE_AI_API_KEY_VAR);
    Ok(AzureAiRerankConfig {
        environment_key,
        global_key: global_key.cloned(),
        environment: entra_environment,
        api_base: api_base.map(str::to_owned),
    })
}
