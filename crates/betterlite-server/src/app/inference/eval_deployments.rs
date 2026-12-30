use std::sync::Arc;

use betterlite_config::sections::settings::JsonValue;
use betterlite_core::dispatch::llm_passthrough::ports::BlockedModels;
use betterlite_models::decisions::Json;
use betterlite_models::model_registration::JsonObject;
use betterlite_openai::openai_base_config::Object as JsonMap;
use betterlite_router::cooldown_state::filter;
use betterlite_router::deployment_credentials::resolve::deployment_credentials;
use betterlite_router::deployment_credentials::selection::is_deployment_blocked;

use crate::api::eval_call_route::{EvalCallRoute, EvalDeployments};
use crate::router_views::RouterViews;
use crate::state::ServerState;

mod tests;

fn json_value(value: &Json) -> JsonValue {
    match value {
        Json::Null => JsonValue::Null,
        Json::Bool(flag) => JsonValue::Bool(*flag),
        Json::Number(number) => JsonValue::Number(number.clone()),
        Json::Text(text) => JsonValue::String(text.clone()),
        Json::List(items) => JsonValue::Array(items.iter().map(json_value).collect()),
        Json::Object(fields) => JsonValue::Object(
            fields
                .iter()
                .map(|(name, item)| (name.clone(), json_value(item)))
                .collect(),
        ),
    }
}

fn params_map(fields: &JsonObject) -> JsonMap {
    fields
        .iter()
        .filter(|(_name, value)| !matches!(value, Json::Null))
        .map(|(name, value)| (name.clone(), json_value(value)))
        .collect()
}

pub struct RouterEvalDeployments {
    views: Arc<RouterViews>,
}

impl EvalDeployments for RouterEvalDeployments {
    fn credentials_for_id(&self, model_id: &str) -> Option<JsonMap> {
        let view = self.views.current()?;
        let snapshot = view.router.catalog_snapshot();
        let credentials = deployment_credentials(&snapshot, model_id).ok().flatten()?;
        Some(params_map(&credentials.fields))
    }

    fn group_params(&self, model_group: &str) -> Option<JsonMap> {
        let view = self.views.current()?;
        let snapshot = view.router.catalog_snapshot();
        let indexes = view.router.indexes_snapshot();
        let queries = view.router.catalog_queries(&snapshot, &indexes);
        let deployment = queries
            .lookup
            .deployment_by_group_name(model_group)
            .ok()
            .flatten()?;
        if deployment.litellm_params.is_empty() || is_deployment_blocked(deployment) {
            return None;
        }
        Some(params_map(&deployment.litellm_params))
    }
}

impl BlockedModels for RouterViews {
    fn all_blocked(&self, model: &str, team_id: Option<&str>) -> bool {
        let Some(view) = self.current() else {
            return false;
        };
        let snapshot = view.router.catalog_snapshot();
        let indexes = view.router.indexes_snapshot();
        let queries = view.router.catalog_queries(&snapshot, &indexes);
        let Ok(deployments) = queries.lookup.get_model_list(Some(model), team_id) else {
            return false;
        };
        filter::all_blocked(&deployments)
    }
}

#[must_use]
pub fn eval_call_route(state: &ServerState) -> Arc<EvalCallRoute> {
    let views = &state.shared.router_views;
    let deployments: Option<Arc<dyn EvalDeployments>> =
        state
            .shared
            .router
            .get()
            .is_some()
            .then(|| -> Arc<dyn EvalDeployments> {
                Arc::new(RouterEvalDeployments {
                    views: Arc::clone(views),
                })
            });
    let blocked: Arc<dyn BlockedModels> = Arc::<RouterViews>::clone(views);
    Arc::new(EvalCallRoute::new(deployments, blocked, None))
}
