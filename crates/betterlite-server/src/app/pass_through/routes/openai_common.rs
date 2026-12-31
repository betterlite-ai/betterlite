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
use self::guards::{bounded_intake, end_intake, public_identity, refuse_head};
use self::native::{GEMINI, NativeRoutes, PREFIXES, native_methods, other_methods};
use self::sockets::{openai_fallthrough, socket_router};
use super::deps::PassThroughState;
use crate::routes::key_auth::with_key_auth;

// the native files and batches routes sit in the key auth stack mount feeds, so only the methods they serve are mounted here
pub fn mount(router: Router, ps: &PassThroughState) -> Router {
    let common = Arc::new(common_deps(ps));
    let routes = NativeRoutes {
        native: Arc::new(router.clone()),
        openai: Arc::new(openai_fallthrough(Arc::new(socket_routes(ps, common)))),
    };
    let native = native_methods(routes)
        .route_layer(from_fn_with_state(
            Arc::clone(&ps.routes.server),
            public_identity,
        ))
        .route_layer(from_fn(refuse_head));
    router.merge(native)
}

// the key auth stage reads the whole body, so the relays get a key auth stack of their own with the intake deadline started ahead of it; axum takes one handler per path and method, so the /openai_passthrough GET, the methods native /openai paths lack and the Deepgram sockets come from socket_router
pub fn mount_public(router: Router, ps: &PassThroughState) -> Router {
    let common = Arc::new(common_deps(ps));
    let sockets = Arc::new(socket_routes(ps, Arc::clone(&common)));
    let relays = common_routes_router(Arc::clone(&common))
        .merge(openai_router(openai_deps(ps, &common)))
        .merge(nvidia_nim_router(Arc::new(nvidia_deps(ps))));
    let keyed = relays
        .clone()
        .merge(other_methods(&PREFIXES, Arc::new(relays)))
        .merge(socket_router(sockets))
        .route_layer(from_fn(end_intake))
        .route_layer(from_fn_with_state(
            Arc::clone(&ps.routes.server),
            public_identity,
        ))
        .route_layer(from_fn(refuse_head));
    let bounded = with_key_auth(keyed, &ps.routes.server).route_layer(from_fn(bounded_intake));
    // gemini_proxy_route has no user_api_key_auth dependency and checks the key or x-goog-api-key value itself; merged last, its plain fallback stays the router's
    let relay = gemini_router(common);
    let gemini = relay
        .clone()
        .merge(other_methods(&GEMINI, Arc::new(relay)))
        .route_layer(from_fn(bounded_intake))
        .route_layer(from_fn(refuse_head));
    router.merge(bounded).merge(gemini)
}
