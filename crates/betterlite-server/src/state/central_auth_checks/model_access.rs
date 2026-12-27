use std::collections::BTreeMap;
use std::fmt;
use std::sync::{Arc, Mutex, PoisonError};

use betterlite_auth::auth_model_patterns::view::{
    Deployment, DeploymentView, ModelAccessView, ModelGroupAlias,
};
use betterlite_models::decisions::Json;
use betterlite_models::model_registration::JsonObject;
use betterlite_router::model_catalog_lookup::alias::AliasTarget;

use crate::router_views::RouterViews;
use crate::router_views::view::RouterView;

// B747's DeploymentView rebuilt from the router snapshot on every call, so a deployment added at runtime is seen
pub(super) struct RouterDeployments {
    pub(super) views: Arc<Mutex<Option<Arc<RouterViews>>>>,
}

impl RouterDeployments {
    fn current(&self) -> Option<RouterView> {
        let views = self
            .views
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone();
        views.as_deref()?.current()
    }

    fn view(&self) -> DeploymentView {
        let Some(router) = self.current() else {
            return DeploymentView::default();
        };
        let snapshot = router.router.catalog_snapshot();
        let indexes = router.router.indexes_snapshot();
        let model_group_alias = indexes
            .aliases
            .iter()
            .filter_map(|(name, target)| {
                let model = target.resolved()?.to_owned();
                let hidden = matches!(
                    target,
                    AliasTarget::Item {
                        hidden: Some(Json::Bool(true)),
                        ..
                    }
                );
                Some((name.clone(), ModelGroupAlias { model, hidden }))
            })
            .collect();
        let deployments = snapshot
            .models
            .iter()
            .map(|spec| Deployment {
                model_name: spec.model_name.clone(),
                access_groups: text_list(&spec.model_info, "access_groups"),
                team_id: text(&spec.model_info, "team_id"),
                team_public_model_name: text(&spec.model_info, "team_public_model_name"),
            })
            .collect();
        DeploymentView {
            deployments,
            model_group_alias,
        }
    }
}
impl fmt::Debug for RouterDeployments {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("RouterDeployments").finish_non_exhaustive()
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
        let Some(view) = self.current() else {
            return Vec::new();
        };
        let router = &view.router;
        router
            .catalog_queries(&router.catalog_snapshot(), &router.indexes_snapshot())
            .lookup
            .get_model_names(None)
            .unwrap_or_default()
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
