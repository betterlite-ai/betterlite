use std::sync::Arc;

use axum::{Router, routing::get};

use super::responses;
use crate::api::responses_ws_auth::{
    ALIAS, PATH,
    live::{gateway, upgrade},
};
use crate::app::inference::pre_call::pre_call_step;
use crate::state::ServerState;

pub(crate) fn routes(state: &Arc<ServerState>) -> Router {
    let services = gateway(state, pre_call_step(state), responses::routes(state));
    Router::new()
        .route(PATH, get(upgrade))
        .route(ALIAS, get(upgrade))
        .with_state(services)
}
