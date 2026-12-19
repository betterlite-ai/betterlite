mod failure;
mod handlers;
mod headers;
pub(crate) mod hooks;
pub(crate) mod objects;
mod preparation;
mod tests;

use std::sync::Arc;

use axum::Router;
use axum::routing::{delete, get};
use betterlite_config::sections::detailed_timing::DetailedTiming;
use betterlite_core::api::api_boundaries::ApiLimits;

use self::hooks::ObjectHooks;
use self::objects::AssistantObjects;

// proxy_server.py decorates each of the three legacy handlers on both the bare and the /v1 path
pub(crate) const ASSISTANTS_PATH: &str = "/assistants";
pub(crate) const V1_ASSISTANTS_PATH: &str = "/v1/assistants";
pub(crate) const ASSISTANT_PATH: &str = "/assistants/{*assistant_id}";
pub(crate) const V1_ASSISTANT_PATH: &str = "/v1/assistants/{*assistant_id}";

// The services one object route answers with; B8399 swaps the pass-through hooks for its ProxyLogging later.
pub(crate) struct ObjectState {
    pub(crate) objects: Arc<dyn AssistantObjects>,
    pub(crate) hooks: Arc<dyn ObjectHooks>,
    pub(crate) version: String,
    pub(crate) detailed_timing: DetailedTiming,
    pub(crate) limits: ApiLimits,
}

pub(crate) fn routes(state: Arc<ObjectState>) -> Router {
    Router::new()
        .route(ASSISTANTS_PATH, get(handlers::list).post(handlers::create))
        .route(
            V1_ASSISTANTS_PATH,
            get(handlers::list).post(handlers::create),
        )
        .route(ASSISTANT_PATH, delete(handlers::delete))
        .route(V1_ASSISTANT_PATH, delete(handlers::delete))
        .with_state(state)
}
