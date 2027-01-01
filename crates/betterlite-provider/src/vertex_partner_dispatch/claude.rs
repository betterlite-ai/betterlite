use super::http::{convert, internal_error};
use betterlite_anthropic::anthropic_http_stream::call::StreamLogger;
use betterlite_anthropic::anthropic_http_stream::call::StreamPostCall;
use betterlite_anthropic::anthropic_http_stream::completion::WrappedStream;
use betterlite_anthropic::chat_call::config::TransformOutcome;
use betterlite_anthropic::chat_call::error::ConfigError;
use betterlite_anthropic::stream_decode::DecodedChunk;
use betterlite_anthropic::stream_state::state::UuidV4;
use betterlite_anthropic::tool_names::REVERSE_MAP_KEY;
use betterlite_core::api::chat_response_stream::source::AsyncChunkStream;
use betterlite_logging::logging_pre_post::context::LogContext;
use betterlite_openai::compatible_wire::system_clock;
use betterlite_tokenizer::engine::assets::bundled;
use betterlite_tokenizer::engine::error::EngineError;
use betterlite_tokenizer::engine::tiktoken::{Encoding, TiktokenEngine};
use betterlite_vertex::vertex_claude_chat::response::TransformCall;
use betterlite_vertex::vertex_claude_chat::response::transform_response as vertex_response;
use std::future::{Future, ready};

use betterlite_anthropic::anthropic_http_stream::error::StreamFailure;
use betterlite_anthropic::chat_call::config::{ChatConfig, TransformRequest, TransformResponse};
use betterlite_anthropic::chat_call::{
    CallStyle, ChatCall, ChatClients, ChatDeps, ChatOutcome, chat_call,
};
use betterlite_anthropic::credentials::AnthropicSettings;
use betterlite_anthropic::headers::AnthropicHeaders;
use betterlite_anthropic::request::PreparedRequest;
use betterlite_anthropic::response::error::ResponseError;
use betterlite_anthropic::response::wire::ResponseEnvelope;
use betterlite_anthropic::usage::ReasoningTokenCounter;
use betterlite_core::api::messages_stream_split::errors::StreamFailure as BridgeFailure;
use betterlite_core::api::response_chat_dispatch::port::BridgeStream;
use betterlite_http::proxy::ProxiedClient;
use betterlite_models::decisions::Json;
use betterlite_openai::chat::response::ChatResponse;
use betterlite_vertex::model_policy::error::VertexAiError;
use indexmap::IndexMap;
use uuid::Uuid;

use super::logging::PartnerLogging;
use super::{HandlerCall, ProductionHandlers, VertexPartnerResult};

pub(crate) mod request;
mod tests;

pub(super) async fn execute(
    client: &ProxiedClient,
    call: &HandlerCall,
    handlers: &ProductionHandlers,
) -> Result<VertexPartnerResult, VertexAiError> {
    let mut logging = PartnerLogging::new(&call.model)?;
    let env = logging.resources.environment();
    let prepared = request::prepare(client, call, handlers).await?;
    let settings = AnthropicSettings::default();
    let chat = chat_request(call, &settings, client, &prepared)?;
    let config = VertexClaudeConfig {
        model: &call.model,
        body: prepared.body,
        headers: prepared.headers,
    };
    let stream_logger = NoStreamLog;
    let counter = reasoning_counter()?;
    let ids = UuidV4;
    let outcome = chat_call(
        chat,
        ChatDeps {
            config: &config,
            clients: ChatClients {
                supplied: None,
                pooled: client,
            },
            state: &mut logging.state,
            env: &env,
            stream_logger: &stream_logger,
            counter,
            ids: &ids,
            max_event_bytes: client.limits.body_bytes,
            max_error_body_bytes: client.limits.body_bytes,
        },
    )
    .await
    .map_err(|error| VertexAiError {
        status_code: error.status_code().unwrap_or(500),
        message: error.to_string(),
        headers: None,
    })?;
    finish(outcome)
}

fn finish(
    outcome: ChatOutcome<StreamFailure, ReasoningTokens>,
) -> Result<VertexPartnerResult, VertexAiError> {
    match outcome {
        ChatOutcome::Reply(response) => {
            let mut converted: ChatResponse = serde_json::from_value(
                serde_json::to_value(response.as_ref()).map_err(internal_error)?,
            )
            .map_err(internal_error)?;
            if let Some(details) = converted.usage.completion_tokens_details.as_mut() {
                details.retain(|name, _| name == "reasoning_tokens" || name == "text_tokens");
            }
            if let Some(details) = converted.usage.prompt_tokens_details.as_mut() {
                details.retain(|name, _| {
                    name != "audio_tokens" && name != "image_tokens" && name != "video_tokens"
                });
            }
            Ok(VertexPartnerResult::Chat(Box::new(converted)))
        }
        ChatOutcome::Stream(stream) => Ok(VertexPartnerResult::Stream(BridgeStream::Wire(
            Box::new(AnthropicStream(*stream)),
        ))),
        ChatOutcome::Embedding => Err(internal_error(
            "Vertex Claude returned an embedding outcome",
        )),
    }
}

struct VertexClaudeConfig<'call> {
    model: &'call str,
    body: IndexMap<String, Json>,
    headers: AnthropicHeaders,
}

impl ChatConfig for VertexClaudeConfig<'_> {
    fn transform_request(
        &self,
        _request: &TransformRequest<'_>,
    ) -> Result<IndexMap<String, Json>, ConfigError> {
        Ok(self.body.clone())
    }

    fn async_transform_request(
        &self,
        request: &TransformRequest<'_>,
    ) -> impl Future<Output = Result<IndexMap<String, Json>, ConfigError>> + Send {
        ready(self.transform_request(request))
    }

    fn transform_outcome(
        &self,
        _request: &TransformRequest<'_>,
    ) -> Result<TransformOutcome, ConfigError> {
        Ok(TransformOutcome {
            body: self.body.clone(),
            headers: self.headers.clone(),
        })
    }

    fn async_transform_outcome(
        &self,
        request: &TransformRequest<'_>,
    ) -> impl Future<Output = Result<TransformOutcome, ConfigError>> + Send {
        ready(self.transform_outcome(request))
    }

    fn filter_request_betas(
        &self,
        _provider: &str,
        _headers: &mut IndexMap<String, String>,
        _body: &mut IndexMap<String, Json>,
    ) -> Result<(), ConfigError> {
        Ok(())
    }

    fn transform_response<Counter>(
        &self,
        response: TransformResponse<'_, '_, '_>,
        logging: LogContext<'_, '_>,
        counter: &Counter,
    ) -> Result<(), ResponseError<Counter::Failure>>
    where
        Counter: ReasoningTokenCounter,
    {
        vertex_response(TransformCall {
            model: self.model,
            envelope: response.envelope,
            raw: response.raw,
            request: response.request,
            state: logging.state,
            env: logging.env,
            counter,
        })
    }
}

struct NoStreamLog;

impl StreamLogger for NoStreamLog {
    fn post_call(&self, _call: StreamPostCall<'_>) {}
}

pub(super) struct ReasoningTokens(TiktokenEngine);

impl ReasoningTokenCounter for ReasoningTokens {
    type Failure = EngineError;

    fn count_reasoning_tokens(&self, text: &str) -> Result<usize, Self::Failure> {
        self.0.encode(text).map(|tokens| tokens.len())
    }
}

struct AnthropicStream(WrappedStream<StreamFailure, ReasoningTokens>);

#[async_trait::async_trait]
impl AsyncChunkStream for AnthropicStream {
    async fn next_chunk(&mut self) -> Result<Option<Json>, BridgeFailure> {
        use futures_util::StreamExt as _;

        match self.0.completion_stream.next().await {
            None => Ok(None),
            Some(Ok(DecodedChunk::Event(chunk))) => serde_json::to_value(chunk.as_ref())
                .and_then(serde_json::from_value)
                .map(Some)
                .map_err(|error| BridgeFailure::Unclassified {
                    text: error.to_string(),
                }),
            Some(Ok(DecodedChunk::Generic(chunk))) => serde_json::to_value(chunk.as_ref())
                .and_then(serde_json::from_value)
                .map(Some)
                .map_err(|error| BridgeFailure::Unclassified {
                    text: error.to_string(),
                }),
            Some(Err(error)) => Err(BridgeFailure::Unclassified {
                text: error.to_string(),
            }),
        }
    }
}

fn chat_request<'call>(
    call: &'call HandlerCall,
    settings: &'call AnthropicSettings,
    client: &ProxiedClient,
    prepared: &PreparedRequest,
) -> Result<ChatCall<'call>, VertexAiError> {
    let mut litellm_params = convert::<_, IndexMap<String, Json>>(&call.litellm_params)?;
    if !prepared.tool_name_reverse.is_empty() {
        litellm_params.insert(
            REVERSE_MAP_KEY.to_owned(),
            convert(&prepared.tool_name_reverse)?,
        );
    }
    Ok(ChatCall {
        model: &call.model,
        custom_llm_provider: "vertex_ai",
        messages: serde_json::to_value(&call.messages)
            .and_then(serde_json::from_value)
            .map_err(internal_error)?,
        optional_params: convert(&call.optional_params)?,
        litellm_params,
        caller_headers: call.headers.clone().into_iter().collect(),
        api_base: &call.url,
        api_key: Some(&call.access_token),
        settings,
        timeout: call.timeout.unwrap_or(client.limits.read_timeout),
        style: CallStyle::Async,
        effort_used: false,
        now: system_clock(),
        disable_add_prefix_to_prompt: false,
        model_response: ResponseEnvelope::new(format!("chatcmpl-{}", Uuid::new_v4())),
    })
}

pub(super) fn reasoning_counter() -> Result<ReasoningTokens, VertexAiError> {
    let encoding = Encoding::Cl100kBase;
    let vocabulary = bundled(encoding)
        .ok_or_else(|| internal_error("the bundled cl100k vocabulary is missing"))?;
    let engine = TiktokenEngine::from_bpe_file(encoding, &vocabulary).map_err(internal_error)?;
    Ok(ReasoningTokens(engine))
}
