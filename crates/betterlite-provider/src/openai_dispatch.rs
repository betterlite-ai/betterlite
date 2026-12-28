use betterlite_http::proxy::{ProxiedClient, StreamResponse};
use betterlite_models::cost_breakdown::CostBreakdown;
use betterlite_openai::chat::response::{ChatResponse, ChatUsage};
use betterlite_openai::credentials::stream_options::apply_stream_options;
use betterlite_openai::text_completion_transport::stream::CompletionStream;
use betterlite_openai::{embedding::EmbeddingResponse, openai_base_config::CatalogCapabilities};
use betterlite_prompts::media::inline::RemoteMediaFetcher;
use betterlite_streaming::stream_chunk_shaping::records::StreamOptions;
use betterlite_streaming::stream_usage_assembly::UsageTokenCounter as Counter;
use betterlite_streaming::streamed_response_assembly::records::Chunk;
use betterlite_tokenizer::count::request::{Message, MessageContent, Part};
use betterlite_tokenizer::image::tokens::Mode;
use http::header::{ACCEPT, AUTHORIZATION, CONTENT_LENGTH, CONTENT_TYPE};
use http::{HeaderMap, HeaderValue, Method};
use indexmap::IndexMap;
use rust_decimal::Decimal;
use secrecy::ExposeSecret as _;
use serde::{Deserialize, Serialize};
use serde_with::{As, FromInto};

use crate::aiohttp_openai_dispatch::AiohttpChatResponse;
use crate::bedrock_dispatch::frames::projection::{ReportedUsage, consolidate};
use crate::operation::{
    ChatCompletion, ChatOperation, EmbeddingOperation, OperationError, OperationRequest,
    OperationResult, RequestKind, success,
};
use crate::prepared::PreparedRequest::{Chat, Stream};
use crate::prepared::Upstream::{Anthropic, Buffered, Streaming};
use crate::prepared::body::convert;
use crate::prepared::body::headers::openai_headers;
use crate::prepared::body::{authorization_value, chat_fields, encode, parse, request_fields};
use crate::prepared::deployment::Deployment;
use crate::prepared::{PreparedChat, PreparedHttp, PreparedKind, PreparedRequest, Upstream};
use crate::provider::Adapter;
use crate::regional_host_dispatch::gateway::prepare::TEXT_COMPLETION_STREAM_ABSENT as SENTINEL;
use crate::stream_frames::image_tokens;
use crate::transform_retry::{TransformRetry, send_with_retry};
use betterlite_models::controls::json_value::JsonValue;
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
            RequestKind::Chat(chat) => chat_request(chat, deployment, catalog, Chat),
            RequestKind::Stream(chat) => chat_request(chat, deployment, catalog, Stream),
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
        let sent = send_with_retry(client, prepared, deployment, self).await?;
        let (chat, response) = match (prepared.kind(), sent) {
            (PreparedKind::Stream(chat), Streaming(response)) => (chat, response),
            (_, Streaming(_)) => return Err(unsupported()),
            (_, other @ (Buffered(_) | Anthropic(_))) => return Ok(other),
        };
        let (mut head, lease, body) = response.into_parts();
        head.headers_mut().remove(CONTENT_LENGTH);
        let frames = consolidate(body, &chat.http.body, deployment.stream_context());
        Ok(Streaming(StreamResponse::from_stream(head, lease, frames)))
    }
    fn decode(
        &self,
        prepared: &PreparedRequest,
        upstream: Upstream,
    ) -> Result<OperationResult, OperationError> {
        match (prepared.kind(), upstream) {
            (PreparedKind::Chat(chat) | PreparedKind::Stream(chat), Buffered(response)) => {
                if let Some(limit) = recovery::output_limit(chat, &response)? {
                    return Ok(limit);
                }
                let checked = success(response)?;
                if matches!(prepared.kind(), PreparedKind::Stream(_)) {
                    return Err(unsupported());
                }
                let reply = completion(&checked.body, chat.client_model.as_deref());
                let operation = "chat";
                let result = reply.map(OperationResult::Chat);
                result.map_err(|source| OperationError::Decode { operation, source })
            }
            (PreparedKind::Stream(_), Streaming(response)) => {
                Ok(OperationResult::Stream(Box::new(response)))
            }
            (PreparedKind::Embedding(embedding), Buffered(response)) => {
                let mut decoded: EmbeddingResponse = parse(response, "embedding")?;
                decoded.model = embedding.client_model.clone().unwrap_or(decoded.model);
                Ok(OperationResult::Embedding(Box::new(decoded)))
            }
            (PreparedKind::Other, Buffered(_)) | (_, Anthropic(_) | Streaming(_)) => {
                Err(unsupported())
            }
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
#[derive(Debug, Deserialize, Serialize)]
#[serde(untagged)]
pub(crate) enum ReportedCost {
    Text(#[serde(deserialize_with = "As::<FromInto<String>>::deserialize")] QuotedCost),
    Number(#[serde(with = "rust_decimal::serde::arbitrary_precision")] Decimal),
    Breakdown(Box<CostBreakdown>),
}
#[serde_with::skip_serializing_none]
#[derive(Default, Deserialize, Serialize)]
#[serde(default)]
pub struct Options {
    pub(crate) model: String,
    pub(crate) stream_options: Option<StreamOptions>,
    pub(crate) service_tier: Option<String>,
    #[serde(skip_serializing)]
    pub(crate) messages: Option<Vec<Message>>,
    pub(crate) web_search_options: Option<Search>,
    pub(crate) tools: Option<Vec<Search>>,
}
#[serde_with::skip_serializing_none]
#[derive(Deserialize, Serialize)]
pub(crate) struct Search {
    r#type: Option<String>,
    search_context_size: Option<String>,
}
#[derive(Default, Deserialize)]
#[serde(default)]
pub(crate) struct Image {
    pub(crate) url: String,
    pub(crate) detail: Mode,
}
impl Options {
    pub async fn prompt<F>(&mut self, count: &dyn Counter, src: Option<&F>, rows: &[Chunk]) -> i64
    where
        F: RemoteMediaFetcher,
    {
        if rows.iter().any(|chunk| chunk.usage.is_some()) {
            return 0;
        }
        let mut images = Vec::new();
        for message in self.messages.iter_mut().flatten() {
            let Some(MessageContent::Parts(parts)) = &mut message.content else {
                continue;
            };
            parts.retain(|part| match part {
                Part::Block(block) if block.kind == "image_url" => {
                    images.push(convert(block.fields.get("image_url")).unwrap_or_default());
                    false
                }
                Part::Text(_) | Part::Block(_) => true,
            });
        }
        let messages = self.messages.as_deref();
        let Ok(text @ 1..) = count.count_messages(&self.model, messages).await else {
            return 0;
        };
        let additional = image_tokens(images, src).await;
        additional.map_or(0, |tokens| text.saturating_add(tokens))
    }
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
    wrap: fn(Box<PreparedChat>) -> PreparedRequest,
) -> Result<PreparedRequest, OperationError> {
    let request = &chat.request;
    let mut fields = chat_fields(request, &chat.model, catalog, deployment)?;
    system_first::instructions_first(&mut fields, deployment)?;
    fields.shift_remove(SENTINEL);
    let regional = deployment.regional.as_ref();
    let experimental = regional.is_some_and(|runtime| runtime.hosted.experimental_handler);
    if experimental && (request.stream || !request.passthrough.contains_key(SENTINEL)) {
        fields.insert(String::from("stream"), JsonValue::Bool(request.stream));
    }
    if !experimental && request.stream {
        apply_stream_options(&mut fields, &deployment.api_base);
    }
    let http = PreparedHttp {
        method: Method::POST,
        url: deployment.endpoint.clone(),
        headers: openai_headers(deployment, Some(request))?,
        body: encode(fields)?,
        deadline: deployment.timeout,
        body_limit: None,
    };
    // LiteLLM's for _ in range(2) resend loop runs only when litellm.drop_params is on
    Ok(wrap(Box::new(PreparedChat {
        http,
        retry: TransformRetry::bounded(if deployment.global_drop_params { 2 } else { 1 })?,
        client_model: request.model.clone(),
    })))
}
fn embedding_request(
    embedding: &EmbeddingOperation,
    deployment: &Deployment,
) -> Result<PreparedRequest, OperationError> {
    let mut object = request_fields(&embedding.request, "embeddings")?;
    object.insert("model".to_owned(), JsonValue::Text(embedding.model.clone()));
    object.shift_remove("mock_response");
    object.shift_remove("mock_tool_calls");
    let bytes = encode(object)?;
    let authorization = deployment
        .credential()
        .ok_or(OperationError::MissingApiKey)?;
    let mut headers = HeaderMap::new();
    let bearer = authorization_value(authorization.expose_secret())?;
    headers.insert(AUTHORIZATION, bearer);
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
