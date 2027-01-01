use std::sync::Arc;

use betterlite_router::deployment_identity::spec::DeploymentSpec;
use betterlite_router::model_catalog_lookup::error::LookupError;
use betterlite_router::model_catalog_lookup::lookup::CatalogLookup;

use crate::guardrails::pipeline_slots::model_guardrails::{Deployment, DeploymentGuardrails};
use crate::proxy_router::handle::RouterHandle;

const GUARDRAILS: &str = "guardrails";

// Shared's llm_router slot, read on every call, so a router the database sync installs after startup is the one asked
pub struct RouterGuardrails {
    pub router: Arc<RouterHandle>,
}

// The router's catalog as it stands now; no router answers None, as LiteLLM's llm_router is None then
pub(crate) fn read_catalog<Answer, Read>(router: &RouterHandle, read: Read) -> Option<Answer>
where
    Read: FnOnce(&CatalogLookup<'_>) -> Result<Answer, LookupError>,
{
    let held = router.get()?;
    let snapshot = held.catalog_snapshot();
    let indexes = held.indexes_snapshot();
    let queries = held.catalog_queries(&snapshot, &indexes);
    read(&queries.lookup)
        .inspect_err(|error| {
            tracing::debug!(%error, "the router read for the model-level guardrails failed");
        })
        .ok()
}

fn deployment_guardrails(spec: &DeploymentSpec) -> Deployment {
    let guardrails = spec
        .litellm_params
        .get(GUARDRAILS)
        .and_then(|value| serde_json::to_value(value).ok());
    Deployment { guardrails }
}

impl DeploymentGuardrails for RouterGuardrails {
    fn get_deployment(&self, model_id: &str) -> Option<Deployment> {
        read_catalog(&self.router, |lookup| {
            lookup
                .get_deployment(model_id)
                .map(|found| found.map(deployment_guardrails))
        })
        .flatten()
    }

    fn get_model_list(&self, model_name: &str, team_id: Option<&str>) -> Vec<Deployment> {
        read_catalog(&self.router, |lookup| {
            lookup
                .get_model_list(Some(model_name), team_id)
                .map(|rows| rows.iter().map(deployment_guardrails).collect::<Vec<_>>())
        })
        .unwrap_or_default()
    }
}
