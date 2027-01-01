use std::sync::Arc;

use axum::Router;
use axum::routing::post;
use tokio::sync::OnceCell;

use crate::api::responses_read_routes::state::ResponsesReadState;
use crate::api::responses_routes::blocked::FailureReporter;
use crate::api::responses_routes::handler::{CreateState, create};
use crate::app::inference::prompt_runtime::pre_call::prompt_step;
use crate::app::inference::route_ports::responses::ResponsesGenerator;
use crate::state::ServerState;

pub(crate) fn routes(state: &Arc<ServerState>) -> Router {
    let read = ResponsesReadState::from_server(state);
    let services = Arc::new(CreateState {
        pre_call: prompt_step(state),
        server: Arc::clone(state),
        read,
        guardrail: None,
        failure: Some(Arc::new(FailureReporter)),
        chat: state.chat_calls(),
        cache: Arc::new(OnceCell::new()),
        failures: Arc::new(OnceCell::new()),
        generator: Arc::new(ResponsesGenerator {
            server: Arc::clone(state),
        }),
    });
    Router::new()
        .route("/v1/responses", post(create))
        .route("/responses", post(create))
        .route("/openai/v1/responses", post(create))
        .with_state(services)
}
