use betterlite_router::deployment_identity::spec::DeploymentSpec;
use betterlite_router::model_group_lookups::access_groups::AccessGroupMap;
use betterlite_router_ports::proxy_router::router::ProxyRouter;

use crate::health_access_and_connections::visibility::{HealthRouter, LookupFailure};

// B1216's router reads over the same catalog snapshot the listing reads.
impl HealthRouter for ProxyRouter {
    // each method is a CatalogLookup or AccessGroups read the router crate already tests; only the snapshot read is here
    #[cfg_attr(test, mutants::skip)]
    fn get_deployment(&self, model_id: &str) -> Result<Option<DeploymentSpec>, LookupFailure> {
        let snapshot = self.catalog_snapshot();
        let indexes = self.indexes_snapshot();
        let queries = self.catalog_queries(&snapshot, &indexes);
        Ok(queries.lookup.get_deployment(model_id)?.cloned())
    }

    #[cfg_attr(test, mutants::skip)]
    fn get_model_list(
        &self,
        model_name: Option<&str>,
        team_id: Option<&str>,
    ) -> Result<Vec<DeploymentSpec>, LookupFailure> {
        let snapshot = self.catalog_snapshot();
        let indexes = self.indexes_snapshot();
        let queries = self.catalog_queries(&snapshot, &indexes);
        Ok(queries.lookup.get_model_list(model_name, team_id)?)
    }

    #[cfg_attr(test, mutants::skip)]
    fn get_model_names(&self, team_id: Option<&str>) -> Result<Vec<String>, LookupFailure> {
        let snapshot = self.catalog_snapshot();
        let indexes = self.indexes_snapshot();
        let queries = self.catalog_queries(&snapshot, &indexes);
        Ok(queries.lookup.get_model_names(team_id)?)
    }

    #[cfg_attr(test, mutants::skip)]
    fn get_model_access_groups(&self) -> Result<AccessGroupMap, LookupFailure> {
        let snapshot = self.catalog_snapshot();
        let indexes = self.indexes_snapshot();
        let queries = self.catalog_queries(&snapshot, &indexes);
        Ok(queries
            .access_groups
            .get_model_access_groups(&queries.lookup, None, None, None)?)
    }
}
