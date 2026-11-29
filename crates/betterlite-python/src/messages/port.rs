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
        self.send(call).await.map_err(MessagesFailure::into_native)
    }
}

impl MessagesCore {
    #[cfg_attr(test, mutants::skip)]
    async fn send(
        &self,
        call: NativeMessagesCall<()>,
    ) -> Result<MessagesEntryResult, MessagesFailure> {
        let context = FailureContext {
            model: &call.model,
            provider: Some(call.custom_llm_provider.as_str()),
            redactor: &self.redactor,
        };
        let pair = serde_json::to_value((&call.messages, &call.optional_request_params));
        let (messages, params): (Vec<PromptJson>, PromptObject) = pair
            .and_then(serde_json::from_value)
            .map_err(|error| context.transform(&TransformError::from(error)))?;
        let mut headers = forwarded_headers(&call.kwargs);
        let native = NativeRequest {
            provider: &call.custom_llm_provider,
            optional_params: &params,
            messages: &messages,
        };
        let api_base = call.resolved_api_base(false);
        let base = validate_environment(
            &mut headers,
            call.api_key.clone(),
            api_base,
            &native,
            &self.settings,
        )
        .map_err(|error| context.prepare(&error))?;
        let body = self
            .transform(&call)
            .await
            .map_err(|error| context.transform(&error))?;
        let url = messages_url(base.as_deref(), &self.settings);
        let mut request = outbound(&url, &headers, &body)
            .map_err(|error| MessagesFailure::plain(error.to_string()))?;
        request.deadline = deadline(&call.kwargs, call.stream, self.client.limits.read_timeout);
        let response = self
            .client
            .send_following(request)
            .await
            .map_err(|error| context.transport(&error))?;
        if call.stream {
            stream_answer(&self.client.limits, response, &context).await
        } else {
            reply(&self.client.limits, response, &context).await
        }
    }

    // transform_anthropic_messages_request: B1134's capability checks over the formed optional params.
    #[cfg_attr(test, mutants::skip)]
    async fn transform(&self, call: &NativeMessagesCall<()>) -> Result<Json, TransformError> {
        let messages: Vec<PromptJson> =
            serde_json::from_value(serde_json::to_value(&call.messages)?)?;
        let params: PromptObject =
            serde_json::from_value(serde_json::to_value(&call.optional_request_params)?)?;
        let mut keys = ModelCostKeys::default();
        let resolution = self.resolution();
        let catalogs = CatalogSources {
            patterns: &self.patterns,
            runtime: &self.source,
            packaged: &self.source,
        };
        let mut environment = self.capabilities(&mut keys, &resolution);
        let mut capabilities = AnthropicCapabilities {
            environment: &mut environment,
            catalogs: &catalogs,
            budgets: &self.budgets,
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
}

// kwargs.headers and kwargs.extra_headers, in the order LiteLLM merges them.
#[cfg_attr(test, mutants::skip)]
fn forwarded_headers(kwargs: &IndexMap<String, Json>) -> IndexMap<String, String> {
    let mut headers: IndexMap<String, String> = IndexMap::new();
    for key in ["headers", "extra_headers"] {
        let Some(Json::Object(fields)) = kwargs.get(key) else {
            continue;
        };
        for (name, value) in fields {
            let Json::Text(text) = value else {
                continue;
            };
            headers.insert(name.clone(), text.clone());
        }
    }
    headers
}

// The url, headers and body of one provider request, as the caller's own text forms them.
#[derive(Debug, thiserror::Error)]
enum RequestError {
    #[error("the messages url {0} is invalid: {1}")]
    Url(String, #[source] url::ParseError),
    #[error("the header name {0} is invalid: {1}")]
    HeaderName(String, #[source] InvalidHeaderName),
    #[error("the header {0} is invalid: {1}")]
    HeaderValue(String, #[source] InvalidHeaderValue),
    #[error("the messages request is not JSON: {0}")]
    Body(#[from] serde_json::Error),
}

#[cfg_attr(test, mutants::skip)]
fn outbound(
    url: &str,
    headers: &IndexMap<String, String>,
    body: &Json,
) -> Result<OutboundRequest, RequestError> {
    Ok(OutboundRequest {
        method: Method::POST,
        url: Url::parse(url).map_err(|source| RequestError::Url(url.to_owned(), source))?,
        query: Vec::new(),
        headers: header_map(headers)?,
        body: RequestBody::Json(serde_json::to_vec(body)?),
        deadline: Duration::ZERO,
    })
}

#[cfg_attr(test, mutants::skip)]
fn header_map(headers: &IndexMap<String, String>) -> Result<HeaderMap, RequestError> {
    let mut map = HeaderMap::new();
    for (header, text) in headers {
        let name = HeaderName::from_bytes(header.as_bytes())
            .map_err(|source| RequestError::HeaderName(header.clone(), source))?;
        let value = HeaderValue::from_str(text)
            .map_err(|source| RequestError::HeaderValue(header.clone(), source))?;
        map.insert(name, value);
    }
    Ok(map)
}

// LiteLLM's timeout, stream_timeout and its 6000 second default.
#[cfg_attr(test, mutants::skip)]
fn deadline(kwargs: &IndexMap<String, Json>, stream: bool, default: Duration) -> Duration {
    let specific = if stream {
        seconds(kwargs.get("stream_timeout"))
    } else {
        None
    };
    specific
        .or_else(|| seconds(kwargs.get("timeout")))
        .unwrap_or(default)
}

#[cfg_attr(test, mutants::skip)]
fn seconds(value: Option<&Json>) -> Option<Duration> {
    match value? {
        Json::Number(number) => number
            .as_f64()
            .and_then(|seconds| Duration::try_from_secs_f64(seconds).ok()),
        Json::Null | Json::Bool(_) | Json::Text(_) | Json::List(_) | Json::Object(_) => None,
    }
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
