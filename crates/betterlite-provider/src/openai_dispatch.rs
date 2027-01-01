use betterlite_http::proxy::ProxiedClient;
use betterlite_models::model_registration::JsonObject;
use betterlite_models::{controls::json_value::JsonValue, cost_breakdown::CostBreakdown};
use betterlite_openai::chat::ChatRequest;
use betterlite_openai::chat::response::ChatResponse;
use betterlite_openai::credentials::stream_options::apply_stream_options;
use betterlite_openai::embedding::{EmbeddingRequest, EmbeddingResponse};
use betterlite_openai::openai_base_config::{CatalogCapabilities, Headers};
use betterlite_openai::request::passthrough_headers;
use betterlite_openai::text_completion_transport::stream::CompletionStream;
use http::Method;
use indexmap::IndexMap;
use rust_decimal::Decimal;
use serde::de::IgnoredAny;
use serde::{Deserialize, Serialize};

use crate::aiohttp_openai_dispatch::AiohttpChatResponse;
use crate::operation::{
    ChatCompletion, ChatOperation, EmbeddingOperation, OperationError, OperationRequest,
    OperationResult, RequestKind, success,
};
use crate::prepared::body::headers::{openai_headers, supplied_error};
use crate::prepared::body::{chat_fields, encode, parse};
use crate::prepared::deployment::Deployment;
use crate::prepared::{PreparedChat, PreparedHttp, PreparedKind, PreparedRequest, Upstream};
use crate::provider::Adapter;
use crate::regional_host_dispatch::gateway::prepare::TEXT_COMPLETION_STREAM_ABSENT;
use crate::transform_retry::{TransformRetry, send_with_retry};
use compose::embedding_prepared;

pub mod call;
pub mod compose;
pub mod dispatch;
pub mod error;
#[cfg(any(test, feature = "testing"))]
pub mod fixtures;
pub mod headers;
pub mod logging;
pub mod metadata;
mod system_first;
mod tests;
pub mod text;
pub mod transport;

// the executor's embedding path caps a provider answer at 32 MiB
pub(crate) const EMBEDDING_BODY_LIMIT: usize = 0x0200_0000;

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct OpenAi;

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct OpenAiRequest;

// The text branch's results; a projected text reply is a chat completion and travels in that variant instead.
pub enum OpenAiResult {
    Text(Box<JsonValue>),
    TextStream(Box<CompletionStream>),
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct OpenAiPrepared;

impl Adapter for OpenAi {
    const NAME: &'static str = "openai";

    fn prepare(
        &self,
        request: &OperationRequest,
        deployment: &Deployment,
        catalog: &CatalogCapabilities,
    ) -> Result<PreparedRequest, OperationError> {
        match request.kind() {
            RequestKind::Chat(chat) => chat_request(chat, deployment, catalog, false),
            RequestKind::Stream(chat) => chat_request(chat, deployment, catalog, true),
            RequestKind::Embedding(embedding) => embedding_request(embedding, deployment),
            RequestKind::Other => Err(unsupported()),
        }
    }

    async fn execute(
        &self,
        client: &ProxiedClient,
        prepared: &PreparedRequest,
        deployment: &Deployment,
    ) -> Result<Upstream, OperationError> {
        send_with_retry(client, prepared, deployment, self).await
    }

    fn decode(
        &self,
        prepared: &PreparedRequest,
        upstream: Upstream,
    ) -> Result<OperationResult, OperationError> {
        match (prepared.kind(), upstream) {
            (PreparedKind::Chat(chat), Upstream::Buffered(response)) => {
                if let Some(limit) = recovery::output_limit(chat, &response)? {
                    return Ok(limit);
                }
                let body = success(response)?.body;
                completion(&body, chat.client_model.as_deref())
                    .map(OperationResult::Chat)
                    .map_err(|source| OperationError::Decode {
                        operation: "chat",
                        source,
                    })
            }
            (PreparedKind::Stream(_), Upstream::Streaming(response)) => {
                Ok(OperationResult::Stream(Box::new(response)))
            }
            // a refused stream arrives as a finished body, which the caller renders as the provider's own error
            (PreparedKind::Stream(chat), Upstream::Buffered(response)) => {
                if let Some(limit) = recovery::output_limit(chat, &response)? {
                    return Ok(limit);
                }
                success(response)?;
                Err(unsupported())
            }
            (PreparedKind::Embedding(embedding), Upstream::Buffered(response)) => {
                let mut decoded: EmbeddingResponse = parse(response, "embedding")?;
                decoded.model = embedding.client_model.clone().unwrap_or(decoded.model);
                Ok(OperationResult::Embedding(Box::new(decoded)))
            }
            (PreparedKind::Chat(_) | PreparedKind::Embedding(_), Upstream::Streaming(_))
            | (
                PreparedKind::Other,
                Upstream::Buffered(_) | Upstream::Streaming(_) | Upstream::Anthropic(_),
            )
            | (
                PreparedKind::Chat(_) | PreparedKind::Stream(_) | PreparedKind::Embedding(_),
                Upstream::Anthropic(_),
            ) => Err(unsupported()),
        }
    }
}

#[derive(Deserialize, Serialize)]
#[serde(untagged)]
pub(crate) enum ReportedCost {
    Text(String),
    Number(#[serde(with = "rust_decimal::serde::arbitrary_precision")] Decimal),
    Breakdown(Box<CostBreakdown>),
}

#[derive(Default, Deserialize, Serialize)]
pub(crate) struct ReportedUsage<Tokens = IgnoredAny> {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) cost: Option<ReportedCost>,
    #[serde(flatten)]
    pub(crate) tokens: Tokens,
}

pub(crate) type Incoming<T> = Report<JsonObject, Option<ReportedUsage<T>>>;
#[derive(Deserialize, Serialize)]
pub(crate) struct Report<Body, Tokens> {
    #[serde(flatten)]
    pub(crate) body: Body,
    pub(crate) usage: Tokens,
}

#[derive(Deserialize)]
struct ReplyExtras {
    choices: Vec<ChoiceExtras>,
    usage: Option<ReportedUsage>,
}

#[derive(Deserialize)]
struct ChoiceExtras {
    message: MessageExtras,
}

#[derive(Deserialize)]
struct MessageExtras {
    provider_specific_fields: Option<IndexMap<String, JsonValue>>,
}

pub fn completion(body: &[u8], model: Option<&str>) -> serde_json::Result<ChatCompletion> {
    let mut reply = serde_json::from_slice::<ChatResponse>(body)?.for_client(model);
    let extras: ReplyExtras = serde_json::from_slice(body)?;
    if let Some(cost) = extras.usage.and_then(|usage| usage.cost) {
        let value = serde_json::to_value(cost)?;
        reply.usage.passthrough.insert(String::from("cost"), value);
    }
    let key = "provider_specific_fields";
    let supplied = |row: &ChoiceExtras| row.message.provider_specific_fields.is_some();
    if !extras.choices.iter().any(supplied) {
        return Ok(ChatCompletion::OpenAi(Box::new(reply)));
    }
    // Only the extended chat shape can carry provider fields alongside the normalized refusal.
    let mut extended: AiohttpChatResponse = serde_json::from_value(serde_json::to_value(&reply)?)?;
    extended.usage = reply.usage;
    extended.service_tier = reply.service_tier;
    for (choice, extra) in extended.choices.iter_mut().zip(extras.choices) {
        if let Some(mut given) = extra.message.provider_specific_fields
            && let Some(JsonValue::Object(normalized)) = choice.message.extra.get_mut(key)
        {
            given.extend(normalized.drain(..));
            *normalized = given;
        }
    }
    Ok(ChatCompletion::AiohttpOpenAi(Box::new(extended)))
}

fn unsupported() -> OperationError {
    OperationError::UnsupportedOperation {
        provider: String::from(OpenAi::NAME),
        operation: String::from("provider endpoint"),
    }
}

fn chat_request(
    chat: &ChatOperation,
    deployment: &Deployment,
    catalog: &CatalogCapabilities,
    stream: bool,
) -> Result<PreparedRequest, OperationError> {
    let absent = !chat.request.stream
        && chat
            .request
            .passthrough
            .contains_key(TEXT_COMPLETION_STREAM_ABSENT);
    let mut fields = chat_fields(&chat.request, &chat.model, catalog, deployment)?;
    system_first::instructions_first(&mut fields, deployment)?;
    fields.shift_remove(TEXT_COMPLETION_STREAM_ABSENT);
    stream_fields(&mut fields, &chat.request, deployment, absent);
    let body = encode(fields)?;
    let http = PreparedHttp {
        method: Method::POST,
        url: deployment.endpoint.clone(),
        headers: openai_headers(deployment, Some(&chat.request))?,
        body,
        deadline: deployment.timeout,
        body_limit: None,
    };
    // LiteLLM's for _ in range(2) resend loop runs only when litellm.drop_params is on
    let retry = if deployment.global_drop_params {
        TransformRetry::bounded(2)?
    } else {
        TransformRetry::DISABLED
    };
    let prepared = PreparedChat {
        http,
        retry,
        client_model: chat.request.model.clone(),
    };
    Ok(if stream {
        PreparedRequest::Stream(Box::new(prepared))
    } else {
        PreparedRequest::Chat(Box::new(prepared))
    })
}

// LiteLLM's experimental OpenAI handler writes the stream flag it got and adds no stream_options; the SDK pops the flag for buffered calls
fn stream_fields(
    fields: &mut IndexMap<String, JsonValue>,
    request: &ChatRequest,
    deployment: &Deployment,
    absent: bool,
) {
    let experimental = deployment
        .regional
        .as_deref()
        .is_some_and(|runtime| runtime.hosted.experimental_handler);
    if experimental && !absent {
        fields.insert(String::from("stream"), JsonValue::Bool(request.stream));
    }
    if !experimental && request.stream {
        apply_stream_options(fields, &deployment.api_base);
    }
}

// What main.py's OpenAI embedding branch hands the SDK: the body fields, the three format sources and the merged headers.
struct EmbeddingBody<'call> {
    model: &'call str,
    request: &'call EmbeddingRequest,
    explicit_format: Option<&'call str>,
    configured_format: Option<&'call str>,
    headers: Option<&'call Headers>,
    client_model: Option<String>,
}

fn requested_encoding_format(body: &EmbeddingBody<'_>) -> Option<String> {
    headers::present_text(body.explicit_format)
        .or_else(|| body.request.encoding_format.map(compose::encoding_text))
        .or(body.configured_format)
        .filter(|format| !format.trim().eq_ignore_ascii_case("none"))
        .map(str::to_owned)
}

fn embedding_request(
    embedding: &EmbeddingOperation,
    deployment: &Deployment,
) -> Result<PreparedRequest, OperationError> {
    let request = &embedding.request;
    let headers =
        passthrough_headers(&request.passthrough, None, [None, None]).map_err(supplied_error)?;
    let body = EmbeddingBody {
        model: &embedding.model,
        request,
        // a row's format text the typed field cannot hold, or the configured default checked_request gave only the OpenAI branch
        explicit_format: request
            .passthrough
            .get("encoding_format")
            .and_then(|value| value.as_str()),
        configured_format: None,
        headers: Some(&headers),
        client_model: request.model.clone(),
    };
    embedding_prepared(deployment, body)
}

mod recovery;
