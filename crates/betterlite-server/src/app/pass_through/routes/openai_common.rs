pub mod deps;
pub mod factory;
pub mod guards;
pub mod native;
pub mod nvidia;
pub mod sockets;

mod tests;

use std::sync::Arc;

use axum::Router;
use axum::middleware::{from_fn, from_fn_with_state};
use betterlite_server_passthrough::passthrough_common_routes::router::{
    common_routes_router, gemini_router,
};
use betterlite_server_passthrough::passthrough_nvidia_relay::nvidia_nim_router;
use betterlite_server_passthrough::passthrough_openai_routes::router::openai_router;

use self::deps::{common_deps, nvidia_deps, openai_deps, socket_routes};
use self::guards::{bounded_intake, public_identity, refuse_head};
use self::native::{NativeRoutes, native_router};
use self::sockets::socket_router;
use super::deps::PassThroughState;

// axum takes one handler per path and method, so the /openai_passthrough GET, the methods native /openai paths lack and the Deepgram sockets come from socket_router
pub fn mount(router: Router, ps: &PassThroughState) -> Router {
    let common = Arc::new(common_deps(ps));
    let public_routes = Arc::new(ps.config.sections.auth_route_patterns.public_routes.clone());
    let sockets = Arc::new(socket_routes(ps, Arc::clone(&common)));
    let native = NativeRoutes {
        native: router.clone(),
        sockets: Arc::clone(&sockets),
    };
    let mounted = common_routes_router(Arc::clone(&common))
        .merge(openai_router(openai_deps(ps, &common)))
        .merge(nvidia_nim_router(Arc::new(nvidia_deps(ps))))
        .merge(socket_router(sockets))
        .merge(native_router(Arc::new(native)))
        .route_layer(from_fn_with_state(public_routes, public_identity))
        .route_layer(from_fn(refuse_head));
    router.merge(mounted)
}

pub fn mount_public(router: Router, ps: &PassThroughState) -> Router {
    // gemini_proxy_route has no user_api_key_auth dependency and checks the key or x-goog-api-key value itself
    let gemini = gemini_router(Arc::new(common_deps(ps)))
        .route_layer(from_fn(bounded_intake))
        .route_layer(from_fn(refuse_head));
    router.merge(gemini)
}
