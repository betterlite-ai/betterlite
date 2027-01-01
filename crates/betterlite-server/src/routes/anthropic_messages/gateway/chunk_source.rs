use std::sync::{Arc, Mutex, PoisonError};
use std::time::SystemTime;

use super::bridge::logging::ChatLog;
use crate::app::inference::chat_stream::end_of_stream::{StreamEnd, fail_stream, finish_stream};
use crate::app::inference::chat_stream::logging::{ChatRequestLogging, LoggedRequest};
use crate::app::inference::chat_stream::snapshot::ChunkLog;
use crate::sse_data_generator::types::{
    CollectedStream, FailureKind, FailureParam, FailureType, StreamFailure as LoggedFailure,
};
use async_trait::async_trait;
use betterlite_core::api::chat_response_stream::chunk::fold_hidden_params;
use betterlite_core::api::messages_stream_split::errors::StreamFailure;
use betterlite_core::api::messages_stream_split::{AsyncChunkSource, ChunkSource};
use betterlite_http::error::StreamReadError;
use betterlite_models::decisions::Json as Decision;
use betterlite_models::model_registration::JsonObject as Fields;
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
    end: Option<StreamEnd>,
    ended: bool,
}
impl GatewayChunkSource {
    pub(super) fn new(
        fields: &Object,
        request: &ChatRequest,
        body: BoxStream<'static, Result<Vec<u8>, StreamReadError>>,
        logging: Option<&ChatLog>,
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
            end: logging.and_then(|log| stream_end(log, fields, request)),
            ended: false,
        }
    }
}

fn stream_end(log: &ChatLog, fields: &Object, request: &ChatRequest) -> Option<StreamEnd> {
    let exit = log.exit.as_ref()?;
    let messages = if let Some(Json::List(items)) = fields.get("messages") {
        Some(items.iter().map(Decision::from).collect())
    } else {
        None
    };
    let logged = LoggedRequest {
        state: Arc::clone(&log.state),
        parking: None,
        success: Arc::clone(&exit.handler),
    };
    let tracker = exit.tracker.clone();
    Some(StreamEnd {
        logging: Arc::new(ChatRequestLogging {
            logged: Some(logged),
            tracker: tracker.clone(),
            now: SystemTime::now,
        }),
        log: ChunkLog {
            stream: Arc::new(Mutex::new(CollectedStream {
                chunks: Vec::new(),
                messages,
                model: request.model.clone(),
            })),
        },
        request_data: Fields::new(),
        tracker,
        cache: None,
        failure: log.failure.clone(),
    })
}

fn record(log: &ChunkLog, chunk: &StreamChunk) {
    let encoded = serde_json::to_value(chunk).and_then(serde_json::from_value::<Fields>);
    match encoded {
        Ok(fields) => {
            log.stream
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .chunks
                .push(fold_hidden_params(fields));
        }
        Err(error) => tracing::warn!(%error, "the chat chunk could not be logged"),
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

// the exception CustomStreamWrapper raised, as the failure handlers read it
fn logged_failure(error: &StreamFailure) -> LoggedFailure {
    let (message, status_code) = match error {
        StreamFailure::Reported {
            status_code,
            message,
        } => (message.clone(), Some(*status_code)),
        StreamFailure::Unclassified { text } => (text.clone(), None),
    };
    LoggedFailure {
        message,
        error_type: FailureType::Missing,
        param: FailureParam::Missing,
        status_code,
        code: None,
        body: None,
        kind: FailureKind::Other,
    }
}

#[async_trait]
impl AsyncChunkSource for GatewayChunkSource {
    async fn next_chunk(&mut self) -> Result<Option<StreamChunk>, StreamFailure> {
        if self.ended {
            return Ok(None);
        }
        match self.chunks.next().await {
            Some(Ok(chunk)) => {
                if let Some(end) = &self.end {
                    record(&end.log, &chunk);
                }
                Ok(Some(chunk))
            }
            Some(Err(error)) => {
                self.ended = true;
                if let Some(end) = &self.end {
                    Box::pin(fail_stream(end, &logged_failure(&error))).await;
                }
                Err(error)
            }
            None => {
                self.ended = true;
                if let Some(end) = &self.end {
                    finish_stream(end).await;
                }
                Ok(None)
            }
        }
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
