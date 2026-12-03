use async_trait::async_trait;
use betterlite_core::api::messages_stream_split::errors::StreamFailure;
use betterlite_core::api::messages_stream_split::{AsyncChunkSource, ChunkSource};
use betterlite_http::error::HttpError;
use betterlite_openai::chat::ChatRequest;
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
use uuid::Uuid;

const DEFAULT_PROVIDER: &str = "openai";
const REPEATED_CHUNK_LIMIT: usize = 100;

pub(crate) struct GatewayChunkSource {
    chunks: ProviderStream<StreamFailure>,
    ended: bool,
}
impl GatewayChunkSource {
    pub(super) fn new(
        fields: &Object,
        request: &ChatRequest,
        body: BoxStream<'static, Result<Vec<u8>, HttpError>>,
    ) -> Self {
        let provider = text_field(fields, "custom_llm_provider").unwrap_or(DEFAULT_PROVIDER);
        let stream_options = request
            .stream_options
            .as_ref()
            .map(|options| WrapperStreamOptions {
                include_usage: options.include_usage.unwrap_or(false),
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
        Self {
            chunks,
            ended: false,
        }
    }
}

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
        if self.ended {
            return Ok(None);
        }
        let Some(item) = self.chunks.next().await else {
            self.ended = true;
            return Ok(None);
        };
        item.map(Some)
    }
}

impl ChunkSource for GatewayChunkSource {
    fn next_chunk(&mut self) -> Result<Option<StreamChunk>, StreamFailure> {
        Err(StreamFailure::Unclassified {
            text: "the chat bridge stream is only read asynchronously".to_owned(),
        })
    }
}

fn text_field<'fields>(fields: &'fields Object, name: &str) -> Option<&'fields str> {
    match fields.get(name) {
        Some(Json::Text(text)) => Some(text.as_str()),
        Some(Json::Null | Json::Bool(_) | Json::Number(_) | Json::List(_) | Json::Object(_))
        | None => None,
    }
}
