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
use self::native::{NativeRoutes, gemini_native, gemini_others, with_native_routes};
use self::sockets::socket_router;
use super::deps::PassThroughState;

// axum takes one handler per path and method, so the /openai_passthrough GET, the methods native /openai paths lack and the Deepgram sockets come from socket_router
pub fn mount(router: Router, ps: &PassThroughState) -> Router {
    let common = Arc::new(common_deps(ps));
    let sockets = Arc::new(socket_routes(ps, Arc::clone(&common)));
    let relays = common_routes_router(Arc::clone(&common))
        .merge(openai_router(openai_deps(ps, &common)))
        .merge(nvidia_nim_router(Arc::new(nvidia_deps(ps))));
    let native = Arc::new(router.clone());
    let routes = NativeRoutes {
        native: Arc::clone(&native),
        relays: Arc::new(relays),
    };
    let mounted = with_native_routes(routes)
        .merge(gemini_native(native))
        .merge(socket_router(sockets))
        .route_layer(from_fn_with_state(
            Arc::clone(&ps.routes.server),
            public_identity,
        ))
        .route_layer(from_fn(refuse_head));
    router.merge(mounted)
}

pub fn mount_public(router: Router, ps: &PassThroughState) -> Router {
    // gemini_proxy_route has no user_api_key_auth dependency and checks the key or x-goog-api-key value itself
    let relay = gemini_router(Arc::new(common_deps(ps)));
    let gemini = relay
        .clone()
        .merge(gemini_others(Arc::new(relay)))
        .route_layer(from_fn(bounded_intake))
        .route_layer(from_fn(refuse_head));
    router.merge(gemini)
}
