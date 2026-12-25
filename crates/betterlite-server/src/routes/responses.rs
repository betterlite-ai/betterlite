use std::sync::Arc;

use axum::Router;
use axum::routing::post;
use tokio::sync::OnceCell;

use crate::api::responses_read_routes::state::ResponsesReadState;
use crate::api::responses_routes::blocked::FailureReporter;
use crate::api::responses_routes::handler::{CreateState, create};
use crate::api::responses_routes::stream::StreamState;
use crate::app::inference::pre_call::pre_call_step;
use crate::routes::chat::streaming::ChatCalls;
use crate::shared_stream::passthrough::PassThroughHooks;
use crate::sse_data_generator::types::SseDataGenerator;
use crate::state::ServerState;

pub(crate) fn routes(state: &Arc<ServerState>) -> Router {
    let read = ResponsesReadState::from_server(state);
    let chat = ChatCalls::new(&state.config, Arc::clone(&state.executor), state)
        .map(Arc::new)
        .map_err(Arc::new);
    let services = Arc::new(CreateState {
        pre_call: pre_call_step(state),
        server: Arc::clone(state),
        read,
        guardrail: None,
        failure: Some(Arc::new(FailureReporter)),
        chat,
        cache: Arc::new(OnceCell::new()),
        failures: Arc::new(OnceCell::new()),
        generator: Arc::new(SseDataGenerator {
            hooks: Arc::new(PassThroughHooks),
            error_state: Arc::new(StreamState),
            cleanup: Arc::new(StreamState),
            router: None,
            global_keepalive: state
                .config
                .sections
                .assistant_keepalive
                // ast-grep-ignore: no-long-names - the shared config field retains its wire name
                .sse_keepalive_ping_interval_seconds
                .clone(),
            expose_fallback_errors: false,
            is_model_router: |_model| false,
        }),
    });
    Router::new()
        .route("/v1/responses", post(create))
        .route("/responses", post(create))
        .route("/openai/v1/responses", post(create))
        .with_state(services)
}
