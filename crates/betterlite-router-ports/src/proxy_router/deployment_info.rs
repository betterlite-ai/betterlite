use std::convert::Infallible;

use betterlite_models::model_catalog_keys::ModelCostKeys;
use betterlite_models::model_registration::JsonObject;
use betterlite_router::deployment_identity::spec::DeploymentSpec;
use betterlite_router::deployment_model_info::discovery::CatalogSnapshot;
use betterlite_router::deployment_model_info::error::RouterMetadataError;
use betterlite_router::deployment_model_info::router_info::{
    SuppliedDeployment, get_router_model_info,
};
use futures_util::FutureExt as _;
use thiserror::Error;

use super::model_info::InstalledRouter;
use super::router::ProxyRouter;

#[derive(Debug, Error)]
pub enum DeploymentInfoError {
    #[error("the router model info read did not settle at once")]
    Pending,
    #[error(transparent)]
    Metadata(#[from] RouterMetadataError<Infallible>),
}

// Router.get_router_model_info(deployment, received_model_name) over the live router; the cost map is in memory, so the read settles at once
pub fn deployment_model_info(
    router: &ProxyRouter,
    spec: &DeploymentSpec,
    model: &str,
) -> Result<Option<JsonObject>, DeploymentInfoError> {
    let loaded = router.lookup.model_cost.load();
    let installed = InstalledRouter::new(router, &loaded);
    let catalog = CatalogSnapshot {
        catalog: &installed.snapshot,
    };
    let deployment = SuppliedDeployment {
        model_info: &spec.model_info,
        litellm_params: Some(&spec.litellm_params),
    };
    let metadata = installed.metadata(&catalog);
    let mut keys = ModelCostKeys::default();
    let read = get_router_model_info(&metadata, Some(deployment), model, None, &mut keys);
    let settled = read.now_or_never().ok_or(DeploymentInfoError::Pending)?;
    Ok(settled?)
}
