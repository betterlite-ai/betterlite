use crate::bedrock_dispatch::{
    Frames,
    gateway::stream_failure::{self, stream_error},
};
use betterlite_anthropic::stream_decode::error::DecodeError;
use betterlite_anthropic::stream_events::error::StreamEventError;
use betterlite_bedrock::{
    agentcore_stream::AgentCoreStreamError, bedrock_http_stream::stream::StreamFailure,
};
use betterlite_bedrock::{
    event_frames::error::EventFrameError, invoke_events::error::InvokeStreamError,
};
use betterlite_error::envelope::{ErrorObject, ErrorResponse, WireField};
use betterlite_error::error::TaxonomyError;
use betterlite_error::proxy_exception::openai_error_type_for;
use betterlite_http::{
    error::HttpError,
    proxy::{limits::ReadError, transport_error::TransportError},
};
use betterlite_openai::chat_choices::stream::StreamError;
use betterlite_openai::stream::SseError;
use betterlite_tokenizer::engine::error::EngineError;
use futures_util::{StreamExt as _, stream::BoxStream};
use std::io;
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

// LiteLLM finalizes a stream whose finish reason arrived before the connection dropped; a timeout still fails.
pub(super) const fn disconnect(error: &Failure) -> bool {
    let source = match error {
        Failure::Input(InputError::Read(source))
        | Failure::Event(StreamFailure::Read(source))
        | Failure::Agent(AgentCoreStreamError::Body(source))
        | Failure::Claude(DecodeError::Other {
            source: InputError::Read(source),
        }) => source,
        Failure::Input(InputError::Sse(_))
        | Failure::Event(_)
        | Failure::Agent(_)
        | Failure::Claude(_)
        | Failure::Chunk(_)
        | Failure::Decode(_)
        | Failure::Encode(_) => return false,
    };
    matches!(source, HttpError::Request(_))
}

pub(super) fn relay(
    frames: BoxStream<'static, Result<Vec<u8>, Failure>>,
    model: String,
    provider: &'static str,
) -> Frames {
    frames.map(move |result| match result {
        Ok(bytes) => Ok(bytes),
        Err(Failure::Input(InputError::Read(source))
            | Failure::Event(StreamFailure::Read(source))
            | Failure::Agent(AgentCoreStreamError::Body(source))
            | Failure::Claude(DecodeError::Other { source: InputError::Read(source) })) => Err(Box::new(read_failure(source, provider, &model))),
        Err(error) => {
            let failure = classify(&error, &model, provider);
            tracing::warn!(status = failure.status, kind = ?discriminant(&error), "Bedrock stream failed");
            Err(Box::new(failure))
        }
    }).boxed()
}

fn read_failure(error: HttpError, name: &str, requested: &str) -> stream_failure::StreamFailure {
    let transport = match error {
        HttpError::Request(source) => TransportError::reading(ReadError::Failed(source)),
        other @ (HttpError::TooLarge { .. }
        | HttpError::Timeout
        | HttpError::Client(_)
        | HttpError::Required { .. }
        | HttpError::DotSegment { .. }
        | HttpError::InvalidProxyUrl { .. }
        | HttpError::UnsupportedProxyScheme { .. }) => TransportError::Rejected(other),
    };
    let provider = name.to_owned();
    let model = Some(requested.to_owned());
    let timeout = matches!(
        transport,
        TransportError::Deadline(_) | TransportError::Rejected(HttpError::Timeout)
    );
    let issue = if timeout {
        TaxonomyError::Timeout {
            provider,
            model,
            cause: io::Error::other(transport),
        }
    } else {
        TaxonomyError::Transport {
            provider,
            model,
            cause: io::Error::other(transport),
        }
    };
    let metadata = issue.classify().metadata();
    let status = metadata.status_code;
    let object = ErrorObject {
        message: issue.to_string(),
        error_type: metadata.error_type,
        param: metadata.param,
        code: WireField::Text(status.to_string()),
    };
    let body = ErrorResponse { error: object };
    stream_failure::StreamFailure { status, body }
}

fn classify(error: &Failure, model: &str, provider: &str) -> stream_failure::StreamFailure {
    match error {
        Failure::Chunk(StreamError::Provider { status, message })
        | Failure::Event(StreamFailure::Decode(InvokeStreamError::OpenAi(
            StreamError::Provider { status, message },
        ))) => stream_error(provider, model, *status, message),
        Failure::Agent(AgentCoreStreamError::Provider { status, cause }) => {
            stream_error(provider, model, *status, &cause.cause.error.message)
        }
        Failure::Event(StreamFailure::Decode(InvokeStreamError::Frame(
            EventFrameError::Bedrock {
                status,
                error: service,
            },
        ))) => stream_error(provider, model, *status, &service.error.message),
        Failure::Event(StreamFailure::Decode(InvokeStreamError::Anthropic(
            StreamEventError::Anthropic(native),
        )))
        | Failure::Claude(DecodeError::Event(StreamEventError::Anthropic(native))) => {
            stream_error(provider, model, native.status_code, &native.message)
        }
        Failure::Input(_)
        | Failure::Chunk(_)
        | Failure::Claude(_)
        | Failure::Agent(_)
        | Failure::Event(_)
        | Failure::Decode(_)
        | Failure::Encode(_) => internal(error),
    }
}

fn internal(error: &Failure) -> stream_failure::StreamFailure {
    let message = if matches!(error, Failure::Decode(_)) {
        "invalid stream JSON"
    } else {
        "Bedrock stream failed"
    };
    let body = ErrorResponse {
        error: ErrorObject {
            message: message.to_owned(),
            error_type: WireField::Text(openai_error_type_for(500).to_owned()),
            param: WireField::Null,
            code: WireField::Text("500".to_owned()),
        },
    };
    stream_failure::StreamFailure { status: 500, body }
}
