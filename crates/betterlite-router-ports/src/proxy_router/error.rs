use betterlite_core::cost::completion::lookup::LookupError;
use betterlite_models::catalog::CatalogError;
use betterlite_models::model_metadata_resolution::names::ModelCostMapError;
use betterlite_router::catalog_updates::error::CatalogError as DeploymentCatalogError;
use betterlite_router::routing_groups::error::RoutingGroupError;

use super::construction::NoFetchError;

// Every way the proxy router stops building, each cause carried whole.
#[derive(Debug, thiserror::Error)]
pub enum ProxyRouterError {
    #[error("the bundled model catalog is unavailable: {0}")]
    Bundled(#[from] CatalogError),
    #[error("the bundled model cost map could not be parsed: {0}")]
    CostMap(#[from] ModelCostMapError),
    #[error("the bundled model cost entries could not be read: {0}")]
    CostEntries(#[from] serde_json::Error),
    #[error("the model price lookup could not be built: {0}")]
    Lookup(#[from] LookupError),
    #[error("the routing groups are invalid: {0}")]
    RoutingGroups(#[from] RoutingGroupError),
    #[error("the deployments could not be built: {0}")]
    Construction(#[from] DeploymentCatalogError<NoFetchError>),
    #[error("a deployment construction port waited instead of answering at once")]
    ConstructionPending,
}
