use std::time::Duration;

use betterlite_http::proxy::outbound::{OutboundRequest, RequestBody};
use betterlite_openai::gigachat_chat::request::CompletionRequest;
use betterlite_openai::openai_base_config::Headers;
use http::{HeaderMap, HeaderName, HeaderValue, Method};
use url::Url;

use crate::operation::OperationError;

use super::super::failure;

pub(super) fn header_map(headers: &HeaderMap) -> Headers {
    headers
        .iter()
        .filter_map(|(name, value)| {
            value
                .to_str()
                .ok()
                .map(|written| (name.as_str().to_owned(), written.to_owned()))
        })
        .collect()
}

pub(super) fn build_outbound(
    request: &CompletionRequest,
    deadline: Duration,
) -> Result<OutboundRequest, OperationError> {
    let url = Url::parse(&request.url).map_err(|source| {
        failure(format!(
            "the GigaChat url {} cannot be read: {source}",
            request.url
        ))
    })?;
    let mut headers = HeaderMap::new();
    for (name, value) in &request.headers {
        let header_name = HeaderName::try_from(name.as_str()).map_err(|source| {
            failure(format!("the header name {name} cannot be sent: {source}"))
        })?;
        let header_value = HeaderValue::try_from(value.as_str()).map_err(|source| {
            OperationError::InvalidHeader {
                name: name.clone(),
                source,
            }
        })?;
        headers.insert(header_name, header_value);
    }
    let body =
        serde_json::to_vec(&request.body).map_err(|source| OperationError::Encode { source })?;
    Ok(OutboundRequest {
        method: Method::POST,
        url,
        query: Vec::new(),
        headers,
        body: RequestBody::Json(body),
        deadline,
    })
}
