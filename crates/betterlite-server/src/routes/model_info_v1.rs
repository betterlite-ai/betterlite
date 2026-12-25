use std::collections::BTreeMap;
use std::sync::Arc;

use axum::Router;
use axum::extract::{RawQuery, State};
use axum::http::StatusCode;
use axum::response::{IntoResponse as _, Response};
use axum::routing::get;
use axum::{Extension, Json};
use betterlite_auth::resolved_key::auth::UserAPIKeyAuth;
use betterlite_models::decisions::Json as JsonValue;
use betterlite_models::model_registration::JsonObject;
use betterlite_server_management::model_info_v1::error::ModelInfoError;
use betterlite_server_management::model_info_v1::pipeline::{
    Loaded, Query, Request, Settings, by_id, list,
};

use self::world::{RequestWorld, World};
use crate::auth::auth_identity::AuthContext;
use crate::error_body::unauthenticated;
use crate::management_effects::wrapper::default_management_auth;
use crate::model_query::read_query;
use crate::state::ServerState;
use crate::state::auth_model_lists::{ProviderSets, grown_listings};

mod effects;
mod ports;
mod tests;
mod world;

// GET /model/info and GET /v1/model/info are the same handler, as LiteLLM stacks both decorators on model_info_v1.
pub(crate) fn routes(state: &Arc<ServerState>) -> Router {
    let world = Arc::new(World::new(state));
    let sets = Arc::clone(&state.auth_model_lists.sets);
    Router::new()
        .route("/model/info", get(model_info))
        .route("/v1/model/info", get(model_info))
        .with_state((world, sets))
}

async fn model_info(
    State((world, sets)): State<(Arc<World>, Arc<ProviderSets>)>,
    caller: Option<Extension<AuthContext>>,
    RawQuery(raw_query): RawQuery,
) -> Response {
    let Some(Extension(context)) = caller else {
        return unauthenticated();
    };
    let auth = match default_management_auth(context.principal.source_key.0.as_ref()) {
        Ok(auth) => auth,
        Err(error) => {
            let mapped =
                ModelInfoError::error(StatusCode::INTERNAL_SERVER_ERROR, &error.to_string());
            return (mapped.status, Json(detail_body(mapped.detail))).into_response();
        }
    };
    let (values, [include_team_models, healthy_only]) = match read_query(
        raw_query.as_deref(),
        ["include_team_models", "healthy_only"],
    ) {
        Ok(parsed) => parsed,
        Err(error) => return error.into_response(),
    };
    let query = Query {
        include_team_models,
        team_id: values.get("teamId").cloned(),
        healthy_only,
    };
    let view = RequestWorld {
        router: world.routers.get(),
        world,
    };
    match answer(&view, &sets, &auth, &values, &query).await {
        Ok(body) => (StatusCode::OK, Json(body)).into_response(),
        Err(error) => (error.status, Json(detail_body(error.detail))).into_response(),
    }
}

// The litellm_model_id branch answers one deployment, every other call answers the listing; the user_model global has no betterlite counterpart.
async fn answer(
    view: &RequestWorld,
    sets: &ProviderSets,
    auth: &UserAPIKeyAuth,
    values: &BTreeMap<String, String>,
    query: &Query,
) -> Result<JsonObject, ModelInfoError> {
    let snapshot = sets.model_cost.load();
    let listings = sets.listings.get(&snapshot, grown_listings);
    let request = Request {
        caller: auth,
        query,
        settings: Settings {
            infer_model_from_keys: view.world.infer_model_from_keys,
        },
        provider_models: &listings.models_by_provider,
    };
    // LiteLLM checks llm_model_list before llm_router, and startup installs a router even for an empty model_list
    let loaded = Loaded {
        model_list: view.router.is_some(),
        router: view.router.is_some(),
    };
    let Some(model_id) = values.get("litellm_model_id") else {
        let (rows, aliases) = view.rows()?;
        return list(loaded, rows, aliases, &request, view).await;
    };
    by_id(loaded, view.deployment(model_id)?, model_id, &request, view).await
}

fn detail_body(detail: JsonValue) -> JsonObject {
    let mut body = JsonObject::new();
    body.insert("detail".to_owned(), detail);
    body
}
