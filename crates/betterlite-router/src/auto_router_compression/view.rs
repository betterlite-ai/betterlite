use crate::deployment_catalog::error::CatalogLookupError;
use crate::deployment_catalog::types::CandidateView;
use crate::deployment_identity::spec::DeploymentSpec;

// deployments_for_request stops before the callable-candidate filters, which would drop strategy markers.
pub(super) struct MarkerLookup;

impl CandidateView for MarkerLookup {
    fn routing_group(&self, _model: &str, _team_id: Option<&str>) -> Option<Vec<DeploymentSpec>> {
        None
    }

    fn filter_access_groups(
        &self,
        _model: &str,
        deployments: Vec<DeploymentSpec>,
        _team_id: Option<&str>,
    ) -> Vec<DeploymentSpec> {
        deployments
    }

    fn filter_reserved(
        &self,
        deployments: Vec<DeploymentSpec>,
        _team_id: Option<&str>,
    ) -> Result<Vec<DeploymentSpec>, CatalogLookupError> {
        Ok(deployments)
    }

    fn default_fallback(&self) -> Option<String> {
        None
    }

    fn inferred_provider(&self, _model: &str) -> Option<String> {
        None
    }
}
