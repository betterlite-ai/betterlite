use std::fmt;
use std::sync::Arc;

use betterlite_auth::auth_model_patterns::pattern::{
    CatalogProviderInference, IdentifiedModel, ProviderInference,
};
use betterlite_auth::auth_model_patterns::view::{Deployment, DeploymentView, ModelGroupAlias};
use betterlite_config::types::Config;
use betterlite_core::api::file_credentials::catalog::CredentialCatalog;
use betterlite_error::proxy_exception::ProxyException;
use betterlite_models::source::CatalogStore;
use serde::Deserialize;

use crate::api::file_content_route::catalog::failed;

#[derive(Deserialize)]
struct AccessInfo {
    access_groups: Option<Vec<String>>,
    team_id: Option<String>,
    team_public_model_name: Option<String>,
}

pub(crate) fn access_view<Catalog>(
    catalog: Option<&Catalog>,
    config: &Config,
) -> Result<DeploymentView, Box<ProxyException>>
where
    Catalog: CredentialCatalog<Error = ProxyException>,
{
    let mut view = DeploymentView::default();
    if let Some(source) = catalog {
        for row in source.deployments().map_err(Box::new)? {
            let info: AccessInfo = serde_json::to_value(row.model_info)
                .and_then(serde_json::from_value)
                .map_err(|error| Box::new(failed(&error)))?;
            view.deployments.push(Deployment {
                model_name: row.model_name,
                access_groups: info.access_groups.unwrap_or_default(),
                team_id: info.team_id,
                team_public_model_name: info.team_public_model_name,
            });
        }
    }
    for (name, alias) in &config.sections.deployment_catalog.model_group_alias {
        view.model_group_alias.insert(
            name.clone(),
            ModelGroupAlias {
                model: alias.model.clone(),
                hidden: alias.hidden,
            },
        );
    }
    Ok(view)
}

// can_key_call_model's provider inference over the map the store holds when each check runs
pub(crate) struct ProviderCatalog(pub(crate) Arc<CatalogStore>);

impl fmt::Debug for ProviderCatalog {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ProviderCatalog").finish_non_exhaustive()
    }
}

impl ProviderInference for ProviderCatalog {
    fn identify(&self, model: &str) -> Option<IdentifiedModel> {
        let snapshot = self.0.load();
        CatalogProviderInference {
            catalog: Some(&snapshot.catalog),
        }
        .identify(model)
    }
}
