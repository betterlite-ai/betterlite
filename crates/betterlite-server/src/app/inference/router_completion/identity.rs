pub(super) mod catalog;

use std::collections::BTreeMap;
use std::sync::Arc;

use axum::Router;
use axum::http::HeaderValue;
use axum::response::Response;
use betterlite_config::types::{Config, ModelDeployment};
use betterlite_models::decisions::Json;
use betterlite_models::model_registration::JsonObject;
use betterlite_openai::chat::deployment::ChatDeployment;
use betterlite_router::deployment_identity::stable_id::generated_ids;
use betterlite_router::fallback_attempts::metadata::router_metadata_key;
use tower::util::MapResponseLayer;

// Pair by startup row because the public ID can also belong to a different deployment.
pub(crate) fn public_chat_ids(
    routes: Router,
    config: &Config,
    deployments: &[ChatDeployment],
) -> Router {
    let mut aliases = BTreeMap::new();
    for (deployment, generated) in deployments.iter().zip(generated_ids(config)) {
        if let Some(id) = generated
            && *id != deployment.model_id
            && let Ok(public) = HeaderValue::try_from(id)
        {
            aliases.insert(deployment.model_id.clone(), public);
        }
    }
    if aliases.is_empty() {
        return routes;
    }
    let ids = Arc::new(aliases);
    routes.route_layer(MapResponseLayer::new(move |mut response: Response| {
        if let Some(header) = response.headers_mut().get_mut("x-litellm-model-id")
            && let Ok(key) = header.to_str()
            && let Some(public) = ids.get(key)
        {
            header.clone_from(public);
        }
        response
    }))
}

// Explicit IDs take precedence over generated IDs, even when the generated row comes first.
pub(crate) fn startup_ids(config: &Config) -> BTreeMap<String, usize> {
    let generated = generated_ids(config);
    let mut ids = BTreeMap::new();
    for (index, row) in config.model_list.iter().enumerate() {
        if let Some(id) = &row.model_info.id {
            ids.insert(id.clone(), index);
            continue;
        }
        if let Some(Some(id)) = generated.get(index) {
            ids.entry(id.clone()).or_insert(index);
        }
    }
    ids
}

pub(crate) struct StartupRows {
    pub(crate) ids: BTreeMap<String, usize>,
    collisions: BTreeMap<String, (JsonObject, usize)>,
}

impl StartupRows {
    pub(crate) fn new(config: &Config) -> Self {
        let ids = startup_ids(config);
        let generated = generated_ids(config);
        let mut collisions = BTreeMap::new();
        for (index, row) in config.model_list.iter().enumerate() {
            let Some(Some(id)) = generated.get(index) else {
                continue;
            };
            let Some(owner) = ids.get(id).and_then(|other| config.model_list.get(*other)) else {
                continue;
            };
            if owner.model_info.id.is_none() {
                continue;
            }
            let stamp = deployment_stamp(row);
            if stamp != deployment_stamp(owner) {
                collisions.insert(id.clone(), (stamp, index));
            }
        }
        Self { ids, collisions }
    }

    // Only the router's deployment stamp can distinguish a colliding row from the declared owner.
    pub(crate) fn alternate(&self, id: &str, request: &JsonObject) -> Option<usize> {
        let (expected, index) = self.collisions.get(id)?;
        let function = match request.get("original_function") {
            Some(Json::Text(name)) => Some(name.as_str()),
            Some(
                Json::Null | Json::Number(_) | Json::Bool(_) | Json::List(_) | Json::Object(_),
            )
            | None => None,
        };
        let Json::Object(metadata) = request.get(router_metadata_key(function))? else {
            return None;
        };
        expected
            .iter()
            .all(|(key, value)| metadata.get(key) == Some(value))
            .then_some(*index)
    }
}

fn deployment_stamp(row: &ModelDeployment) -> JsonObject {
    let params = &row.litellm_params;
    JsonObject::from([
        (
            "deployment_model_name".to_owned(),
            Json::Text(row.model_name.clone()),
        ),
        (
            "deployment".to_owned(),
            params.model.clone().map_or(Json::Null, Json::Text),
        ),
        (
            "api_base".to_owned(),
            params.api_base.clone().map_or(Json::Null, Json::Text),
        ),
    ])
}
