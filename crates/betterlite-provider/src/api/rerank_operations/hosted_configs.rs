use std::collections::BTreeMap;

use betterlite_azure::credentials::source::CredentialSources;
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
pub struct AzureAi<'call> {
    key: SecretString,
    entra: Entra<'call>,
    url: String,
}

pub struct Entra<'call> {
    pub environment: &'call BTreeMap<String, String>,
    pub refresh_enabled: bool,
    pub sources: &'call (dyn CredentialSources + Sync),
}

impl Default for Entra<'_> {
    fn default() -> Self {
        static EMPTY: BTreeMap<String, String> = BTreeMap::new();
        Self {
            environment: &EMPTY,
            refresh_enabled: false,
            sources: &NoSources,
        }
    }
}

impl<'call> AzureAi<'call> {
    // The HTTP contract's get_complete_url cannot return a URL error.
    pub async fn for_send(
        api_base: Option<&str>,
        call_key: Option<&SecretString>,
        global_key: Option<&SecretString>,
        secrets: &LiveSecrets,
        entra: Entra<'call>,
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
        Ok(Self {
            key: key.unwrap_or_default(),
            url,
            entra,
        })
    }
}

pub enum HostedConfig<'call> {
    Azure(AzureAi<'call>),
    Fireworks,
}

impl BaseRerankConfig for HostedConfig<'_> {
    type Error = HostedError;

    fn validate_environment(
        &self,
        request: EnvironmentRequest<'_>,
    ) -> Result<Headers, Self::Error> {
        let Self::Azure(azure) = self else {
            return fireworks::validate_environment(
                request.headers,
                request.api_key,
                &FireworksEnv::default(),
            )
            .map_err(HostedError::Fireworks);
        };
        let params: Option<Object> =
            serde_json::to_value(request.litellm_params).and_then(serde_json::from_value)?;
        validate_environment(&ValidateEnvironmentRequest {
            headers: request.headers.clone(),
            // The live chain is final. An empty key selects Entra without rereading the startup key.
            api_key: Some(request.api_key.unwrap_or(&azure.key)),
            params: params.as_ref(),
            environment: azure.entra.environment,
            global_api_key: None,
            refresh_enabled: azure.entra.refresh_enabled,
            sources: azure.entra.sources,
        })
        .map_err(HostedError::Foundry)
    }

    fn get_complete_url(
        &self,
        api_base: Option<&str>,
        _model: &str,
        _params: Option<&Params>,
    ) -> String {
        match self {
            Self::Azure(azure) => azure.url.clone(),
            Self::Fireworks => fireworks::get_complete_url(api_base),
        }
    }

    fn supported_rerank_params(&self, _model: &str) -> Vec<String> {
        let names: &[&str] = match self {
            Self::Azure(_) => &[
                "query",
                "documents",
                "top_n",
                "max_chunks_per_doc",
                "rank_fields",
                "return_documents",
            ],
            Self::Fireworks => &fireworks::SUPPORTED_COHERE_RERANK_PARAMS,
        };
        names.iter().copied().map(str::to_owned).collect()
    }

    fn map_cohere_rerank_params(
        &self,
        request: MapCohereRerankParams<'_>,
    ) -> Result<Params, Self::Error> {
        match self {
            Self::Fireworks => {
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
            Self::Azure(_) => {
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
        }
    }

    fn transform_rerank_request(
        &self,
        model: &str,
        params: &Params,
        _headers: &Headers,
        _litellm_params: Option<&Params>,
    ) -> Result<Params, Self::Error> {
        let mut body = params.clone();
        if let Self::Azure(_) = self {
            body.insert("model".to_owned(), Json::Text(model.to_owned()));
        }
        Ok(body)
    }

    fn transform_rerank_response(
        &self,
        model_response: RerankResponse,
        request: ResponseTransform<'_>,
    ) -> Result<RerankResponse, Self::Error> {
        let raw = request.raw_response;
        match self {
            Self::Fireworks => Ok(transform_rerank_response(
                raw.status_code,
                &raw.headers,
                &raw.body,
                &UuidIds,
            )?),
            Self::Azure(_) => {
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
    }
}
