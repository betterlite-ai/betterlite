use tokio::task::JoinError;

use crate::pass_through_credentials::CredentialError;
use crate::vertex_passthrough_auth::base_url::VertexLocationError;

// what escapes LiteLLM's route uncaught; the registration closes the accepted socket with 1011 and no reason for each
#[derive(Debug, thiserror::Error)]
pub enum VertexLiveError {
    #[error("the Vertex Live host location is invalid")]
    Location(#[source] VertexLocationError),
    #[error("the default Vertex config could not be read")]
    DefaultConfig(#[source] Box<CredentialError>),
    #[error("the default Vertex config read did not finish")]
    DefaultTask(#[source] Box<JoinError>),
}
