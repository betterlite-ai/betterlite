use std::fmt::{self, Debug, Formatter};
use std::sync::Arc;

use betterlite_auth::reservation_cost::ModelInfoSource;
use betterlite_auth::reservation_cost::error::ModelInfoError;
use betterlite_models::model_registration::JsonObject;
use betterlite_router::deployment_identity::spec::DeploymentSpec;
use betterlite_router::model_catalog_lookup::error::LookupError;
use betterlite_router::model_catalog_lookup::lookup::CatalogLookup;
use betterlite_server_mcp::lens_inference::ports::ModelCatalog;
use betterlite_server_mcp::lens_inference::quote::{Deployment, DeploymentParams};

use crate::proxy_router::handle::RouterHandle;
use crate::state::ServerState;
use crate::state::budget_admission_handoff::estimates::model_info;

// one read of llm_router and its catalog per Lens lookup, since the database sync can install the router after the mount
pub(super) fn router_rows<T, Read>(handle: &RouterHandle, read: Read) -> Vec<T>
where
    Read: FnOnce(&CatalogLookup<'_>) -> Result<Vec<T>, LookupError>,
{
    let Some(router) = handle.get() else {
        return Vec::new();
    };
    let snapshot = router.catalog_snapshot();
    let queries = router.catalog_queries(&snapshot);
    read(&queries.lookup).unwrap_or_else(|error| {
        tracing::warn!(%error, "Lens could not read the router's catalog");
        Vec::new()
    })
}

// inference.py's llm_router.get_model_list, which is None while no router is installed
pub(crate) struct RouterDeployments {
    pub(crate) handle: Arc<RouterHandle>,
}

impl ModelCatalog for RouterDeployments {
    fn configured(&self) -> bool {
        self.handle.get().is_some()
    }

    fn deployments(&self, model: &str, team_id: Option<&str>) -> Vec<Deployment> {
        let rows = router_rows(&self.handle, |lookup| {
            lookup.get_model_list(Some(model), team_id)
        });
        rows.iter().filter_map(deployment).collect()
    }
}

// Deployment.model_validate over the row's litellm_params, the only part the quote reads
fn deployment(row: &DeploymentSpec) -> Option<Deployment> {
    let parsed = serde_json::to_value(&row.litellm_params)
        .and_then(serde_json::from_value::<DeploymentParams>);
    match parsed {
        Ok(litellm_params) => Some(Deployment { litellm_params }),
        Err(error) => {
            tracing::warn!(%error, model = %row.model_name, "Lens skipped a deployment it could not read");
            None
        }
    }
}

// litellm.get_model_info for the quote: the live router's cost map, else the public price lookup
pub(crate) struct ModelPrices {
    pub(crate) server: Arc<ServerState>,
}

impl Debug for ModelPrices {
    fn fmt(&self, f: &mut Formatter<'_>) -> fmt::Result {
        f.debug_struct("ModelPrices").finish_non_exhaustive()
    }
}

impl ModelInfoSource for ModelPrices {
    fn get_model_info(&self, model: &str) -> Result<Option<JsonObject>, ModelInfoError> {
        let router = self.server.shared.router_views.current();
        let lookup = self
            .server
            .cost_service
            .service
            .as_ref()
            .ok()
            .map(|service| &service.lookup);
        model_info(router.as_ref(), lookup, model)
    }
}
