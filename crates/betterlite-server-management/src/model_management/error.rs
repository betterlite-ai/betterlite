use betterlite_auth::auth_model_lists::wildcard::WildcardError;
use betterlite_models::resolution::ResolutionError;
use betterlite_router::model_catalog_lookup::error::LookupError;
use betterlite_router::model_group_info::error::GroupInfoError;
use betterlite_server_guardrails::guardrails::callback_caps::errors::ProxyHookError;

use crate::model_listing::ModelListingError;

// Every dependency failure the group routes report, each kept as the error its owner raised.
#[derive(Debug, thiserror::Error)]
pub enum DependencyError {
    #[error(transparent)]
    Wildcard(#[from] WildcardError),
    #[error(transparent)]
    Listing(#[from] ModelListingError),
    #[error(transparent)]
    Lookup(#[from] LookupError),
    #[error(transparent)]
    Group(#[from] GroupInfoError<ResolutionError>),
    #[error(transparent)]
    Callback(#[from] ProxyHookError),
}
