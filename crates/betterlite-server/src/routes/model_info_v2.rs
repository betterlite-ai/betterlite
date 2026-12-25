use std::sync::Arc;

use axum::Router;
use axum::extract::{RawQuery, State};
use axum::http::StatusCode;
use axum::response::{IntoResponse as _, Response};
use axum::routing::get;
use axum::{Extension, Json};
use betterlite_server_management::model_info_v2::error::ModelInfoV2Error;
use betterlite_server_management::model_info_v2::pipeline::{Request, list};
use betterlite_server_mcp::agent_endpoints::agent_models::AgentModelRows;
use tokio_util::task::TaskTracker;

use self::world::RequestWorld;
use crate::auth::auth_identity::AuthContext;
use crate::error_body::unauthenticated;
use crate::management_effects::wrapper::default_management_auth;
use crate::state::ServerState;

mod effects;
mod health;
mod overlay;
mod query;
mod tests;
mod world;

pub(crate) fn routes(state: &Arc<ServerState>) -> Router {
    let world = Arc::new(world::World::new(state));
    Router::new()
        .route("/v2/model/info", get(model_info))
        .with_state(world)
}

// GET /v2/model/info: the auth stage has already resolved the caller, and pydantic's query validation runs before the handler.
async fn model_info(
    State(world): State<Arc<world::World>>,
    caller: Option<Extension<AuthContext>>,
    Extension(tasks): Extension<TaskTracker>,
    agent_sources: Option<Extension<AgentModelRows>>,
    RawQuery(raw_query): RawQuery,
) -> Response {
    let Some(Extension(context)) = caller else {
        return unauthenticated();
    };
    let auth = match default_management_auth(context.principal.source_key.0.as_ref()) {
        Ok(auth) => auth,
        Err(error) => {
            let mapped =
                ModelInfoV2Error::error(StatusCode::INTERNAL_SERVER_ERROR, &error.to_string());
            return mapped.into_response();
        }
    };
    let query = match query::decode(raw_query.as_deref()) {
        Ok(query) => query,
        Err(issues) => return issues.into_response(),
    };
    let request = Request {
        caller: &auth,
        query: &query,
    };
    let request_world = RequestWorld {
        router: world.routers.get(),
        world: Arc::clone(&world),
        tasks,
        agents: agent_sources.map(|Extension(rows)| rows),
    };
    let rows = request_world.rows();
    match list(rows, &request, &request_world, world.overlay.as_ref()).await {
        Ok(body) => (StatusCode::OK, Json(body)).into_response(),
        Err(error) => error.into_response(),
    }
}
