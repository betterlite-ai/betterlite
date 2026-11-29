use std::str::from_utf8;
use std::time::Duration;

use async_trait::async_trait;
use betterlite_anthropic::anthropic_capability_catalog::CatalogSources;
use betterlite_core::api::anthropic_beta_filter::native_injection::NativeRequest;
use betterlite_core::api::messages_native_call::error::NativeMessagesFailure;
use betterlite_core::api::messages_native_call::seams::{NativeMessagesCall, NativeMessagesPort};
use betterlite_core::api::messages_native_execute::entry::MessagesEntryResult;
use betterlite_core::api::messages_native_prepare::environment::validate_environment;
use betterlite_core::api::messages_native_prepare::url::messages_url;
use betterlite_core::api::messages_native_transform::capabilities::AnthropicCapabilities;
use betterlite_core::api::messages_native_transform::error::TransformError;
use betterlite_core::api::messages_native_transform::request::{
    TransformRequest, transform_native_request,
};
use betterlite_http::proxy::StreamResponse;
use betterlite_http::proxy::limits::TransportLimits;
use betterlite_http::proxy::outbound::{OutboundRequest, RequestBody};
use betterlite_models::decisions::Json;
use betterlite_models::headers::provider_specific::{
    ProviderSpecificHeader, provider_specific_headers,
};
use betterlite_models::model_catalog_keys::ModelCostKeys;
use betterlite_prompts::arguments::json::{Json as PromptJson, Object as PromptObject};
use http::Method;
use http::header::{HeaderMap, HeaderName, HeaderValue, InvalidHeaderName, InvalidHeaderValue};
use indexmap::IndexMap;
use url::Url;

use super::convert::MessagesFailure;
use super::convert::failure::FailureContext;
use super::session::{ANTHROPIC, MessagesCore};
use super::stream::SseStream;

// The provider half of anthropic_messages_handler: validate, transform, send, and hand back the body or its stream.
#[async_trait]
impl NativeMessagesPort<()> for MessagesCore {
    #[cfg_attr(test, mutants::skip)]
    async fn execute(
        &self,
        call: NativeMessagesCall<()>,
    ) -> Result<MessagesEntryResult, NativeMessagesFailure> {
        let answer = send_request(self, call).await;
        answer.map_err(MessagesFailure::into_native)
    }
}

#[cfg_attr(test, mutants::skip)]
async fn send_request(
    core: &MessagesCore,
    call: NativeMessagesCall<()>,
) -> Result<MessagesEntryResult, MessagesFailure> {
    let context = FailureContext {
        model: &call.model,
        provider: Some(call.custom_llm_provider.as_str()),
        redactor: &core.redactor,
    };
    let request = prepared_request(core, &call, &context).await?;
    let response = core
        .client
        .send_following(request)
        .await
        .map_err(|error| context.transport(&error))?;
    if call.stream {
        stream_answer(&core.client.limits, response, &context).await
    } else {
        reply(&core.client.limits, response, &context).await
    }
}

#[cfg_attr(test, mutants::skip)]
async fn prepared_request(
    core: &MessagesCore,
    call: &NativeMessagesCall<()>,
    context: &FailureContext<'_>,
) -> Result<OutboundRequest, MessagesFailure> {
    let pair = serde_json::to_value((&call.messages, &call.optional_request_params));
    let (messages, params): (Vec<PromptJson>, PromptObject) = pair
        .and_then(serde_json::from_value)
        .map_err(|error| context.transform(&TransformError::from(error)))?;
    let mut headers = forwarded_headers(&call.kwargs, &call.custom_llm_provider)
        .map_err(|error| MessagesFailure::plain(error.to_string()))?;
    let native = NativeRequest {
        provider: &call.custom_llm_provider,
        optional_params: &params,
        messages: &messages,
    };
    let base = validate_environment(
        &mut headers,
        call.api_key.clone(),
        call.resolved_api_base(false),
        &native,
        &core.settings,
    )
    .map_err(|error| context.prepare(&error))?;
    let body = transform_request(core, call, messages, params)
        .await
        .map_err(|error| context.transform(&error))?;
    let url = messages_url(base.as_deref(), &core.settings);
    let mut request = outbound(&url, &headers, &body)
        .map_err(|error| MessagesFailure::plain(error.to_string()))?;
    request.deadline = deadline(&call.kwargs, call.stream)
        .map_err(|error| MessagesFailure::plain(error.to_string()))?;
    Ok(request)
}

// transform_anthropic_messages_request: B1134's capability checks over the formed optional params.
#[cfg_attr(test, mutants::skip)]
async fn transform_request(
    core: &MessagesCore,
    call: &NativeMessagesCall<()>,
    messages: Vec<PromptJson>,
    params: PromptObject,
) -> Result<Json, TransformError> {
    let mut keys = ModelCostKeys::default();
    let resolution = core.resolution();
    let catalogs = CatalogSources {
        patterns: &core.patterns,
        runtime: &core.source,
        packaged: &core.source,
    };
    let mut environment = core.capabilities(&mut keys, &resolution);
    let mut capabilities = AnthropicCapabilities {
        environment: &mut environment,
        catalogs: &catalogs,
        budgets: &core.budgets,
        llm_provider: ANTHROPIC,
    };
    let body = transform_native_request(
        &mut capabilities,
        TransformRequest {
            model: &call.model,
            messages,
            optional_params: params,
            custom_llm_provider: &call.custom_llm_provider,
            strips_billing_metadata: false,
        },
    )
    .await?;
    Ok(serde_json::from_value(serde_json::to_value(&body)?)?)
}

// kwargs.headers, kwargs.extra_headers and the provider-scoped headers, in the order LiteLLM merges them.
#[cfg_attr(test, mutants::skip)]
pub(super) fn forwarded_headers(
    kwargs: &IndexMap<String, Json>,
    provider: &str,
) -> Result<IndexMap<String, String>, RequestError> {
    let mut headers: IndexMap<String, String> = IndexMap::new();
    for key in ["headers", "extra_headers"] {
        let Some(value) = kwargs.get(key).filter(|value| !matches!(value, Json::Null)) else {
            continue;
        };
        let fields: IndexMap<String, String> =
            decoded(value).map_err(|source| RequestError::Headers(key, source))?;
        headers.extend(fields);
    }
    headers.extend(provider_headers(kwargs, provider)?);
    Ok(headers)
}

// One kwarg as JSON in a typed shape; the caller names the field when serde refuses it.
#[cfg_attr(test, mutants::skip)]
fn decoded<T: serde::de::DeserializeOwned>(value: &Json) -> Result<T, serde_json::Error> {
    serde_json::to_value(value).and_then(serde_json::from_value)
}

// kwargs.provider_specific_header: one entry or a list of them, scoped to the provider that runs the call.
#[cfg_attr(test, mutants::skip)]
fn provider_headers(
    kwargs: &IndexMap<String, Json>,
    provider: &str,
) -> Result<IndexMap<String, String>, RequestError> {
    let value = match kwargs.get("provider_specific_header") {
        None | Some(Json::Null) => return Ok(IndexMap::new()),
        Some(value) => value,
    };
    let entries: Vec<ProviderSpecificHeader> = if matches!(value, Json::List(_)) {
        decoded(value).map_err(RequestError::ProviderHeaders)?
    } else {
        vec![decoded(value).map_err(RequestError::ProviderHeaders)?]
    };
    Ok(provider_specific_headers(Some(&entries), Some(provider)))
}

// The url, headers and body of one provider request, as the caller's own text forms them.
#[derive(Debug, thiserror::Error)]
pub(super) enum RequestError {
    #[error("the messages url {0} is invalid: {1}")]
    Url(String, #[source] url::ParseError),
    #[error("the header name {0} is invalid: {1}")]
    HeaderName(String, #[source] InvalidHeaderName),
    #[error("the header {0} is invalid: {1}")]
    HeaderValue(String, #[source] InvalidHeaderValue),
    #[error("the {0} kwarg must be an object of string headers: {1}")]
    Headers(&'static str, #[source] serde_json::Error),
    #[error("the {0} kwarg must be a non-negative number of seconds")]
    Timeout(&'static str),
    #[error("the provider_specific_header kwarg must be one entry or a list of them: {0}")]
    ProviderHeaders(#[source] serde_json::Error),
    #[error("the messages request is not JSON: {0}")]
    Body(#[from] serde_json::Error),
}

#[cfg_attr(test, mutants::skip)]
fn outbound(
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
fn deadline(kwargs: &IndexMap<String, Json>, stream: bool) -> Result<Duration, RequestError> {
    if stream {
        if let Some(seconds) = seconds(kwargs.get("stream_timeout"), "stream_timeout")? {
            return Ok(seconds);
        }
    }
    seconds(kwargs.get("timeout"), "timeout")?
        .or(seconds(kwargs.get("request_timeout"), "request_timeout")?)
        .map_or(Ok(Duration::from_secs(600)), Ok)
}

// A timeout kwarg: absent or null has none, a number or a numeric string is seconds, anything else names it.
#[cfg_attr(test, mutants::skip)]
fn seconds(value: Option<&Json>, kwarg: &'static str) -> Result<Option<Duration>, RequestError> {
    let Some(value) = value.filter(|value| !matches!(value, Json::Null)) else {
        return Ok(None);
    };
    let parsed = match value {
        Json::Number(number) => number.as_f64(),
        Json::Text(text) => text.parse::<f64>().ok(),
        Json::Bool(_) | Json::List(_) | Json::Object(_) => None,
    }
    .ok_or(RequestError::Timeout(kwarg))?;
    Ok(Some(
        Duration::try_from_secs_f64(parsed).map_err(|_source| RequestError::Timeout(kwarg))?,
    ))
}

// A non-stream answer: the provider's JSON body, or the class its error status maps to.
#[cfg_attr(test, mutants::skip)]
async fn reply(
    limits: &TransportLimits,
    response: StreamResponse,
    context: &FailureContext<'_>,
) -> Result<MessagesEntryResult, MessagesFailure> {
    let upstream = response
        .buffered(limits.body_bytes)
        .await
        .map_err(|error| context.transport(&error))?;
    if upstream.status >= 400_u16 {
        let text = from_utf8(&upstream.body).unwrap_or("");
        return Err(context.status(upstream.status, text));
    }
    let body = serde_json::from_slice::<Json>(&upstream.body).map_err(|error| {
        MessagesFailure::plain(format!("the messages response is not JSON: {error}"))
    })?;
    Ok(MessagesEntryResult::Response(body))
}

// A stream answer: the error status is read before any chunk is handed to Python.
#[cfg_attr(test, mutants::skip)]
async fn stream_answer(
    limits: &TransportLimits,
    response: StreamResponse,
    context: &FailureContext<'_>,
) -> Result<MessagesEntryResult, MessagesFailure> {
    let status = response.response.status().as_u16();
    if status >= 400_u16 {
        let upstream = response
            .buffered(limits.body_bytes)
            .await
            .map_err(|error| context.transport(&error))?;
        let text = from_utf8(&upstream.body).unwrap_or("");
        return Err(context.status(status, text));
    }
    Ok(MessagesEntryResult::Stream(Box::new(SseStream {
        inner: response.body_stream(),
    })))
}
