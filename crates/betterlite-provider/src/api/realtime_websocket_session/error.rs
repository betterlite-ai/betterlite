use std::error::Error as StdError;

use crate::bedrock_interactive_dispatch::realtime_bridge::OperationError;
use betterlite_azure::realtime::error::RealtimeError as AzureRealtimeError;
use betterlite_bedrock::realtime_transport::error::RealtimeTransportError;
use betterlite_core::api::realtime_backend_transport::error::{ClientCloseError, DialError};
use betterlite_core::api::realtime_contracts::error::{RealtimeContractError, WebSocketError};
use betterlite_core::api::realtime_session_state::error::SessionStateError;
use betterlite_core::api::vertex_realtime_factory::VertexRealtimeError;
use betterlite_openai::realtime::error::RealtimeError as OpenAiRealtimeError;
use thiserror::Error;

// Every way a realtime session ends in an error: a plan before any client write, the dial, the relay, the close, or a Bedrock transport
#[derive(Debug, Error)]
pub enum RealtimeSessionError {
    #[error(transparent)]
    OpenAi(#[from] OpenAiRealtimeError),
    #[error(transparent)]
    Azure(#[from] AzureRealtimeError),
    #[error(transparent)]
    Vertex(#[from] VertexRealtimeError),
    #[error(transparent)]
    Dial(#[from] DialError),
    #[error(transparent)]
    Contract(#[from] RealtimeContractError),
    #[error(transparent)]
    Client(#[from] WebSocketError),
    #[error(transparent)]
    Close(#[from] ClientCloseError),
    // LiteLLM's inner except RuntimeError: the socket was already closed, or its close call failed for another reason
    #[error("Unexpected error while closing WebSocket: {close_error}")]
    UnexpectedClose {
        #[source]
        close_error: ClientCloseError,
    },
    #[error(transparent)]
    State(#[from] SessionStateError),
    // The composed pieces B2457, B1009, B1008 and B666 own stay typed where they are; the config, callback and runtime errors are generic here
    #[error(transparent)]
    Session(Box<dyn StdError + Send + Sync>),
    #[error("{source}")]
    Bedrock {
        status: Option<u16>,
        #[source]
        source: Box<dyn StdError + Send + Sync>,
    },
    #[error("the aws_session_tags parameter is not a tag list")]
    SessionTags(#[source] serde_json::Error),
}

impl<E: StdError + Send + Sync + 'static>
    From<OperationError<RealtimeTransportError<E, WebSocketError>>> for RealtimeSessionError
{
    fn from(error: OperationError<RealtimeTransportError<E, WebSocketError>>) -> Self {
        let OperationError::Session { source } = error;
        Self::Bedrock {
            status: source.status_code(),
            source: Box::new(source),
        }
    }
}
