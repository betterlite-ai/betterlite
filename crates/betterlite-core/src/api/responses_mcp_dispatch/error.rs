use thiserror::Error;

use crate::api::response_id_traversal::response_id::ResponseRewriteError;
use crate::api::responses_file_search_loop::error::FileSearchLoopError;
use crate::api::responses_mcp_execute::error::ExecuteError;
use crate::api::responses_mcp_input::FollowUpInputError;
use crate::api::responses_mcp_stream_round::error::{RoundError, StreamError};
use crate::api::responses_parameters::error::ResponsesParametersError;
use crate::api::responses_routes::public_dispatch::PublicDecline;

#[derive(Debug, Error)]
pub enum ResponsesMcpDispatchError<CreateFailure, FollowFailure, RefetchFailure> {
    #[error(transparent)]
    Rewrite(#[from] ResponseRewriteError),
    #[error(transparent)]
    Parameters(#[from] ResponsesParametersError),
    #[error(transparent)]
    Execution(#[from] ExecuteError),
    #[error(transparent)]
    FollowUpInput(#[from] FollowUpInputError),
    #[error(transparent)]
    Round(#[from] RoundError),
    #[error("the initial streaming Responses call failed")]
    InitialStream(#[source] StreamError),
    #[error("the initial Responses call failed")]
    InitialCall(#[source] CreateFailure),
    #[error("the follow-up Responses call failed")]
    FollowUpCall(#[source] CreateFailure),
    #[error("the second gateway tool listing failed")]
    Refetch(#[source] RefetchFailure),
    #[error(transparent)]
    FileSearch(#[from] FileSearchLoopError<FollowFailure>),
    #[error("litellm_metadata must be a mapping to read user_api_key_auth")]
    MetadataNotMapping,
    #[error("the Responses create call could not be built: {0:?}")]
    CreateCall(PublicDecline),
}

pub type DispatchError<CreateFailure, FollowFailure, RefetchFailure> =
    ResponsesMcpDispatchError<CreateFailure, FollowFailure, RefetchFailure>;
