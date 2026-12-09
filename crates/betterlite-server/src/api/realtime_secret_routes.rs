mod body;
mod call;
mod client_secret;
mod dispatch;
mod errors;
mod flow;
mod grants;
mod hooks;
mod response;
mod state;
mod transcription;
mod wire;

#[cfg(test)]
mod tests;

use std::sync::Arc;

use axum::Router;
use axum::routing::post;

use crate::state::ServerState;

use self::hooks::{PassThroughHooks, RealtimeSecretHooks};
use self::state::RouteState;

// create_realtime_client_secret's three aliases
pub(crate) const CLIENT_SECRETS_PATH: &str = "/v1/realtime/client_secrets";
pub(crate) const CLIENT_SECRETS_ALIAS: &str = "/realtime/client_secrets";
pub(crate) const OPENAI_CLIENT_SECRETS_PATH: &str = "/openai/v1/realtime/client_secrets";
// create_realtime_transcription_session's three aliases
pub(crate) const TRANSCRIPTION_SESSIONS_PATH: &str = "/v1/realtime/transcription_sessions";
pub(crate) const TRANSCRIPTION_SESSIONS_ALIAS: &str = "/realtime/transcription_sessions";
pub(crate) const OPENAI_TRANSCRIPTION_SESSIONS_PATH: &str =
    "/openai/v1/realtime/transcription_sessions";

pub(crate) fn mount(server: &Arc<ServerState>) -> Router {
    mount_with_hooks(server, Arc::new(PassThroughHooks))
}

// B8399 swaps its ProxyLogging for the pass-through port once it owns the hook services
pub(crate) fn mount_with_hooks(
    server: &Arc<ServerState>,
    hooks: Arc<dyn RealtimeSecretHooks>,
) -> Router {
    let state = Arc::new(RouteState::new(server, hooks));
    Router::new()
        .route(CLIENT_SECRETS_PATH, post(flow::client_secret_route))
        .route(CLIENT_SECRETS_ALIAS, post(flow::client_secret_route))
        .route(OPENAI_CLIENT_SECRETS_PATH, post(flow::client_secret_route))
        .route(TRANSCRIPTION_SESSIONS_PATH, post(flow::transcription_route))
        .route(
            TRANSCRIPTION_SESSIONS_ALIAS,
            post(flow::transcription_route),
        )
        .route(
            OPENAI_TRANSCRIPTION_SESSIONS_PATH,
            post(flow::transcription_route),
        )
        .with_state(state)
}
