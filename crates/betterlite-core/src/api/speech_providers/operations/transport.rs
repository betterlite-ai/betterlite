use std::time::Duration;

use betterlite_http::proxy::outbound::{OutboundRequest, RequestBody};
use betterlite_openai::files::records::BinaryContent;
use betterlite_openai::files::transport::StreamReply;
use betterlite_openai::speech::result::{SpeechResponse, read_error_body};
use http::Method;
use http::header::{HeaderMap, HeaderName, HeaderValue};
use indexmap::IndexMap;
use url::Url;

use crate::api::speech_call::error::SpeechCallError;
use crate::api::speech_call::service::SPEECH_BODY_LIMIT;

pub(super) fn request(
    timeout: f64,
    url: &str,
    headers: HeaderMap,
    body: RequestBody,
) -> Result<OutboundRequest, SpeechCallError> {
    let deadline =
        Duration::try_from_secs_f64(timeout).map_err(|_invalid| SpeechCallError::Internal {
            message: format!("timeout must be a non-negative number of seconds, got {timeout}"),
        })?;
    let parsed = Url::parse(url).map_err(|source| SpeechCallError::Sdk {
        class: "APIConnectionError",
        message: source.to_string(),
    })?;
    Ok(OutboundRequest {
        method: Method::POST,
        url: parsed,
        query: Vec::new(),
        headers,
        body,
        deadline,
    })
}

pub(super) async fn content(reply: StreamReply) -> Result<BinaryContent, SpeechCallError> {
    if !(200..300).contains(&reply.status) {
        let status = reply.status;
        let bytes = read_error_body(reply.body).await;
        let message = String::from_utf8(bytes)
            .unwrap_or_else(|source| format!("the upstream error body is not UTF-8: {source}"));
        return Err(SpeechCallError::Provider {
            status,
            message,
            error_type: None,
            param: None,
            code: None,
        });
    }
    let response = SpeechResponse::from(reply);
    let status = response.status;
    let headers = response.headers.clone();
    let body = response
        .content(SPEECH_BODY_LIMIT)
        .await
        .map_err(SpeechCallError::from)?;
    Ok(BinaryContent {
        status,
        headers,
        body,
    })
}

pub(super) fn header_map(headers: &IndexMap<String, String>) -> Result<HeaderMap, SpeechCallError> {
    let mut map = HeaderMap::new();
    for (name, value) in headers {
        let header_name =
            HeaderName::from_bytes(name.as_bytes()).map_err(|source| SpeechCallError::Sdk {
                class: "OpenAIError",
                message: source.to_string(),
            })?;
        let header_value = HeaderValue::from_str(value).map_err(|source| SpeechCallError::Sdk {
            class: "OpenAIError",
            message: source.to_string(),
        })?;
        map.insert(header_name, header_value);
    }
    Ok(map)
}

mod tests;
