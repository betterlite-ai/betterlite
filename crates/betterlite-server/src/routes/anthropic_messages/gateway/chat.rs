use std::sync::Arc;

use async_trait::async_trait;
use betterlite_config::types::Config;
use betterlite_core::api::messages_chat_call::records::CompletionArguments;
use betterlite_core::api::messages_chat_call::seams::ChatCompletion;
use betterlite_core::api::messages_chat_output::records::ResponseRecord;
use betterlite_core::api::messages_stream_split::errors::StreamFailure;
use betterlite_core::api::messages_stream_split::{AsyncChunkSource, ChunkSource};
use betterlite_core::operation::chat::{ChatCall as _, ChatCallInput, ChatFailure};
use betterlite_http::error::HttpError;
use betterlite_openai::chat::deployment::ChatDeployment;
use betterlite_openai::chat::execution::ChatExecutor;
use betterlite_openai::chat::{ChatRequest, RequestError};
use betterlite_openai::text_completion_transport::sdk::{ByteStream, SdkError};
use betterlite_openai::text_completion_transport::stream::{
    ProviderStream, PumpError, StreamSetup, provider_stream,
};
use betterlite_prompts::arguments::json::{Json, Object};
use betterlite_streaming::stream_chunk_shaping::creation::system_instant;
use betterlite_streaming::stream_chunk_shaping::records::{
    JsonObject, StreamChunk, StreamOptions as WrapperStreamOptions,
};
use futures_util::StreamExt as _;
use futures_util::stream::BoxStream;
use thiserror::Error;
use uuid::Uuid;

use crate::routes::chat::streaming::ChatCalls;
use crate::state::anthropic_runtime::Slot;
use crate::state::azure_runtime;
use crate::state::regional_runtime;

// The names litellm.completion consumes itself; none of them may reach a provider or the chat request's rejection list.
const LITELLM_KEYS: [&str; 25] = [
    "timeout",
    "litellm_metadata",
    "is_async",
    "_litellm_messages_presanitized",
    "_skip_mcp_handler",
    "litellm_logging_obj",
    "litellm_router",
    "model_info",
    "proxy_server_request",
    "user_api_key_auth",
    "custom_llm_provider",
    "api_base",
    "api_key",
    "api_version",
    "base_url",
    "caching",
    "context_window_fallback_dict",
    "extra_headers",
    "max_retries",
    "mock_delay",
    "mock_timeout",
    "num_retries",
    "stream_timeout",
    "container",
    "enable_tag_filtering",
];

const DEFAULT_PROVIDER: &str = "openai";
const REPEATED_CHUNK_LIMIT: usize = 100;

// What the bridge's completion port can refuse: the request form, the deployment lookup or the call itself.
#[derive(Debug, Error)]
pub(crate) enum GatewayChatError {
    #[error("the chat request could not be written: {0}")]
    Encode(#[source] serde_json::Error),
    #[error(transparent)]
    Request(#[from] RequestError),
    #[error("no model_list entry serves {model}")]
    NotFound { model: String },
    #[error(transparent)]
    Failure(#[from] ChatFailure),
    #[error("the provider answer is not a chat completion: {0}")]
    Decode(#[source] serde_json::Error),
}

// The server's own chat call, reached directly: litellm.acompletion inside a messages call is not a proxy request.
pub(crate) struct GatewayChatCompletion {
    calls: Arc<ChatCalls>,
}

impl GatewayChatCompletion {
    pub(super) fn new(
        config: &Config,
        executor: Arc<ChatExecutor>,
        anthropic: &Slot,
        azure: &azure_runtime::Slot,
        regional: &regional_runtime::Slot,
    ) -> Result<Self, String> {
        let calls = ChatCalls::new(config, executor, anthropic, azure, regional)
            .map_err(|error| error.to_string())?;
        Ok(Self {
            calls: Arc::new(calls),
        })
    }
}

#[async_trait]
impl ChatCompletion for GatewayChatCompletion {
    type Source = GatewayChunkSource;
    type Error = GatewayChatError;

    async fn complete(
        &self,
        arguments: &CompletionArguments,
    ) -> Result<ResponseRecord, Self::Error> {
        let request = chat_request(&arguments.fields)?;
        let deployment = pick_deployment(&self.calls.executor, &arguments.fields, &request)?;
        let control = self.calls.prepare(&request)?;
        let answer = self
            .calls
            .complete(
                ChatCallInput {
                    deployment,
                    request: &request,
                },
                control,
            )
            .await?;
        serde_json::from_slice(&answer.body).map_err(GatewayChatError::Decode)
    }

    async fn stream(&self, arguments: &CompletionArguments) -> Result<Self::Source, Self::Error> {
        let request = chat_request(&arguments.fields)?;
        let deployment = pick_deployment(&self.calls.executor, &arguments.fields, &request)?;
        let control = self.calls.prepare(&request)?;
        let answer = self
            .calls
            .stream(
                ChatCallInput {
                    deployment,
                    request: &request,
                },
                control,
            )
            .await?;
        Ok(GatewayChunkSource::new(
            &arguments.fields,
            &request,
            answer.body,
        ))
    }
}

// The adapter's completion kwargs, minus the names LiteLLM consumes before any provider sees them.
fn chat_request(fields: &Object) -> Result<ChatRequest, GatewayChatError> {
    let mut kept = fields.clone();
    for key in LITELLM_KEYS {
        kept.shift_remove(key);
    }
    let bytes = serde_json::to_vec(&kept).map_err(GatewayChatError::Encode)?;
    ChatRequest::parse(&bytes).map_err(GatewayChatError::Request)
}

// The router's pick: litellm_metadata.model_info.id first, then the first entry whose litellm model it is.
fn pick_deployment(
    executor: &ChatExecutor,
    fields: &Object,
    request: &ChatRequest,
) -> Result<ChatDeployment, GatewayChatError> {
    if let Some(id) = model_info_id(fields)
        && let Some(deployment) = executor
            .deployments
            .iter()
            .find(|deployment| deployment.model_id == id)
    {
        return Ok(deployment.clone());
    }
    let model = request.model.as_deref().unwrap_or_default();
    executor
        .deployments
        .iter()
        .find(|deployment| deployment.litellm_model == model)
        .cloned()
        .ok_or_else(|| GatewayChatError::NotFound {
            model: model.to_owned(),
        })
}

fn model_info_id(fields: &Object) -> Option<&str> {
    let Some(Json::Object(metadata)) = fields.get("litellm_metadata") else {
        return None;
    };
    let Some(Json::Object(info)) = metadata.get("model_info") else {
        return None;
    };
    match info.get("id") {
        Some(Json::Text(id)) => Some(id.as_str()),
        Some(Json::Null | Json::Bool(_) | Json::Number(_) | Json::List(_) | Json::Object(_))
        | None => None,
    }
}

fn text_field<'fields>(fields: &'fields Object, name: &str) -> Option<&'fields str> {
    match fields.get(name) {
        Some(Json::Text(text)) => Some(text.as_str()),
        Some(Json::Null | Json::Bool(_) | Json::Number(_) | Json::List(_) | Json::Object(_))
        | None => None,
    }
}

// The chat answer's SSE payloads, shaped the way the chat route shapes a provider stream.
pub(crate) struct GatewayChunkSource {
    chunks: ProviderStream<StreamFailure>,
}

impl GatewayChunkSource {
    fn new(
        fields: &Object,
        request: &ChatRequest,
        body: BoxStream<'static, Result<Vec<u8>, HttpError>>,
    ) -> Self {
        let provider = text_field(fields, "custom_llm_provider").unwrap_or(DEFAULT_PROVIDER);
        let stream_options = request
            .stream_options
            .as_ref()
            .map(|options| WrapperStreamOptions {
                include_usage: options.include_usage,
            });
        // the pump reads the OpenAI SDK's error type, so the call's own read failure enters it as its text
        let bytes: ByteStream = Box::pin(body.map(|read| {
            read.map_err(|source| SdkError::Other {
                message: source.to_string(),
            })
        }));
        let chunks = provider_stream(
            provider,
            bytes,
            StreamSetup {
                model: request.model.clone().unwrap_or_default(),
                stream_options,
                merge_reasoning_in_choices: false,
                is_function_call: false,
                base_hidden_params: JsonObject::new(),
                repeated_chunk_limit: REPEATED_CHUNK_LIMIT,
                now: system_instant,
                next_id: Uuid::new_v4,
            },
            chunk_failure,
        );
        Self { chunks }
    }
}

// A provider status keeps its own status and message; every shaping failure is reported as text.
fn chunk_failure(error: PumpError) -> StreamFailure {
    match error {
        PumpError::Sdk(source) => match *source {
            SdkError::Status(status) => StreamFailure::Reported {
                status_code: status.status.unwrap_or(500_u16),
                message: status.message,
            },
            SdkError::Decode(_) | SdkError::Sse(_) | SdkError::Other { .. } => {
                StreamFailure::Unclassified {
                    text: source.to_string(),
                }
            }
        },
        PumpError::Chunk(chunk) => StreamFailure::Unclassified {
            text: chunk.to_string(),
        },
        PumpError::Usage(usage) => StreamFailure::Unclassified {
            text: usage.to_string(),
        },
    }
}

#[async_trait]
impl AsyncChunkSource for GatewayChunkSource {
    async fn next_chunk(&mut self) -> Result<Option<StreamChunk>, StreamFailure> {
        let Some(item) = self.chunks.next().await else {
            return Ok(None);
        };
        item.map(Some)
    }
}

// This route always selects the asynchronous wrapper, so only the async half of the split ever pulls.
impl ChunkSource for GatewayChunkSource {
    fn next_chunk(&mut self) -> Result<Option<StreamChunk>, StreamFailure> {
        Err(StreamFailure::Unclassified {
            text: "the chat bridge stream is only read asynchronously".to_owned(),
        })
    }
}
