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
use betterlite_server_passthrough::passthrough_nvidia_relay::{NvidiaRouteDeps, nvidia_nim_router};
use betterlite_server_passthrough::passthrough_openai_routes::router::openai_router;

use self::deps::{common_deps, nvidia_deps, openai_deps, socket_routes};
use self::guards::{bounded_intake, end_intake, public_identity, refuse_head};
use self::native::{Fallthroughs, GEMINI, KEYED, Side, provider_paths};
use self::nvidia::nvidia_fallthrough;
use self::sockets::{SocketRoutes, openai_fallthrough, socket_router, upgrade_first};
use super::deps::PassThroughState;

// every keyed route sits in the application's key auth stack, so its sockets share the one socket port of ps, and route_match starts their intake deadline from pass_through::INTAKE_ROUTES
pub fn mount(router: Router, ps: &PassThroughState) -> Router {
    let common = Arc::new(common_deps(ps));
    let sockets = Arc::new(socket_routes(ps, Arc::clone(&common)));
    let nvidia = Arc::new(nvidia_deps(ps));
    let relays = common_routes_router(Arc::clone(&common))
        .merge(openai_router(openai_deps(ps, &common)))
        .merge(nvidia_nim_router(Arc::clone(&nvidia)));
    let application = Arc::new(router.clone());
    let upgrades = Arc::new(openai_fallthrough(Arc::clone(&sockets)));
    // route_layer panics on a router without routes
    let native = if router.has_routes() {
        router.route_layer(from_fn_with_state(upgrades, upgrade_first))
    } else {
        router
    };
    let keyed = keyed_routes(&application, relays, sockets, nvidia)
        .route_layer(from_fn(end_intake))
        .route_layer(from_fn_with_state(
            Arc::clone(&ps.routes.server),
            public_identity,
        ))
        .route_layer(from_fn(refuse_head));
    native.merge(keyed)
}

// FastAPI's files and batches routers come before the provider pass-throughs, and axum takes one handler per path and method, so the /openai_passthrough GET, the methods native /openai paths lack and the Deepgram sockets come from socket_router
pub fn keyed_routes(
    application: &Arc<Router>,
    relays: Router,
    sockets: Arc<SocketRoutes>,
    nvidia: Arc<NvidiaRouteDeps>,
) -> Router {
    let fallthroughs = Fallthroughs {
        openai: Arc::new(openai_fallthrough(Arc::clone(&sockets))),
        nvidia: Arc::new(nvidia_fallthrough(nvidia)),
    };
    let relay_set = Arc::new(relays.clone());
    let providers = KEYED.into_iter().chain(GEMINI);
    let paths = provider_paths(Side::Native(application), providers, Some(&fallthroughs)).merge(
        provider_paths(Side::Relay(&relay_set), KEYED, Some(&fallthroughs)),
    );
    paths.merge(relays).merge(socket_router(sockets))
}

// Gemini checks the query key or x-goog-api-key itself, so only its relay needs a separate intake deadline.
pub fn mount_public(router: Router, ps: &PassThroughState) -> Router {
    let relay = gemini_router(Arc::new(common_deps(ps)))
        .route_layer(from_fn(bounded_intake))
        .route_layer(from_fn(refuse_head));
    let paths = provider_paths(Side::Relay(&Arc::new(relay.clone())), GEMINI, None);
    router.merge(relay).merge(paths)
}
