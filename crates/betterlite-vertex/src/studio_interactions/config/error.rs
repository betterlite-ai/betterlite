use std::io::Error as IoError;

use betterlite_core::api::agents::item::error::ProviderFailure;
use betterlite_core::api::interactions::streaming::error::{
    InteractionSourceError, InteractionStreamError,
};
use betterlite_core::api::realtime_connect::token::VertexTokenError;
use betterlite_http::interactions::base::ResponseHeaders;
use thiserror::Error;

use crate::studio_interactions::error::StudioInteractionError;
use crate::vertex_interactions::error::VertexInteractionsError;

const NO_STATUS: u16 = 0;
const BAD_REQUEST: u16 = 400;

#[derive(Debug, Error)]
pub enum GoogleInteractionError {
    #[error(transparent)]
    Studio(#[from] StudioInteractionError),
    #[error(transparent)]
    Vertex(#[from] VertexInteractionsError),
    #[error("Gemini answered with status {status}: {message}")]
    Status {
        status: u16,
        message: String,
        headers: ResponseHeaders,
    },
    #[error(
        "the interaction parameter {field} does not have the type the interactions API declares"
    )]
    Params { field: &'static str },
    #[error("the interaction credentials {field} could not be read: {source}")]
    Credentials {
        field: &'static str,
        #[source]
        source: VertexTokenError,
    },
    #[error("blocking Vertex interaction access was requested inside a Tokio runtime")]
    BlockingInRuntime,
    #[error("the interaction record could not be converted")]
    Record(#[from] serde_json::Error),
    #[error("the interaction stream could not be prepared")]
    Stream(#[source] Box<InteractionStreamError<InteractionSourceError, Self>>),
    #[error("the Vertex interaction runtime could not be built")]
    Runtime(#[source] IoError),
}

impl From<InteractionStreamError<InteractionSourceError, Self>> for GoogleInteractionError {
    fn from(error: InteractionStreamError<InteractionSourceError, Self>) -> Self {
        Self::Stream(Box::new(error))
    }
}

impl GoogleInteractionError {
    // exception_type() reads the message attribute: the provider body for a status error, the display text otherwise
    fn text(&self) -> String {
        if let Self::Status { message, .. } = self {
            return message.clone();
        }
        if let Self::Studio(StudioInteractionError::Gemini { body, .. }) = self {
            return body.clone();
        }
        self.to_string()
    }

    const fn status(&self) -> Option<u16> {
        match self {
            Self::Studio(StudioInteractionError::Gemini { status, .. })
            | Self::Status { status, .. } => Some(*status),
            Self::Studio(
                StudioInteractionError::MissingApiKey
                | StudioInteractionError::MissingTarget
                | StudioInteractionError::ImageConfigNotObject
                | StudioInteractionError::InteractionId(_)
                | StudioInteractionError::ResponseTooLarge { .. }
                | StudioInteractionError::Record(_),
            )
            | Self::Vertex(
                VertexInteractionsError::MissingProject
                | VertexInteractionsError::Mint(_)
                | VertexInteractionsError::Location(_)
                | VertexInteractionsError::ApiBase(_)
                | VertexInteractionsError::InteractionId(_),
            )
            | Self::Params { .. }
            | Self::Credentials { .. }
            | Self::BlockingInRuntime
            | Self::Record(_)
            | Self::Stream(_)
            | Self::Runtime(_) => None,
        }
    }
}

impl ProviderFailure for GoogleInteractionError {
    fn status_code(&self) -> u16 {
        if matches!(self, Self::Params { .. }) {
            return BAD_REQUEST;
        }
        self.status().unwrap_or(NO_STATUS)
    }

    fn message(&self) -> String {
        self.text()
    }
}
