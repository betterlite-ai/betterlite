mod access;
mod connect_params;
mod releases;
mod runtime;
mod sessions;

use std::sync::Arc;

use axum::Router;
use betterlite_core::api::realtime_websocket_route::QueryTemplates;
use tokio_util::sync::CancellationToken;

use self::access::ServerAccess;
use self::releases::ServerReleases;
use self::runtime::{RuntimeError, SessionRuntime};
use self::sessions::ServerSessions;
use super::realtime::production::Routing;
use crate::api::realtime_websocket_route::{RealtimeRouteDeps, realtime_websocket_router};
use crate::app::inference::pre_call::pre_call_step;
use crate::app::pass_through::routes::sockets::AxumSocketServe;
use crate::state::ServerState;

// the three realtime aliases over the server's state; a runtime that cannot build leaves them unregistered and logs why
#[cfg_attr(test, mutants::skip)]
pub(crate) fn routes(state: &Arc<ServerState>) -> Router {
    match route_deps(state) {
        Ok(deps) => realtime_websocket_router(deps),
        Err(error) => {
            tracing::error!(%error, "the realtime websocket route could not be built");
            Router::new()
        }
    }
}

// the route's ports, each built once with the routes and shared by every handshake
#[cfg_attr(test, mutants::skip)]
fn route_deps(state: &Arc<ServerState>) -> Result<RealtimeRouteDeps, RuntimeError> {
    let runtime = SessionRuntime::build(state)?;
    let redactor = Arc::clone(&runtime.redactor);
    Ok(RealtimeRouteDeps {
        sockets: Arc::new(AxumSocketServe),
        access: Arc::new(ServerAccess {
            max_recurse_depth: state.auth_model_patterns.max_recurse_depth,
        }),
        pre_call: pre_call_step(state),
        sessions: Arc::new(ServerSessions {
            state: Arc::clone(state),
            routing: Routing {
                executor: Arc::clone(&state.executor),
            },
            runtime,
        }),
        releases: Arc::new(ServerReleases {
            settlement: state.shared.budget.settlement(),
            logging: Arc::clone(&state.shared.proxy_logging),
        }),
        redactor,
        templates: QueryTemplates::default(),
        cancellation: CancellationToken::new(),
    })
}
