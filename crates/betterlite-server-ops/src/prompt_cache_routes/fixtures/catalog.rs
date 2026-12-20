#![cfg(any(test, feature = "testing"))]

use super::{Fixture, Mode};
use betterlite_auth::auth_request_models::catalog::{CatalogError, DeploymentRecord, ModelCatalog};
use std::{collections::BTreeSet, fmt};

impl fmt::Debug for Fixture {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Fixture")
            .field("mode", &self.mode)
            .finish_non_exhaustive()
    }
}

impl ModelCatalog for Fixture {
    fn resolve_model_name(&self, model_id: &str) -> Result<Option<String>, CatalogError> {
        Ok(Some(model_id.to_owned()))
    }
    fn deployment(&self, deployment_id: &str) -> Result<Option<DeploymentRecord>, CatalogError> {
        if !matches!(deployment_id, "current" | "candidate") {
            return Ok(None);
        }
        Ok(Some(DeploymentRecord {
            model_name: deployment_id.to_owned(),
            custom_llm_provider: Some("anthropic".to_owned()),
            model: Some("claude-test".to_owned()),
            team_id: matches!(self.mode, Mode::OtherTeam).then(|| "foreign".to_owned()),
            deployment_id: Some(deployment_id.to_owned()),
        }))
    }
    fn model_names(&self) -> Result<BTreeSet<String>, CatalogError> {
        Ok(BTreeSet::from([
            "current".to_owned(),
            "candidate".to_owned(),
        ]))
    }
    fn model_list(&self) -> Result<Vec<DeploymentRecord>, CatalogError> {
        let mut records = Vec::new();
        for id in ["current", "candidate"] {
            if let Some(record) = self.deployment(id)? {
                records.push(record);
            }
        }
        Ok(records)
    }
}
