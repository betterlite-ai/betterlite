use betterlite_core::api::rerank_provider_plan::call::ReturnDocuments;
use betterlite_core::api::rerank_provider_plan::dispatch::{
    SendRequest, provider_failure, value_failure,
};
use betterlite_error::dispatch::RawException;
use betterlite_http::proxy::ProxiedClient;
use betterlite_http::proxy::limits::body_text::body_text;
use betterlite_http::proxy::outbound::{OutboundRequest, RequestBody, text_request};
use betterlite_http::proxy::transport_error::TransportError;
use betterlite_openai::api::rerank_contracts::records::RerankResponse;
use betterlite_openai::together_ai_rerank::{self, RerankCall, TogetherRerankError};
use http::Method;
use thiserror::Error;
use uuid::Uuid;

#[derive(Debug, Error)]
pub(super) enum TogetherRouteError {
    #[error("the Together AI rerank plan requires a key and a base URL")]
    Credentials,
    #[error(transparent)]
    Transform(#[from] TogetherRerankError),
    #[error(transparent)]
    Transport(#[from] TransportError),
    #[error("the Together AI rerank JSON could not be processed")]
    Json(#[from] serde_json::Error),
    #[error("{source}")]
    Status {
        status: u16,
        #[source]
        source: TogetherRerankError,
    },
}

impl TogetherRouteError {
    pub(super) fn exception(&self, request: &SendRequest<'_>) -> Box<RawException> {
        let message = self.to_string();
        let model = request.model;
        let provider = request.provider;
        let failure = match self {
            // HTTPX raises a status error outside 2xx before Together checks for exactly 200.
            Self::Status { status, .. } if !(200..300).contains(status) => {
                provider_failure(*status, &message, model, provider, "MaskedHTTPStatusError")
            }
            Self::Transport(TransportError::ConnectTimeout(_) | TransportError::Deadline(_)) => {
                provider_failure(408, &message, model, provider, "Timeout")
            }
            Self::Transform(TogetherRerankError::MaxChunksPerDoc) => {
                provider_failure(400, &message, model, provider, "BadRequestError")
            }
            Self::Credentials
            | Self::Transform(_)
            | Self::Transport(_)
            | Self::Json(_)
            | Self::Status { .. } => value_failure(&message, model, provider),
        };
        Box::new(failure)
    }
}

pub(super) async fn send(
    client: &ProxiedClient,
    request: &SendRequest<'_>,
) -> Result<RerankResponse, TogetherRouteError> {
    let outbound = prepare(client, request)?;
    let reply = client
        .send_following(outbound)
        .await?
        .buffered(client.limits.body_bytes)
        .await?;
    if reply.status != 200 {
        let text = body_text(&reply.headers, &reply.body).unwrap_or_default();
        together_ai_rerank::decode_response(reply.status, &text).map_err(|source| {
            TogetherRouteError::Status {
                status: reply.status,
                source,
            }
        })?;
    }
    decode_reply(&reply.body, &Uuid::new_v4)
}

pub(super) fn decode_reply(
    bytes: &[u8],
    next_id: &dyn Fn() -> Uuid,
) -> Result<RerankResponse, TogetherRouteError> {
    serde_json::from_slice(bytes)
        .map_err(TogetherRouteError::Json)
        .and_then(|body| {
            together_ai_rerank::transform_response(&body, next_id)
                .map_err(TogetherRouteError::Transform)
        })
}

fn prepare(
    client: &ProxiedClient,
    request: &SendRequest<'_>,
) -> Result<OutboundRequest, TogetherRouteError> {
    let (Some(api_key), Some(api_base)) = (request.api_key, request.api_base) else {
        return Err(TogetherRouteError::Credentials);
    };
    let return_documents = match request.return_documents {
        ReturnDocuments::Default => together_ai_rerank::ReturnDocuments::Default,
        ReturnDocuments::Null => together_ai_rerank::ReturnDocuments::Null,
        ReturnDocuments::Value(value) => together_ai_rerank::ReturnDocuments::Value(value),
    };
    let wire = together_ai_rerank::request(&RerankCall {
        model: request.model,
        query: request.query,
        documents: request.documents,
        top_n: request.top_n,
        rank_fields: request.rank_fields,
        return_documents,
        max_chunks_per_doc: request.max_chunks_per_doc,
        api_key,
        api_base,
    })?;
    let headers: Vec<_> = wire.headers.into_iter().collect();
    let (url, headers_map) = text_request(&client.client, &Method::POST, &wire.url, &headers)?;
    Ok(OutboundRequest {
        method: Method::POST,
        url,
        query: Vec::new(),
        headers: headers_map,
        body: RequestBody::Json(serde_json::to_vec(&wire.body)?),
        // The dedicated handler uses the cached client's timeout for Together.
        deadline: client.limits.read_timeout,
    })
}
