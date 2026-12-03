use std::sync::Arc;

use axum::Router;
use axum::routing::post;

use crate::api::responses_read_routes::state::ResponsesReadState;
use crate::api::responses_routes::handler::{CreateState, create};
use crate::api::responses_routes::stream::StreamState;
use crate::shared_stream::passthrough::PassThroughHooks;
use crate::sse_data_generator::types::SseDataGenerator;
use crate::state::ServerState;

pub(crate) fn routes(state: &Arc<ServerState>) -> Router {
    let services = Arc::new(CreateState {
        server: Arc::clone(state),
        read: ResponsesReadState::from_server(state),
        guardrail: None,
        failure: None,
        generator: SseDataGenerator {
            hooks: Arc::new(PassThroughHooks),
            error_state: Arc::new(StreamState),
            cleanup: Arc::new(StreamState),
            router: None,
            global_keepalive: None,
            expose_fallback_errors: false,
            is_model_router: |_model| false,
        },
    });
    Router::new()
        .route("/v1/responses", post(create))
        .route("/responses", post(create))
        .route("/openai/v1/responses", post(create))
        .with_state(services)
}
