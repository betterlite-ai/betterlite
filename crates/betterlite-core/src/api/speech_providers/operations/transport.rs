use std::time::Duration;

use betterlite_http::proxy::UpstreamResponse;
use betterlite_http::proxy::outbound::{OutboundRequest, RequestBody};
use betterlite_openai::files::transport::StreamReply;
use betterlite_openai::speech::result::{SpeechResponse, SpeechTransport, read_error_body};
use http::Method;
use http::header::{HeaderMap, HeaderName, HeaderValue};
use indexmap::IndexMap;
use secrecy::SecretString;
use url::Url;

use crate::api::speech_call::error::SpeechCallError;
use crate::api::speech_call::operations::SpeechOperation;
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

pub(super) async fn send<T>(
    transport: &T,
    request: OutboundRequest,
) -> Result<StreamReply, SpeechCallError>
where
    T: SpeechTransport,
{
    transport
        .send(request)
        .await
        .map_err(|source| SpeechCallError::Sdk {
            class: "APIConnectionError",
            message: source.to_string(),
        })
}

// a status outside 2xx is the provider's error, its body read as the message
async fn success(reply: StreamReply) -> Result<StreamReply, SpeechCallError> {
    if (200..300).contains(&reply.status) {
        return Ok(reply);
    }
    let status = reply.status;
    let bytes = read_error_body(reply.body).await;
    let message = String::from_utf8(bytes)
        .unwrap_or_else(|source| format!("the upstream error body is not UTF-8: {source}"));
    Err(SpeechCallError::Provider {
        status,
        message,
        error_type: None,
        param: None,
        code: None,
    })
}

// the reply read whole under the speech body limit, its header map kept for a transform that reads it
pub(super) async fn buffered(reply: StreamReply) -> Result<UpstreamResponse, SpeechCallError> {
    let checked = success(reply).await?;
    let status = checked.status;
    let headers = checked.headers.clone();
    let body = SpeechResponse::from(checked)
        .content(SPEECH_BODY_LIMIT)
        .await
        .map_err(SpeechCallError::from)?;
    Ok(UpstreamResponse {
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

// the call's extra_headers as the handler passes them on, each value a string
pub(super) fn extra_headers(
    operation: &SpeechOperation<'_>,
) -> Result<IndexMap<String, String>, SpeechCallError> {
    let mut extra = IndexMap::new();
    if let Some(fields) = &operation.extra_headers {
        for (name, value) in fields {
            let text = value.as_str().ok_or_else(|| SpeechCallError::Sdk {
                class: "ValueError",
                message: format!("the extra_headers value for {name} must be a string"),
            })?;
            extra.insert(name.clone(), text.to_owned());
        }
    }
    Ok(extra)
}

// the call's own key from litellm_params, an empty one counting as unset
pub(super) fn explicit_key(operation: &SpeechOperation<'_>) -> Option<SecretString> {
    operation
        .litellm_params
        .get("api_key")
        .and_then(|value| value.as_str())
        .filter(|text| !text.is_empty())
        .map(SecretString::from)
}

mod tests;
