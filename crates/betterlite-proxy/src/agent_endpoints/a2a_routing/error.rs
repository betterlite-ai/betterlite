use std::error::Error;

use betterlite_error::proxy_model_not_found::ProxyModelNotFoundError;

// Forbidden answers 403; ModelNotFound carries its own 400
#[derive(Debug, thiserror::Error)]
pub enum RoutingError<LookupFailure>
where
    LookupFailure: Error + Send + Sync + 'static,
{
    #[error(transparent)]
    ModelNotFound(#[from] ProxyModelNotFoundError),
    #[error(
        "Agent '{agent_name}' is not allowed for your key/team. Contact proxy admin for access."
    )]
    Forbidden { agent_name: String },
    #[error("the agent registry lookup failed")]
    Lookup {
        #[source]
        source: LookupFailure,
    },
}
