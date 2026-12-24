use super::post;
use crate::operation::OperationError;
use betterlite_config::sections::vertex_credential_sources::VertexSettings;
use betterlite_core::api::rerank_provider_plan::dispatch::{
    OptionsRequest, Params, RerankOperations, SendRequest, provider_failure, value_failure,
};
use betterlite_core::api::rerank_provider_plan::selection::SelectedConfig;
use betterlite_core::api::studio_bindings::{error::StudioBindingError, headers::header_map};
use betterlite_error::dispatch::RawException;
use betterlite_logging::logging_state::LoggingState;
use betterlite_models::decisions::{Extra, Json};
use betterlite_openai::api::rerank_contracts::records::RerankResponse;
use betterlite_openai::transcription::transport::TranscriptionTransport;
use betterlite_vertex::credential_sources::getters::VertexParams;
use betterlite_vertex::vertex_interactions::mint::MintAccessToken;
use betterlite_vertex::vertex_rerank::{
    error::VertexRerankError,
    request::{map_rerank_params, transform_request},
    response::{decode_vertex_rerank, transform_response},
    target::{complete_url, request_headers},
};
use std::time::Duration;
use url::Url;
use uuid::Uuid;
mod tests;

pub struct Ranking<'call, Transport> {
    pub settings: &'call VertexSettings,
    pub params: VertexParams<'call>,
    pub mint: &'call dyn MintAccessToken,
    pub transport: &'call Transport,
    pub timeout: Duration,
    pub new_id: fn() -> Uuid,
}

#[derive(Debug, thiserror::Error)]
enum RankingError {
    #[error(transparent)]
    Operation(#[from] OperationError),
    #[error(transparent)]
    Vertex(#[from] VertexRerankError),
    #[error(transparent)]
    Headers(#[from] StudioBindingError),
    #[error(transparent)]
    Url(#[from] url::ParseError),
    #[error("the ranking request could not be encoded")]
    Encode(#[from] serde_json::Error),
}

impl<Transport: TranscriptionTransport> Ranking<'_, Transport> {
    async fn rank(&self, request: &SendRequest<'_>) -> Result<RerankResponse, RankingError> {
        let credentials = self.params.safe_get_vertex_ai_credentials(self.settings);
        let project = self.params.safe_get_vertex_ai_project(self.settings);
        // Vertex resolves auth separately for environment validation and the Discovery Engine target.
        let access = self
            .mint
            .mint(credentials, project)
            .await
            .map_err(VertexRerankError::Credentials)?;
        let headers = request_headers(&access, request.headers);
        let identity = self
            .mint
            .mint(credentials, project)
            .await
            .map_err(VertexRerankError::Credentials)?;
        let url = complete_url(&identity, self.settings)?;
        let params = Extra::from_iter(request.optional_params.clone());
        let context = Json::Object(Extra::from_iter(request.litellm_params.clone()));
        let body = transform_request(request.model, &params, Some(&context))?;
        let timeout = request
            .timeout_seconds
            .and_then(|seconds| Duration::try_from_secs_f64(seconds).ok())
            .unwrap_or(self.timeout);
        let reply = post(
            self.transport,
            Url::parse(&url)?,
            header_map(&headers)?,
            serde_json::to_vec(&body)?,
            timeout,
        )
        .await?;
        let records = decode_vertex_rerank(&reply.body)?;
        Ok(transform_response(records, &body, (self.new_id)()))
    }
}

impl<Transport: TranscriptionTransport> RerankOperations for Ranking<'_, Transport> {
    fn map_options(&self, request: OptionsRequest<'_>) -> Result<Params, Box<RawException>> {
        let provider = request.custom_llm_provider.unwrap_or_default();
        if request.config != SelectedConfig::VertexAi {
            return Err(Box::new(value_failure(
                "expected a Vertex reranker",
                request.model,
                provider,
            )));
        }
        let mapped = map_rerank_params(
            &Extra::from_iter(request.non_default_params.clone()),
            request.query,
            request.documents,
            request.top_n,
            request.return_documents.mapped(),
        );
        Ok(Params::from_iter(mapped))
    }
    async fn send(
        &self,
        request: SendRequest<'_>,
        _logging: &mut LoggingState,
    ) -> Result<RerankResponse, Box<RawException>> {
        self.rank(&request).await.map_err(|error| {
            let model = request.model;
            let provider = request.provider;
            let message = error.to_string();
            if let RankingError::Operation(OperationError::Provider { response }) = error {
                return Box::new(provider_failure(
                    response.status,
                    &message,
                    model,
                    provider,
                    "VertexAIError",
                ));
            }
            Box::new(value_failure(&message, model, provider))
        })
    }
}
