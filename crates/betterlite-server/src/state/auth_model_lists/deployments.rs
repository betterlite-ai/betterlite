use betterlite_auth::auth_model_lists::parameters::ModelParameters;
use betterlite_auth::auth_model_lists::wildcard::{DeploymentLookup, WildcardError};
use betterlite_router_ports::proxy_router::router::ProxyRouter;

// B302's router facts over the catalog snapshot, as get_complete_model_list and the listings read them.
pub(crate) struct RouterListing<'router> {
    pub(crate) router: &'router ProxyRouter,
}

// llm_router.get_model_list(model_name=<wildcard>, team_id): each row's own litellm_params, so every server lists its own models
impl DeploymentLookup for RouterListing<'_> {
    fn model_rows(
        &self,
        model: &str,
        team_id: Option<&str>,
    ) -> Result<Vec<ModelParameters>, WildcardError> {
        let snapshot = self.router.catalog_snapshot();
        let queries = self.router.catalog_queries(&snapshot);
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
