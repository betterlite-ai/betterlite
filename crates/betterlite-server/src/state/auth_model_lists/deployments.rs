use std::sync::Arc;

use betterlite_auth::auth_model_lists::parameters::ModelParameters;
use betterlite_auth::auth_model_lists::wildcard::{DeploymentLookup, WildcardError};
use betterlite_router::catalog_updates::catalog::DeploymentCatalog;
use betterlite_router_ports::proxy_router::indexes::RouterIndexes;
use betterlite_router_ports::proxy_router::router::ProxyRouter;

use crate::proxy_router::handle::RouterHandle;

// Group info lists internal names, while /models lists the names visible to callers.
pub(crate) enum CatalogView {
    Models,
    Groups,
}

pub(crate) struct RouterListing {
    pub(crate) view: CatalogView,
    pub(crate) router: Arc<ProxyRouter>,
    pub(crate) indexes: Arc<RouterIndexes>,
    pub(crate) snapshot: Arc<DeploymentCatalog>,
}

impl RouterListing {
    pub(crate) fn current(handle: &RouterHandle) -> Option<Self> {
        let router = handle.get()?;
        let snapshot = router.catalog_snapshot();
        Some(Self {
            indexes: router.indexes_snapshot(),
            router,
            snapshot,
            view: CatalogView::Models,
        })
    }

    pub(crate) fn groups(router: &Arc<ProxyRouter>) -> Self {
        let snapshot = router.catalog_snapshot();
        Self {
            indexes: router.indexes_snapshot(),
            router: Arc::clone(router),
            snapshot,
            view: CatalogView::Groups,
        }
    }
}

impl DeploymentLookup for RouterListing {
    fn model_rows(
        &self,
        model: &str,
        team_id: Option<&str>,
    ) -> Result<Vec<ModelParameters>, WildcardError> {
        let queries = self.router.catalog_queries(&self.snapshot, &self.indexes);
        let specs = queries
            .lookup
            .get_model_list(Some(model), team_id)
            .map_err(|_error| WildcardError::Lookup)?;
        let mut rows = Vec::with_capacity(specs.len());
        for spec in &specs {
            rows.push(ModelParameters::parse(&spec.litellm_params)?);
        }
        Ok(rows)
    }
}
