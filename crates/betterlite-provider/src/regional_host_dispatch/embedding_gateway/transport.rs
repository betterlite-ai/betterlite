use std::time::Duration;

use betterlite_http::proxy::ProxiedClient;
use betterlite_openai::compatible_wire;
use betterlite_openai::dashscope_embedding::error::DashscopeError;
use betterlite_openai::gigachat_embedding::GigaChatEmbeddingError;
use betterlite_openai::openai_base_config::Headers;
use betterlite_openai::volcengine_common::VolcEngineError;
use betterlite_openai::volcengine_embedding::error::VolcEngineEmbeddingError;
use http::header::HeaderName;
use http::{HeaderMap, Method};
use serde::Serialize;
use url::Url;

use crate::operation::OperationError;
use crate::prepared::body;
use crate::prepared::{PreparedChat, PreparedHttp, Upstream};
use crate::regional_host_dispatch::gateway::{failure, provider_error};
use crate::transform_retry::TransformRetry;

// The reply body the shared embedding decoder accepts, the same bound the OpenAI adapter gives it.
const EMBEDDING_BODY_LIMIT: usize = 0x0200_0000;

pub(super) async fn send<T>(
    client: &ProxiedClient,
    url: &str,
    headers: &Headers,
    body: &T,
    timeout: Duration,
) -> Result<Upstream, OperationError>
where
    T: Serialize + Sync + ?Sized,
{
    let parsed = Url::parse(url)
        .map_err(|source| failure(format!("the embedding url {url} cannot be read: {source}")))?;
    let mut map = HeaderMap::new();
    for (name, value) in headers {
        let header_name = HeaderName::try_from(name.as_str()).map_err(|source| {
            failure(format!("the header name {name} cannot be sent: {source}"))
        })?;
        map.insert(header_name, body::headers::header_value(value, name)?);
    }
    let encoded = serde_json::to_vec(body).map_err(|source| OperationError::Encode { source })?;
    let chat = PreparedChat {
        http: PreparedHttp {
            method: Method::POST,
            url: parsed,
            headers: map,
            body: encoded,
            deadline: timeout,
            body_limit: Some(EMBEDDING_BODY_LIMIT),
        },
        retry: TransformRetry::DISABLED,
        client_model: None,
    };
    chat.send(client, false).await
}

pub(super) fn volcengine_reply_error(error: VolcEngineError) -> OperationError {
    provider_error(
        error.status_code,
        compatible_wire::header_map(&error.headers).unwrap_or_default(),
        error.message.into_bytes(),
    )
}

pub(super) fn dashscope_error(error: DashscopeError) -> OperationError {
    provider_error(
        error.status_code,
        compatible_wire::header_map(&error.headers).unwrap_or_default(),
        error.message.into_bytes(),
    )
}

pub(super) fn volcengine_params_error(error: VolcEngineEmbeddingError) -> OperationError {
    match error {
        VolcEngineEmbeddingError::MissingApiKey => OperationError::MissingApiKey,
        kept @ (VolcEngineEmbeddingError::UnsupportedEncodingFormat { .. }
        | VolcEngineEmbeddingError::UnsupportedParam { .. }) => {
            provider_error(400, HeaderMap::new(), kept.to_string().into_bytes())
        }
    }
}

pub(super) fn gigachat_error(error: GigaChatEmbeddingError) -> OperationError {
    let headers = error
        .headers
        .as_ref()
        .map_or_else(HeaderMap::new, |headers| {
            compatible_wire::header_map(headers).unwrap_or_default()
        });
    provider_error(error.status_code, headers, error.message.into_bytes())
}
