use std::collections::BTreeMap;

use betterlite_core::api::rerank_provider_plan::dispatch::{
    Params, provider_failure, value_failure,
};
use betterlite_error::dispatch::RawException;
use betterlite_models::decisions::Json;
use betterlite_openai::api::rerank_contracts::records::RerankResponse;
use betterlite_openai::hosted_vllm_media::rerank::reply;
use betterlite_openai::hosted_vllm_media::rerank::{
    self, CohereRerankCall, HostedVllmRerankError, MappedRerankParams,
};
use betterlite_openai::openai_base_config::Object;
use betterlite_openai::together_ai_rerank::ReturnDocuments;
use betterlite_provider::api::rerank_contracts::{
    BaseLlmException, BaseRerankConfig, EnvironmentRequest, HeaderMap, Headers,
    MapCohereRerankParams, OptionalRerankParams, ResponseTransform, get_optional_rerank_params,
};
use uuid::Uuid;

// B8151's hosted_vllm rerank config, driven through B1079's operations contract
pub(super) struct HostedVllmConfig<'settings> {
    pub(super) environment: &'settings BTreeMap<String, String>,
}

impl BaseRerankConfig for HostedVllmConfig<'_> {
    type Error = HostedVllmRerankError;

    fn validate_environment(
        &self,
        request: EnvironmentRequest<'_>,
    ) -> Result<Headers, Self::Error> {
        Ok(rerank::validate_environment(
            request.headers,
            request.api_key,
            self.environment,
        ))
    }

    fn transform_rerank_request(
        &self,
        model: &str,
        optional_rerank_params: &Params,
        _headers: &Headers,
        _litellm_params: Option<&Params>,
    ) -> Result<Params, Self::Error> {
        let mapped: MappedRerankParams = serde_json::from_value(
            serde_json::to_value(optional_rerank_params).map_err(HostedVllmRerankError::Encode)?,
        )
        .map_err(HostedVllmRerankError::Encode)?;
        let body = rerank::transform_rerank_request(model, &mapped)?;
        serde_json::from_value(serde_json::to_value(&body).map_err(HostedVllmRerankError::Encode)?)
            .map_err(HostedVllmRerankError::Encode)
    }

    fn transform_rerank_response(
        &self,
        _model_response: RerankResponse,
        request: ResponseTransform<'_>,
    ) -> Result<RerankResponse, Self::Error> {
        let next = Uuid::new_v4;
        let next_id: &dyn Fn() -> Uuid = &next;
        reply::transform_rerank_response(
            request.raw_response.status_code,
            &request.raw_response.body,
            next_id,
        )
    }

    fn get_complete_url(
        &self,
        api_base: Option<&str>,
        _model: &str,
        _optional_params: Option<&Params>,
    ) -> String {
        rerank::get_complete_url(api_base).unwrap_or_default()
    }

    // no caller in the rerank plan reads this list; the wire params come from map_cohere_rerank_params
    #[cfg_attr(test, mutants::skip)]
    fn supported_rerank_params(&self, _model: &str) -> Vec<String> {
        rerank::COHERE_RERANK_PARAMS
            .iter()
            .copied()
            .map(str::to_owned)
            .collect()
    }

    fn map_cohere_rerank_params(
        &self,
        request: MapCohereRerankParams<'_>,
    ) -> Result<Params, Self::Error> {
        let non_default: Object = serde_json::from_value(
            serde_json::to_value(&*request.non_default_params)
                .map_err(HostedVllmRerankError::Encode)?,
        )
        .map_err(HostedVllmRerankError::Encode)?;
        let call = CohereRerankCall {
            model: request.model,
            query: request.query,
            documents: request.documents,
            top_n: request.top_n,
            rank_fields: request.rank_fields,
            return_documents: request
                .return_documents
                .map_or(ReturnDocuments::Null, ReturnDocuments::Value),
            max_chunks_per_doc: request.max_chunks_per_doc,
            max_tokens_per_doc: request.max_tokens_per_doc,
            instruction: request.instruction,
            non_default_params: &non_default,
        };
        let mapped = rerank::map_cohere_rerank_params(&call)?;
        serde_json::from_value(
            serde_json::to_value(&mapped).map_err(HostedVllmRerankError::Encode)?,
        )
        .map_err(HostedVllmRerankError::Encode)
    }

    fn get_error_class(
        &self,
        error_message: &str,
        status_code: u16,
        headers: HeaderMap,
    ) -> BaseLlmException {
        let raised = rerank::get_error_class(error_message, status_code, &text_headers(&headers));
        BaseLlmException {
            status_code: raised.status_code,
            message: raised.message,
            headers,
        }
    }
}

pub(super) fn map_hosted(
    config: &HostedVllmConfig<'_>,
    request: OptionalRerankParams<'_>,
    model: &str,
    provider: &str,
) -> Result<Params, Box<RawException>> {
    get_optional_rerank_params(config, request)
        .map_err(|error| mapping_failure(&error, model, provider))
}

// B8151 answers every invalid truncation parameter with UnsupportedParamsError(status_code=400).
pub(super) fn mapping_failure(
    error: &HostedVllmRerankError,
    model: &str,
    provider: &str,
) -> Box<RawException> {
    let message = error.to_string();
    match error {
        HostedVllmRerankError::Truncation(_) => Box::new(provider_failure(
            400,
            &message,
            model,
            provider,
            "UnsupportedParamsError",
        )),
        HostedVllmRerankError::MissingApiBase
        | HostedVllmRerankError::MaxChunksPerDoc
        | HostedVllmRerankError::Parse { .. }
        | HostedVllmRerankError::NoResults { .. }
        | HostedVllmRerankError::MissingResultFields { .. }
        | HostedVllmRerankError::Shape(_)
        | HostedVllmRerankError::Encode(_)
        | HostedVllmRerankError::Score(_) => Box::new(value_failure(&message, model, provider)),
    }
}

pub(in crate::api::rerank_routes) fn text_headers(headers: &HeaderMap) -> Headers {
    headers
        .iter()
        .filter_map(|(name, value)| match value {
            Json::Text(text) => Some((name.clone(), text.clone())),
            Json::Null | Json::Bool(_) | Json::Number(_) | Json::List(_) | Json::Object(_) => None,
        })
        .collect()
}
