use betterlite_http::proxy::{ProxiedClient, StreamResponse};
use betterlite_models::controls::json_value::JsonValue;
use betterlite_openai::chat::ChatRequest;
use betterlite_openai::chat::response::{ChatResponse, ChatUsage};
use betterlite_openai::credentials::stream_options::apply_stream_options;
use betterlite_openai::embedding::EmbeddingResponse;
use betterlite_openai::openai_base_config::CatalogCapabilities;
use betterlite_openai::text_completion_transport::stream::CompletionStream;
use betterlite_streaming::stream_chunk_shaping::records::StreamOptions;
use betterlite_tokenizer::count::request::Message;
use http::header::{ACCEPT, AUTHORIZATION, CONTENT_LENGTH, CONTENT_TYPE};
use http::{HeaderMap, HeaderValue, Method};
use indexmap::IndexMap;
use rust_decimal::Decimal;
use secrecy::ExposeSecret as _;
use serde::{Deserialize, Serialize};

use crate::aiohttp_openai_dispatch::AiohttpChatResponse;
use crate::bedrock_dispatch::frames::projection::consolidate;
use crate::operation::{
    ChatCompletion, ChatOperation, EmbeddingOperation, OperationError, OperationRequest,
    OperationResult, RequestKind, success,
};
use crate::prepared::Upstream::{Anthropic, Buffered, Streaming};
use crate::prepared::body::headers::openai_headers;
use crate::prepared::body::{authorization_value, chat_fields, encode, parse, request_fields};
use crate::prepared::deployment::Deployment;
use crate::prepared::{PreparedChat, PreparedHttp, PreparedKind, PreparedRequest, Upstream};
use crate::provider::Adapter;
use crate::regional_host_dispatch::gateway::prepare::TEXT_COMPLETION_STREAM_ABSENT;
use crate::stream_frames::ReportedUsage;
use crate::transform_retry::{TransformRetry, send_with_retry};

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
const EMBEDDING_BODY_LIMIT: usize = 0x0200_0000;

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
            (PreparedKind::Chat(chat), Buffered(response)) => {
                if let Some(limit) = recovery::output_limit(chat, &response)? {
                    return Ok(limit);
                }
                let checked = success(response)?;
                completion(&checked.body, chat.client_model.as_deref())
                    .map(OperationResult::Chat)
                    .map_err(|source| OperationError::Decode {
                        operation: "chat",
                        source,
                    })
            }
            (PreparedKind::Stream(chat), Streaming(response)) => {
                let (mut head, lease, body) = response.into_parts();
                head.headers_mut().remove(CONTENT_LENGTH);
                let frames = consolidate(body, &chat.http.body);
                let stream = StreamResponse::from_stream(head, lease, frames);
                Ok(OperationResult::Stream(Box::new(stream)))
            }
            // a refused stream arrives as a finished body, which the caller renders as the provider's own error
            (PreparedKind::Stream(chat), Buffered(response)) => {
                if let Some(limit) = recovery::output_limit(chat, &response)? {
                    return Ok(limit);
                }
                success(response)?;
                Err(unsupported())
            }
            (PreparedKind::Embedding(embedding), Buffered(response)) => {
                let mut decoded: EmbeddingResponse = parse(response, "embedding")?;
                decoded.model = embedding.client_model.clone().unwrap_or(decoded.model);
                Ok(OperationResult::Embedding(Box::new(decoded)))
            }
            (PreparedKind::Chat(_) | PreparedKind::Embedding(_), Streaming(_))
            | (PreparedKind::Other, Buffered(_) | Streaming(_) | Anthropic(_))
            | (
                PreparedKind::Chat(_) | PreparedKind::Stream(_) | PreparedKind::Embedding(_),
                Anthropic(_),
            ) => Err(unsupported()),
        }
    }
}

// The proxy preserves the exact wire spelling. The dashboard only displays a usable amount.
#[derive(Debug, Serialize)]
#[serde(transparent)]
pub struct QuotedCost {
    pub original: String,
    #[serde(skip)]
    pub amount: Option<Decimal>,
}

impl From<String> for QuotedCost {
    fn from(original: String) -> Self {
        let amount = original.trim().parse().ok();
        Self { original, amount }
    }
}

#[derive(Default, Deserialize)]
pub(crate) struct Options {
    pub(crate) stream_options: Option<StreamOptions>,
    pub(crate) messages: Option<Vec<Message>>,
}

#[derive(Deserialize)]
struct ReplyExtras {
    choices: Vec<ChoiceExtras>,
    usage: Option<ReportedUsage<ChatUsage>>,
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
    if extras
        .choices
        .iter()
        .all(|row| row.message.provider_specific_fields.is_none())
    {
        return Ok(ChatCompletion::OpenAi(Box::new(reply)));
    }
    // Only the extended chat shape can carry provider fields alongside the normalized refusal.
    let mut extended: AiohttpChatResponse = serde_json::from_value(serde_json::to_value(&reply)?)?;
    extended.usage = reply.usage;
    extended.service_tier = reply.service_tier;
    for (choice, extra) in extended.choices.iter_mut().zip(extras.choices) {
        let fields = choice.message.extra.get_mut("provider_specific_fields");
        let original = extra.message.provider_specific_fields;
        if let (Some(JsonValue::Object(normalized)), Some(mut given)) = (fields, original) {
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
    let request = &chat.request;
    let absent = !request.stream
        && request
            .passthrough
            .contains_key(TEXT_COMPLETION_STREAM_ABSENT);
    let mut fields = chat_fields(request, &chat.model, catalog, deployment)?;
    system_first::instructions_first(&mut fields, deployment)?;
    fields.shift_remove(TEXT_COMPLETION_STREAM_ABSENT);
    stream_fields(&mut fields, request, deployment, absent);
    let body = encode(fields)?;
    let http = PreparedHttp {
        method: Method::POST,
        url: deployment.endpoint.clone(),
        headers: openai_headers(deployment, Some(request))?,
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
        client_model: request.model.clone(),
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

fn embedding_request(
    embedding: &EmbeddingOperation,
    deployment: &Deployment,
) -> Result<PreparedRequest, OperationError> {
    let mut object = request_fields(&embedding.request, "embeddings")?;
    object.insert(
        String::from("model"),
        JsonValue::Text(embedding.model.clone()),
    );
    object.shift_remove("mock_response");
    object.shift_remove("mock_tool_calls");
    let bytes = encode(object)?;
    let authorization = deployment
        .credential()
        .ok_or(OperationError::MissingApiKey)?;
    let mut headers = HeaderMap::new();
    headers.insert(
        AUTHORIZATION,
        authorization_value(authorization.expose_secret())?,
    );
    headers.insert(ACCEPT, HeaderValue::from_static("application/json"));
    headers.insert(CONTENT_TYPE, HeaderValue::from_static("application/json"));
    let http = PreparedHttp {
        method: Method::POST,
        url: deployment.endpoint_for("embeddings"),
        headers,
        body: bytes,
        deadline: deployment.timeout,
        body_limit: Some(EMBEDDING_BODY_LIMIT),
    };
    Ok(PreparedRequest::Embedding(Box::new(PreparedChat {
        http,
        retry: TransformRetry::DISABLED,
        client_model: embedding.request.model.clone(),
    })))
}

mod recovery;
