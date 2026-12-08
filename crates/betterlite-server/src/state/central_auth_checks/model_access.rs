use std::collections::BTreeMap;
use std::fmt;
use std::sync::{Arc, Mutex, PoisonError};

use betterlite_auth::auth_model_patterns::pattern::{
    CatalogProviderInference, IdentifiedModel, ProviderInference,
};
use betterlite_auth::auth_model_patterns::view::{
    Deployment, DeploymentView, ModelAccessView, ModelGroupAlias,
};
use betterlite_models::catalog::ModelCatalog;
use betterlite_models::decisions::Json;
use betterlite_models::model_registration::JsonObject;
use indexmap::IndexMap;

use crate::router_views::RouterViews;

// B747's DeploymentView rebuilt from the router snapshot on every call, so a deployment added at runtime is seen
pub(super) struct RouterDeployments {
    views: Arc<Mutex<Option<Arc<RouterViews>>>>,
    model_group_alias: IndexMap<String, ModelGroupAlias>,
}

impl RouterDeployments {
    #[must_use]
    pub(super) fn new(
        views: Arc<Mutex<Option<Arc<RouterViews>>>>,
        model_group_alias: IndexMap<String, ModelGroupAlias>,
    ) -> Self {
        Self {
            views,
            model_group_alias,
        }
    }

    fn view(&self) -> DeploymentView {
        let mut view = DeploymentView {
            deployments: Vec::new(),
            model_group_alias: self.model_group_alias.clone(),
        };
        let views = self
            .views
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone();
        let Some(router) = views.as_ref().and_then(|views| views.current()) else {
            return view;
        };
        let snapshot = router.router.catalog_snapshot();
        view.deployments = snapshot
            .models
            .iter()
            .map(|spec| Deployment {
                model_name: spec.model_name.clone(),
                access_groups: text_list(&spec.model_info, "access_groups"),
                team_id: text(&spec.model_info, "team_id"),
                team_public_model_name: text(&spec.model_info, "team_public_model_name"),
            })
            .collect();
        view
    }
}

impl fmt::Debug for RouterDeployments {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("RouterDeployments")
            .field("model_group_alias", &self.model_group_alias)
            .finish_non_exhaustive()
    }
}

impl ModelAccessView for RouterDeployments {
    fn access_groups(&self, model: &str, team_id: Option<&str>) -> BTreeMap<String, Vec<String>> {
        self.view().access_groups(model, team_id)
    }

    fn model_group_alias_target(&self, model: &str) -> Option<String> {
        self.view().model_group_alias_target(model)
    }

    fn has_deployment(&self, model_name: &str) -> bool {
        self.view().has_deployment(model_name)
    }

    fn model_names(&self) -> Vec<String> {
        self.view().model_names()
    }
}

// can_key_call_model's provider inference over the bundled catalog, the same adapter B10249's key model rule carries
#[derive(Debug)]
pub(super) struct BundledProvider(pub(super) Arc<ModelCatalog>);

impl ProviderInference for BundledProvider {
    fn identify(&self, model: &str) -> Option<IdentifiedModel> {
        CatalogProviderInference {
            catalog: Some(&self.0),
        }
        .identify(model)
    }
}

pub(super) fn text(info: &JsonObject, field: &str) -> Option<String> {
    match info.get(field) {
        Some(Json::Text(value)) => Some(value.clone()),
        Some(Json::Null | Json::Bool(_) | Json::Number(_) | Json::List(_) | Json::Object(_))
        | None => None,
    }
}

// a deployment whose access groups are not a list of strings contributes the strings it can read
fn text_list(info: &JsonObject, field: &str) -> Vec<String> {
    match info.get(field) {
        Some(Json::List(items)) => items
            .iter()
            .filter_map(|item| match item {
                Json::Text(value) => Some(value.clone()),
                Json::Null | Json::Bool(_) | Json::Number(_) | Json::List(_) | Json::Object(_) => {
                    None
                }
            })
            .collect(),
        Some(Json::Null | Json::Bool(_) | Json::Number(_) | Json::Text(_) | Json::Object(_))
        | None => Vec::new(),
    }
}
