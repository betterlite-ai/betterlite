mod body;
mod error;
mod handlers;
mod headers;
pub(crate) mod ports;
pub(crate) mod state;
mod tests;

use std::sync::Arc;

use axum::Router;
use axum::routing::{get, post};

use self::state::ThreadRouteState;

const THREADS_PATH: &str = "/threads";
const V1_THREADS_PATH: &str = "/v1/threads";
const THREAD_PATH: &str = "/threads/{thread_id}";
const V1_THREAD_PATH: &str = "/v1/threads/{thread_id}";
const THREAD_MESSAGES_PATH: &str = "/threads/{thread_id}/messages";
const V1_THREAD_MESSAGES_PATH: &str = "/v1/threads/{thread_id}/messages";

// The eight aliases LiteLLM serves: a single-segment thread id, and the messages pair on one path.
pub(crate) fn router_with(state: Arc<ThreadRouteState>) -> Router {
    Router::new()
        .route(THREADS_PATH, post(handlers::handle))
        .route(V1_THREADS_PATH, post(handlers::handle))
        .route(THREAD_PATH, get(handlers::handle))
        .route(V1_THREAD_PATH, get(handlers::handle))
        .route(
            THREAD_MESSAGES_PATH,
            post(handlers::handle).get(handlers::handle),
        )
        .route(
            V1_THREAD_MESSAGES_PATH,
            post(handlers::handle).get(handlers::handle),
        )
        .with_state(state)
}
