use betterlite_http::proxy::transport_error::TransportError;
use betterlite_models::api_base_lookup::ApiBaseError;
use betterlite_models::resolution::ResolutionError;
use betterlite_router::model_catalog_lookup::error::LookupError;
use serde_json::Error as JsonError;

use crate::alerting::runtime::error::AlertRuntimeError;

#[derive(Debug, thiserror::Error)]
pub enum OutageError {
    #[error("the cached outage record could not be read or written as JSON")]
    Record(#[source] JsonError),
    #[error("the router could not look the deployment up")]
    Lookup(#[source] LookupError),
    #[error("the deployment's litellm_params could not be read")]
    Params(#[source] JsonError),
    #[error("the deployment {deployment_id} is no longer in the router")]
    MissingDeployment { deployment_id: String },
    #[error("the deployment's provider could not be resolved")]
    Provider(#[source] ResolutionError),
    #[error("the deployment's api base could not be resolved")]
    ApiBase(#[source] ApiBaseError),
    #[error("the outage alert could not be sent")]
    Send(#[source] AlertRuntimeError<TransportError>),
}
