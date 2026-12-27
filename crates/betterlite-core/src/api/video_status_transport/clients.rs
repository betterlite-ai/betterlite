use std::str::FromStr as _;

use async_trait::async_trait;
use betterlite_http::proxy::outbound::{OutboundRequest, RequestBody};
use betterlite_http::proxy::pool::PoolError;
use betterlite_http::proxy::transport_error::TransportError;
use betterlite_http::proxy::{ProxiedClient, UpstreamResponse};
use betterlite_models::decisions::Json;
use betterlite_models::identity::provider_id::ProviderId;
use http::Method;
use http::header::HeaderMap;
use url::Url;

use super::error::VideoStatusError;
use super::records::{Params, StatusMethod, StatusRequest};

// LiteLLM's HTTPHandler: the blocking send a status call makes
pub trait SyncClient: Send + Sync {
    fn send(&self, request: &StatusRequest) -> Result<UpstreamResponse, TransportError>;
}

// LiteLLM's AsyncHTTPHandler
#[async_trait]
pub trait AsyncClient: Send + Sync {
    async fn send(&self, request: &StatusRequest) -> Result<UpstreamResponse, TransportError>;
}

// B173 behind this: the blocking and async clients are different types, as HTTPHandler and AsyncHTTPHandler are
pub trait ClientFactories: Send + Sync {
    type Synchronous: SyncClient;
    type Asynchronous: AsyncClient;

    fn sync_client(&self, ssl_verify: Option<bool>) -> Result<Self::Synchronous, PoolError>;

    fn async_client(
        &self,
        provider: ProviderId,
        ssl_verify: Option<bool>,
    ) -> Result<Self::Asynchronous, PoolError>;
}

// litellm_params ssl_verify: absent or null is the default, and any other type is refused
pub(crate) fn ssl_verify(litellm_params: &Params) -> Result<Option<bool>, VideoStatusError> {
    match litellm_params.get("ssl_verify") {
        None | Some(Json::Null) => Ok(None),
        Some(Json::Bool(value)) => Ok(Some(*value)),
        Some(_) => Err(VideoStatusError::FieldType {
            field: "ssl_verify",
            expected: "a boolean",
        }),
    }
}

// litellm.LlmProviders(custom_llm_provider): an unknown name fails where the async client is asked for
pub(crate) fn provider_id(provider: &str) -> Result<ProviderId, VideoStatusError> {
    ProviderId::from_str(provider).map_err(|_unknown| VideoStatusError::UnknownProvider {
        provider: provider.to_owned(),
    })
}

// Both status clients over the pooled client: the URL parsed, the headers as the client builds them, a JSON body only for a POST
pub async fn send_pooled(
    client: &ProxiedClient,
    request: &StatusRequest,
) -> Result<UpstreamResponse, TransportError> {
    let url = Url::parse(&request.url).map_err(|source| TransportError::RedirectUrl { source })?;
    let method = match request.method {
        StatusMethod::Get => Method::GET,
        StatusMethod::Post => Method::POST,
    };
    let body = match &request.body {
        Some(params) => {
            let encoded = serde_json::to_vec(params).map_err(|_encoding| TransportError::Closed)?;
            RequestBody::Json(encoded)
        }
        None => RequestBody::Empty,
    };
    client
        .send_following(OutboundRequest {
            method,
            url,
            query: Vec::new(),
            headers: header_map(client, request)?,
            body,
            deadline: client.limits.read_timeout,
        })
        .await?
        .buffered(client.limits.body_bytes)
        .await
}

// the headers as the pooled client builds them, repeated names kept and invalid ones refused
pub fn header_map(
    client: &ProxiedClient,
    request: &StatusRequest,
) -> Result<HeaderMap, TransportError> {
    let mut builder = client.client.request(Method::GET, &request.url);
    for (name, value) in &request.headers {
        builder = builder.header(name.as_str(), value.as_str());
    }
    let built = builder.build().map_err(TransportError::Build)?;
    Ok(built.headers().clone())
}
