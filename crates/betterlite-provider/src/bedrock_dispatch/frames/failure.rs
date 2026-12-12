use betterlite_anthropic::stream_decode::error::DecodeError;
use betterlite_bedrock::{
    agentcore_stream::{AgentCoreStreamError, transport::Chunks},
    bedrock_http_stream::stream::StreamFailure,
};
use betterlite_error::proxy_exception::openai_error_type_for;
use betterlite_http::error::HttpError;
use betterlite_openai::chat_choices::stream::StreamError;
use betterlite_openai::stream::SseError;
use betterlite_tokenizer::engine::error::EngineError;
use futures_util::{StreamExt as _, stream::BoxStream};
use std::mem::discriminant;

#[derive(Debug, thiserror::Error)]
pub(super) enum InputError {
    #[error(transparent)]
    Read(#[from] HttpError),
    #[error(transparent)]
    Sse(#[from] SseError),
}

#[derive(Debug, thiserror::Error)]
pub(super) enum Failure {
    #[error(transparent)]
    Input(#[from] InputError),
    #[error(transparent)]
    Event(#[from] StreamFailure),
    #[error(transparent)]
    Agent(#[from] AgentCoreStreamError),
    #[error(transparent)]
    Claude(#[from] DecodeError<InputError, EngineError>),
    #[error(transparent)]
    Chunk(#[from] StreamError),
    #[error("invalid stream JSON")]
    Decode(#[source] serde_json::Error),
    #[error("failed to encode chat chunk")]
    Encode(#[source] serde_json::Error),
}

// Body reads can abort transport. All other failures end the relay with a sanitized SSE event.
pub(super) fn relay(frames: BoxStream<'static, Result<Vec<u8>, Failure>>) -> Chunks {
    frames
        .map(|result| match result {
            Ok(bytes) => Ok(bytes),
            Err(
                Failure::Input(InputError::Read(error))
                | Failure::Event(StreamFailure::Read(error))
                | Failure::Agent(AgentCoreStreamError::Body(error))
                | Failure::Claude(DecodeError::Other {
                    source: InputError::Read(error),
                }),
            ) => Err(error),
            Err(error) => Ok(failure_event(&error)),
        })
        .boxed()
}

fn failure_event(error: &Failure) -> Vec<u8> {
    let status = match error {
        Failure::Chunk(StreamError::Provider { status, .. })
        | Failure::Agent(AgentCoreStreamError::Provider { status, .. }) => *status,
        Failure::Event(source) => source.status().unwrap_or(500),
        Failure::Input(_)
        | Failure::Chunk(_)
        | Failure::Claude(_)
        | Failure::Agent(_)
        | Failure::Decode(_)
        | Failure::Encode(_) => 500,
    };
    tracing::warn!(status,kind=?discriminant(error),"Bedrock stream failed");
    let message = if matches!(error, Failure::Decode(_)) {
        "invalid stream JSON"
    } else {
        "Bedrock stream failed"
    };
    let kind = openai_error_type_for(status);
    let event =
        serde_json::json!({"error":{"message":message,"type":kind,"param":null,"code":status}});
    format!("data: {event}\n\n").into_bytes()
}
