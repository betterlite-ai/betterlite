use std::time::Duration;

use betterlite_http::proxy::outbound::{OutboundRequest, RequestBody};
use betterlite_models::decisions::Json;
use betterlite_models::headers::provider_specific::{
    ProviderSpecificHeader, provider_specific_headers,
};
use http::Method;
use http::header::{HeaderMap, HeaderName, HeaderValue, InvalidHeaderName, InvalidHeaderValue};
use indexmap::IndexMap;
use url::Url;

// kwargs.headers, kwargs.extra_headers and the provider-scoped headers, in the order LiteLLM merges them.
#[cfg_attr(test, mutants::skip)]
pub fn forwarded_headers(
    kwargs: &IndexMap<String, Json>,
    provider: &str,
) -> Result<IndexMap<String, String>, RequestError> {
    let mut headers: IndexMap<String, String> = IndexMap::new();
    for key in ["headers", "extra_headers"] {
        let Some(value) = kwargs.get(key).filter(|value| !matches!(value, Json::Null)) else {
            continue;
        };
        let fields: IndexMap<String, String> = serde_json::to_value(value)
            .and_then(serde_json::from_value)
            .map_err(|source| RequestError::Headers(key, source))?;
        headers.extend(fields);
    }
    headers.extend(provider_headers(kwargs, provider)?);
    Ok(headers)
}

// kwargs.provider_specific_header: one entry or a list of them, scoped to the provider that runs the call.
#[cfg_attr(test, mutants::skip)]
pub fn provider_headers(
    kwargs: &IndexMap<String, Json>,
    provider: &str,
) -> Result<IndexMap<String, String>, RequestError> {
    let value = match kwargs.get("provider_specific_header") {
        None | Some(Json::Null) => return Ok(IndexMap::new()),
        Some(value) => value,
    };
    let list = if matches!(value, Json::List(_)) {
        value.clone()
    } else {
        Json::List(vec![value.clone()])
    };
    let entries: Vec<ProviderSpecificHeader> = serde_json::to_value(&list)
        .and_then(serde_json::from_value)
        .map_err(RequestError::ProviderHeaders)?;
    Ok(provider_specific_headers(Some(&entries), Some(provider)))
}

// kwargs.additional_drop_params: absent or null has none, a list of names is used as given.
#[cfg_attr(test, mutants::skip)]
pub(super) fn requested_drops(
    kwargs: &IndexMap<String, Json>,
) -> Result<Vec<String>, RequestError> {
    let Some(value) = kwargs
        .get("additional_drop_params")
        .filter(|value| !matches!(value, Json::Null))
    else {
        return Ok(Vec::new());
    };
    serde_json::to_value(value)
        .and_then(serde_json::from_value::<Vec<String>>)
        .map_err(RequestError::DropParams)
}

// The url, headers and body of one provider request, as the caller's own text forms them.
#[derive(Debug, thiserror::Error)]
pub enum RequestError {
    #[error("the messages url {0} is invalid: {1}")]
    Url(String, #[source] url::ParseError),
    #[error("the header name {0} is invalid: {1}")]
    HeaderName(String, #[source] InvalidHeaderName),
    #[error("the header {0} is invalid: {1}")]
    HeaderValue(String, #[source] InvalidHeaderValue),
    #[error("the {0} kwarg must be an object of string headers: {1}")]
    Headers(&'static str, #[source] serde_json::Error),
    #[error("the additional_drop_params kwarg must be a list of names: {0}")]
    DropParams(#[source] serde_json::Error),
    #[error("the {0} kwarg must be a non-negative number of seconds")]
    Timeout(&'static str),
    #[error("the provider_specific_header kwarg must be one entry or a list of them: {0}")]
    ProviderHeaders(#[source] serde_json::Error),
    #[error("the messages request is not JSON: {0}")]
    Body(#[from] serde_json::Error),
}

#[cfg_attr(test, mutants::skip)]
pub fn outbound(
    url: &str,
    headers: &IndexMap<String, String>,
    body: &Json,
) -> Result<OutboundRequest, RequestError> {
    let mut map = HeaderMap::new();
    for (header, text) in headers {
        let name = HeaderName::from_bytes(header.as_bytes())
            .map_err(|source| RequestError::HeaderName(header.clone(), source))?;
        let value = HeaderValue::from_str(text)
            .map_err(|source| RequestError::HeaderValue(header.clone(), source))?;
        map.insert(name, value);
    }
    Ok(OutboundRequest {
        method: Method::POST,
        url: Url::parse(url).map_err(|source| RequestError::Url(url.to_owned(), source))?,
        query: Vec::new(),
        headers: map,
        body: RequestBody::Json(serde_json::to_vec(body)?),
        deadline: Duration::ZERO,
    })
}

// _resolve_anthropic_messages_timeout: stream_timeout on a stream, then timeout, then request_timeout, then 600 s.
#[cfg_attr(test, mutants::skip)]
pub fn deadline(kwargs: &IndexMap<String, Json>, stream: bool) -> Result<Duration, RequestError> {
    if stream && let Some(limit) = seconds(kwargs.get("stream_timeout"), "stream_timeout")? {
        return Ok(limit);
    }
    seconds(kwargs.get("timeout"), "timeout")?
        .or(seconds(kwargs.get("request_timeout"), "request_timeout")?)
        .map_or(Ok(Duration::from_secs(600)), Ok)
}

// A timeout kwarg: absent or null has none, a number or a numeric string is seconds, anything else names it.
#[cfg_attr(test, mutants::skip)]
fn seconds(value: Option<&Json>, kwarg: &'static str) -> Result<Option<Duration>, RequestError> {
    let Some(given) = value.filter(|candidate| !matches!(candidate, Json::Null)) else {
        return Ok(None);
    };
    let parsed = match given {
        Json::Number(number) => number.as_f64(),
        Json::Text(digits) => digits.parse::<f64>().ok(),
        Json::Null | Json::Bool(_) | Json::List(_) | Json::Object(_) => None,
    }
    .ok_or(RequestError::Timeout(kwarg))?;
    Ok(Some(
        Duration::try_from_secs_f64(parsed).map_err(|_source| RequestError::Timeout(kwarg))?,
    ))
}
