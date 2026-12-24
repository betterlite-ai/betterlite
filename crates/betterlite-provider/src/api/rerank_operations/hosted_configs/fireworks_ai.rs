use betterlite_openai::api::rerank_contracts::records::RerankResponse;
use betterlite_openai::fireworks_ai_common::{FIREWORKS_KEY_NAMES, FireworksEnv};
use betterlite_openai::fireworks_ai_rerank::response::{self, UuidIds};
use betterlite_openai::fireworks_ai_rerank::wire::{self, OptionalRerankParams};
use betterlite_openai::fireworks_ai_rerank::{
    self, CohereRerankCall, SUPPORTED_COHERE_RERANK_PARAMS,
};
use betterlite_secret_managers::secret_lookup::error::SecretLookupError;
use betterlite_secret_managers::secret_lookup::live::LiveSecrets;
use secrecy::{ExposeSecret as _, SecretString};

use super::error::HostedConfigError;
use crate::api::rerank_contracts::{
    BaseRerankConfig, EnvironmentRequest, Headers, MapCohereRerankParams, Params, ResponseTransform,
};

// LiteLLM's FireworksAIRerankConfig over betterlite-openai's Fireworks rerank URL, parameters, auth and reply
#[derive(Default)]
pub struct FireworksAiRerankConfig {
    // validate_environment's own read of the four key names, made at the call when the passed key is empty
    pub env: FireworksEnv,
}

impl BaseRerankConfig for FireworksAiRerankConfig {
    type Error = HostedConfigError;

    fn validate_environment(
        &self,
        request: EnvironmentRequest<'_>,
    ) -> Result<Headers, Self::Error> {
        Ok(fireworks_ai_rerank::validate_environment(
            request.headers,
            request.api_key,
            &self.env,
        )?)
    }

    fn transform_rerank_request(
        &self,
        model: &str,
        optional_rerank_params: &Params,
        _headers: &Headers,
        _litellm_params: Option<&Params>,
    ) -> Result<Params, Self::Error> {
        let given =
            serde_json::to_value(optional_rerank_params).map_err(HostedConfigError::Params)?;
        let mapped: OptionalRerankParams =
            serde_json::from_value(given).map_err(HostedConfigError::Params)?;
        let body = wire::transform_rerank_request(model, &mapped)?;
        let encoded = serde_json::to_value(&body).map_err(HostedConfigError::Params)?;
        serde_json::from_value(encoded).map_err(HostedConfigError::Params)
    }

    fn transform_rerank_response(
        &self,
        _model_response: RerankResponse,
        request: ResponseTransform<'_>,
    ) -> Result<RerankResponse, Self::Error> {
        let raw = request.raw_response;
        Ok(response::transform_rerank_response(
            raw.status_code,
            &raw.headers,
            &raw.body,
            &UuidIds,
        )?)
    }

    fn get_complete_url(
        &self,
        api_base: Option<&str>,
        _model: &str,
        _optional_params: Option<&Params>,
    ) -> String {
        fireworks_ai_rerank::get_complete_url(api_base)
    }

    // no caller in the rerank plan reads this list; the wire params come from map_cohere_rerank_params
    #[cfg_attr(test, mutants::skip)]
    fn supported_rerank_params(&self, _model: &str) -> Vec<String> {
        SUPPORTED_COHERE_RERANK_PARAMS
            .iter()
            .map(|name| (*name).to_owned())
            .collect()
    }

    fn map_cohere_rerank_params(
        &self,
        request: MapCohereRerankParams<'_>,
    ) -> Result<Params, Self::Error> {
        let mapped = fireworks_ai_rerank::map_cohere_rerank_params(&CohereRerankCall {
            query: request.query,
            documents: request.documents,
            top_n: request.top_n,
            return_documents: request.return_documents,
            rank_fields: request.rank_fields,
            max_chunks_per_doc: request.max_chunks_per_doc,
            max_tokens_per_doc: request.max_tokens_per_doc,
            instruction: request.instruction,
        });
        let encoded = serde_json::to_value(&mapped).map_err(HostedConfigError::Params)?;
        serde_json::from_value(encoded).map_err(HostedConfigError::Params)
    }
}

// `api_key or (FIREWORKS_API_KEY or ...)` at the call; resolve_api_key takes the first set slot, so the answer fills the first
pub async fn fireworks_ai_rerank_config(
    api_key: Option<&SecretString>,
    secrets: &LiveSecrets,
) -> Result<FireworksAiRerankConfig, SecretLookupError> {
    let given = api_key.is_some_and(|key| !key.expose_secret().is_empty());
    let answer = if given {
        None
    } else {
        secrets.first_str(&FIREWORKS_KEY_NAMES).await?
    };
    Ok(FireworksAiRerankConfig {
        env: FireworksEnv {
            fireworks_api_key: answer,
            fireworks_ai_api_key: None,
            fireworksai_api_key: None,
            fireworks_ai_token: None,
        },
    })
}
