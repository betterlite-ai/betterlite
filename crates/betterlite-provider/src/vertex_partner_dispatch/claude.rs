use std::convert::Infallible;
use std::future::{Future, ready};

use betterlite_anthropic::anthropic_http_stream::error::StreamFailure;
use betterlite_anthropic::chat_call::config::{ChatConfig, TransformRequest, TransformResponse};
use betterlite_anthropic::chat_call::{
    CallStyle, ChatCall, ChatClients, ChatDeps, ChatOutcome, chat_call,
};
use betterlite_anthropic::credentials::AnthropicSettings;
use betterlite_anthropic::headers::AnthropicHeaders;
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
use super::{HandlerCall, VertexPartnerResult};

mod request;

pub(super) async fn execute(
    client: &ProxiedClient,
    call: &HandlerCall,
) -> Result<VertexPartnerResult, VertexAiError> {
    let mut logging = PartnerLogging::new(&call.model)?;
    let env = logging.environment()?;
    let prepared = request::prepare(call).await?;
    let optional_params = index_options(&call.optional_params)?;
    let config = VertexClaudeConfig {
        model: &call.model,
        body: prepared.body,
        headers: prepared.headers,
    };
    let litellm_params = IndexMap::new();
    let settings = AnthropicSettings::default();
    let chat = ChatCall {
        model: &call.model,
        custom_llm_provider: "vertex_ai",
        messages: serde_json::to_value(&call.messages)
            .and_then(serde_json::from_value)
            .map_err(super::http::internal_error)?,
        optional_params,
        litellm_params,
        caller_headers: call.headers.clone().into_iter().collect(),
        api_base: &call.url,
        api_key: Some(&call.access_token),
        settings: &settings,
        timeout: call.timeout.unwrap_or(client.limits.read_timeout),
        style: CallStyle::Async,
        effort_used: false,
        now: betterlite_openai::compatible_wire::system_clock(),
        disable_add_prefix_to_prompt: false,
        model_response: ResponseEnvelope::new(format!("chatcmpl-{}", Uuid::new_v4())),
    };
    let stream_logger = NoStreamLog;
    let counter = NoReasoningTokens;
    let ids = betterlite_anthropic::stream_state::state::UuidV4;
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
    match outcome {
        ChatOutcome::Reply(response) => {
            let response: ChatResponse = serde_json::from_value(
                serde_json::to_value(response.as_ref()).map_err(super::http::internal_error)?,
            )
            .map_err(super::http::internal_error)?;
            Ok(VertexPartnerResult::Chat(Box::new(response)))
        }
        ChatOutcome::Stream(stream) => Ok(VertexPartnerResult::Stream(BridgeStream::Wire(
            Box::new(AnthropicStream(*stream)),
        ))),
        ChatOutcome::Embedding => Err(super::http::internal_error(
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
    ) -> Result<IndexMap<String, Json>, betterlite_anthropic::chat_call::config::ConfigError> {
        Ok(self.body.clone())
    }

    fn async_transform_request(
        &self,
        request: &TransformRequest<'_>,
    ) -> impl Future<
        Output = Result<
            IndexMap<String, Json>,
            betterlite_anthropic::chat_call::config::ConfigError,
        >,
    > + Send {
        ready(self.transform_request(request))
    }

    fn transform_outcome(
        &self,
        _request: &TransformRequest<'_>,
    ) -> Result<
        betterlite_anthropic::chat_call::config::TransformOutcome,
        betterlite_anthropic::chat_call::config::ConfigError,
    > {
        Ok(betterlite_anthropic::chat_call::config::TransformOutcome {
            body: self.body.clone(),
            headers: self.headers.clone(),
        })
    }

    fn filter_request_betas(
        &self,
        _provider: &str,
        _headers: &mut IndexMap<String, String>,
        _body: &mut IndexMap<String, Json>,
    ) -> Result<(), betterlite_anthropic::chat_call::config::ConfigError> {
        Ok(())
    }

    fn transform_response<Counter>(
        &self,
        response: TransformResponse<'_, '_, '_>,
        logging: betterlite_logging::logging_pre_post::context::LogContext<'_, '_>,
        counter: &Counter,
    ) -> Result<(), ResponseError<Counter::Failure>>
    where
        Counter: ReasoningTokenCounter,
    {
        betterlite_vertex::vertex_claude_chat::response::transform_response(
            betterlite_vertex::vertex_claude_chat::response::TransformCall {
                model: self.model,
                envelope: response.envelope,
                raw: response.raw,
                request: response.request,
                state: logging.state,
                env: logging.env,
                counter,
            },
        )
    }
}

struct NoStreamLog;

impl betterlite_anthropic::anthropic_http_stream::call::StreamLogger for NoStreamLog {
    fn post_call(
        &self,
        _call: betterlite_anthropic::anthropic_http_stream::call::StreamPostCall<'_>,
    ) {
    }
}

struct NoReasoningTokens;

impl ReasoningTokenCounter for NoReasoningTokens {
    type Failure = Infallible;

    fn count_reasoning_tokens(&self, _text: &str) -> Result<usize, Self::Failure> {
        Ok(0)
    }
}

struct AnthropicStream(
    betterlite_anthropic::anthropic_http_stream::completion::WrappedStream<
        StreamFailure,
        NoReasoningTokens,
    >,
);

#[async_trait::async_trait]
impl betterlite_core::api::chat_response_stream::source::AsyncChunkStream for AnthropicStream {
    async fn next_chunk(&mut self) -> Result<Option<Json>, BridgeFailure> {
        use futures_util::StreamExt as _;

        match self.0.completion_stream.next().await {
            None => Ok(None),
            Some(Ok(betterlite_anthropic::stream_decode::DecodedChunk::Event(chunk))) => {
                serde_json::to_value(chunk.as_ref())
                    .and_then(serde_json::from_value)
                    .map(Some)
                    .map_err(|error| BridgeFailure::Unclassified {
                        text: error.to_string(),
                    })
            }
            Some(Ok(betterlite_anthropic::stream_decode::DecodedChunk::Generic(chunk))) => {
                serde_json::to_value(chunk.as_ref())
                    .and_then(serde_json::from_value)
                    .map(Some)
                    .map_err(|error| BridgeFailure::Unclassified {
                        text: error.to_string(),
                    })
            }
            Some(Err(error)) => Err(BridgeFailure::Unclassified {
                text: error.to_string(),
            }),
        }
    }
}

fn index_options(
    options: &betterlite_openai::openai_base_config::Object,
) -> Result<IndexMap<String, Json>, VertexAiError> {
    serde_json::from_value(serde_json::Value::Object(options.clone()))
        .map_err(super::http::internal_error)
}
