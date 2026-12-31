pub mod deps;
pub mod factory;
pub mod nvidia;
pub mod sockets;

mod tests;

use std::sync::Arc;

use axum::Router;
use betterlite_server_passthrough::passthrough_common_routes::router::{
    common_routes_router, gemini_router,
};
use betterlite_server_passthrough::passthrough_nvidia_relay::nvidia_nim_router;
use betterlite_server_passthrough::passthrough_openai_routes::router::openai_router;

use self::deps::{common_deps, nvidia_deps, openai_deps, socket_routes};
use self::sockets::socket_router;
use super::deps::PassThroughState;

// axum takes one GET per path, so the /openai_passthrough GET and the Deepgram sockets come from socket_router
pub fn mount(router: Router, ps: &PassThroughState) -> Router {
    let common = Arc::new(common_deps(ps));
    router
        .merge(common_routes_router(Arc::clone(&common)))
        .merge(openai_router(openai_deps(ps, &common)))
        .merge(nvidia_nim_router(Arc::new(nvidia_deps(ps))))
        .merge(socket_router(Arc::new(socket_routes(ps, common))))
}

pub fn mount_public(router: Router, ps: &PassThroughState) -> Router {
    // gemini_proxy_route has no user_api_key_auth dependency and checks the key or x-goog-api-key value itself
    router.merge(gemini_router(Arc::new(common_deps(ps))))
}
