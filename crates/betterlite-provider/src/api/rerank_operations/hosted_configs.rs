use std::collections::BTreeMap;

use betterlite_foundry::chat::sources::NoSources;
use betterlite_foundry::rerank::auth::{ValidateEnvironmentRequest, validate_environment};
use betterlite_foundry::rerank::error::FoundryRerankError;
use betterlite_foundry::rerank::reply::{MODEL_GROUP_PARAM, transform_reply};
use betterlite_foundry::rerank::request::{FoundryRerankRequest, transform_request};
use betterlite_foundry::rerank::url::complete_url;
use betterlite_models::decisions::Json;
use betterlite_openai::api::rerank_contracts::records::RerankResponse;
use betterlite_openai::api::responses_shapes::wire::WireDecodeLimits;
use betterlite_openai::fireworks_ai_common::FireworksEnv;
use betterlite_openai::fireworks_ai_rerank as fireworks;
use betterlite_openai::fireworks_ai_rerank::error::FireworksRerankError;
use betterlite_openai::fireworks_ai_rerank::response::{UuidIds, transform_rerank_response};
use betterlite_openai::fireworks_ai_rerank::wire::transform_rerank_request;
use betterlite_prompts::arguments::json::Object;
use betterlite_secret_managers::secret_lookup::error::SecretLookupError;
use betterlite_secret_managers::secret_lookup::live::LiveSecrets;
use secrecy::SecretString;
use thiserror::Error;

use crate::api::rerank_contracts::{
    BaseRerankConfig, EnvironmentRequest, Headers, MapCohereRerankParams, Params, ResponseTransform,
};

mod tests;

#[derive(Debug, Error)]
pub enum HostedError {
    #[error("the secret AZURE_AI_API_KEY could not be read")]
    Key(#[from] SecretLookupError),
    #[error("AZURE_AI_API_BASE must be an absolute URL")]
    Base(#[source] FoundryRerankError),
    #[error(transparent)]
    Foundry(#[from] FoundryRerankError),
    #[error(transparent)]
    Fireworks(#[from] FireworksRerankError),
    #[error("cannot convert rerank parameters")]
    Parameters(#[from] serde_json::Error),
}

#[derive(Default)]
pub struct AzureAi {
    key: Option<SecretString>,
    url: String,
}

impl AzureAi {
    // The HTTP contract's get_complete_url cannot return a URL error.
    pub async fn for_send(
        api_base: Option<&str>,
        call_key: Option<&SecretString>,
        global_key: Option<&SecretString>,
        secrets: &LiveSecrets,
    ) -> Result<Self, HostedError> {
        let key = if call_key.is_some() {
            None
        } else {
            secrets
                .secret_str("AZURE_AI_API_KEY")
                .await?
                .or_else(|| global_key.cloned())
        };
        let url = complete_url(api_base).map_err(HostedError::Base)?;
        Ok(Self { key, url })
    }
}

impl BaseRerankConfig for AzureAi {
    type Error = HostedError;

    fn validate_environment(
        &self,
        request: EnvironmentRequest<'_>,
    ) -> Result<Headers, Self::Error> {
        let params: Option<Object> =
            serde_json::to_value(request.litellm_params).and_then(serde_json::from_value)?;
        Ok(validate_environment(&ValidateEnvironmentRequest {
            headers: request.headers.clone(),
            api_key: request.api_key,
            params: params.as_ref(),
            environment: &BTreeMap::new(),
            global_api_key: self.key.as_ref(),
            refresh_enabled: false,
            sources: &NoSources,
        })?)
    }

    fn get_complete_url(
        &self,
        _api_base: Option<&str>,
        _model: &str,
        _params: Option<&Params>,
    ) -> String {
        self.url.clone()
    }

    fn supported_rerank_params(&self, _model: &str) -> Vec<String> {
        [
            "query",
            "documents",
            "top_n",
            "max_chunks_per_doc",
            "rank_fields",
            "return_documents",
        ]
        .into_iter()
        .map(str::to_owned)
        .collect()
    }

    fn map_cohere_rerank_params(
        &self,
        request: MapCohereRerankParams<'_>,
    ) -> Result<Params, Self::Error> {
        let mut mapped = transform_request(&FoundryRerankRequest {
            model: request.model.to_owned(),
            query: request.query.to_owned(),
            documents: request.documents.to_vec(),
            top_n: request.top_n,
            rank_fields: request.rank_fields.map(<[String]>::to_vec),
            return_documents: request.return_documents,
            max_chunks_per_doc: request.max_chunks_per_doc,
        })?;
        // arerank passes None explicitly, whereas the standalone Foundry builder defaults it to true.
        if request.return_documents.is_none() {
            mapped.remove("return_documents");
        }
        mapped.remove("model");
        Ok(mapped)
    }

    fn transform_rerank_request(
        &self,
        model: &str,
        params: &Params,
        _headers: &Headers,
        _litellm_params: Option<&Params>,
    ) -> Result<Params, Self::Error> {
        let mut body = params.clone();
        body.insert("model".to_owned(), Json::Text(model.to_owned()));
        Ok(body)
    }

    fn transform_rerank_response(
        &self,
        model_response: RerankResponse,
        request: ResponseTransform<'_>,
    ) -> Result<RerankResponse, Self::Error> {
        let raw = request.raw_response;
        let mut hidden = model_response.hidden_params;
        if let Some(group) = raw.headers.get("azureml-model-group") {
            hidden.insert(MODEL_GROUP_PARAM.to_owned(), Json::Text(group.clone()));
        }
        let limits = WireDecodeLimits {
            max_json_bytes: 0x0080_0000,
            max_event_bytes: 0x0080_0000,
            max_items: 200_000,
        };
        let reply = transform_reply(raw.status_code, &raw.body, limits, hidden)?;
        Ok(RerankResponse {
            id: reply.id,
            results: reply.results,
            meta: reply.meta,
            hidden_params: reply.hidden_params,
        })
    }
}

pub struct FireworksAi;

impl BaseRerankConfig for FireworksAi {
    type Error = HostedError;

    fn validate_environment(
        &self,
        request: EnvironmentRequest<'_>,
    ) -> Result<Headers, Self::Error> {
        Ok(fireworks::validate_environment(
            request.headers,
            request.api_key,
            &FireworksEnv::default(),
        )?)
    }

    fn get_complete_url(
        &self,
        api_base: Option<&str>,
        _model: &str,
        _params: Option<&Params>,
    ) -> String {
        fireworks::get_complete_url(api_base)
    }

    fn supported_rerank_params(&self, _model: &str) -> Vec<String> {
        fireworks::SUPPORTED_COHERE_RERANK_PARAMS
            .into_iter()
            .map(str::to_owned)
            .collect()
    }

    fn map_cohere_rerank_params(
        &self,
        request: MapCohereRerankParams<'_>,
    ) -> Result<Params, Self::Error> {
        let mapped = fireworks::map_cohere_rerank_params(&fireworks::CohereRerankCall {
            query: request.query,
            documents: request.documents,
            top_n: request.top_n,
            return_documents: request.return_documents,
            rank_fields: request.rank_fields,
            max_chunks_per_doc: request.max_chunks_per_doc,
            max_tokens_per_doc: request.max_tokens_per_doc,
            instruction: request.instruction,
        });
        // The typed wire builder normalizes the model while the documents are still typed.
        let body = transform_rerank_request(request.model, &mapped)?;
        Ok(serde_json::to_value(body).and_then(serde_json::from_value)?)
    }

    fn transform_rerank_request(
        &self,
        _model: &str,
        params: &Params,
        _headers: &Headers,
        _litellm_params: Option<&Params>,
    ) -> Result<Params, Self::Error> {
        Ok(params.clone())
    }

    fn transform_rerank_response(
        &self,
        _model_response: RerankResponse,
        request: ResponseTransform<'_>,
    ) -> Result<RerankResponse, Self::Error> {
        let raw = request.raw_response;
        Ok(transform_rerank_response(
            raw.status_code,
            &raw.headers,
            &raw.body,
            &UuidIds,
        )?)
    }
}
