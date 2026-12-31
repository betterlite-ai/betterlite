pub mod deps;
pub mod factory;
pub mod guards;
pub mod native;
pub mod nvidia;
pub mod sockets;

mod tests;

use std::sync::Arc;

use axum::Router;
use axum::extract::{Request, State};
use axum::http::Uri;
use axum::middleware::{Next, from_fn, from_fn_with_state};
use axum::response::Response;
use betterlite_auth::route_match::canonical::decoded_route_path;
use betterlite_server_passthrough::passthrough_common_routes::router::{
    common_routes_router, gemini_router,
};
use betterlite_server_passthrough::passthrough_nvidia_relay::{NvidiaRouteDeps, nvidia_nim_router};
use betterlite_server_passthrough::passthrough_openai_routes::router::openai_router;
use percent_encoding::{AsciiSet, NON_ALPHANUMERIC, utf8_percent_encode};

use self::deps::{common_deps, nvidia_deps, openai_deps, socket_routes};
use self::guards::{bounded_intake, end_intake, public_identity, refuse_head};
use self::native::{Fallthroughs, GEMINI, KEYED, Side, forward, is_native_route, provider_paths};
use self::nvidia::nvidia_fallthrough;
use self::sockets::{SocketRoutes, openai_fallthrough, socket_router};
use super::deps::PassThroughState;

const SEGMENT: &AsciiSet = &NON_ALPHANUMERIC
    .remove(b'/')
    .remove(b'-')
    .remove(b'.')
    .remove(b'_')
    .remove(b'~');

// every keyed route sits in the application's key auth stack, so its sockets share the one socket port of ps, and route_match starts their intake deadline from pass_through::INTAKE_ROUTES
pub fn mount(router: Router, ps: &PassThroughState) -> Router {
    let common = Arc::new(common_deps(ps));
    let sockets = Arc::new(socket_routes(ps, Arc::clone(&common)));
    let nvidia = Arc::new(nvidia_deps(ps));
    let relays = common_routes_router(Arc::clone(&common))
        .merge(openai_router(openai_deps(ps, &common)))
        .merge(nvidia_nim_router(Arc::clone(&nvidia)));
    let application = Arc::new(router.clone());
    let keyed = keyed_routes(&application, relays, sockets, nvidia)
        .route_layer(from_fn(end_intake))
        .route_layer(from_fn_with_state(
            Arc::clone(&ps.routes.server),
            public_identity,
        ))
        .route_layer(from_fn(refuse_head));
    router.merge(keyed)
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
    let paths = provider_paths(Side::Native(application), providers, &fallthroughs).merge(
        provider_paths(Side::Relay(&relay_set), KEYED, &fallthroughs),
    );
    let decoded = relays.route_layer(from_fn_with_state(Arc::new(paths.clone()), decoded_native));
    paths.merge(decoded).merge(socket_router(sockets))
}

// Starlette matches the decoded path while axum matches the raw one, so a relay gets a files or batches path whose fixed segments are spelled with percent escapes, and it goes back to the paths its decoded spelling names
async fn decoded_native(
    State(paths): State<Arc<Router>>,
    mut request: Request,
    next: Next,
) -> Response {
    let decoded = decoded_route_path(request.uri().path());
    let Some(route) = decoded.filter(|route| is_native_route(route)) else {
        return next.run(request).await;
    };
    let mut target = utf8_percent_encode(&route, SEGMENT).to_string();
    if let Some(query) = request.uri().query() {
        target.push('?');
        target.push_str(query);
    }
    let Ok(uri) = Uri::try_from(target) else {
        return next.run(request).await;
    };
    *request.uri_mut() = uri;
    forward(State(paths), request).await
}

// gemini_proxy_route has no user_api_key_auth dependency and checks the key or x-goog-api-key value itself, so it reads its body under a deadline of its own; merged last, its plain fallback stays the router's
pub fn mount_public(router: Router, ps: &PassThroughState) -> Router {
    let relay = gemini_router(Arc::new(common_deps(ps)));
    let gemini_relay = Arc::new(relay.clone());
    // Gemini's relay reads its endpoint as the one path parameter, so no fall-through route serves its paths
    let unowned = Fallthroughs {
        openai: Arc::new(Router::new()),
        nvidia: Arc::new(Router::new()),
    };
    let gemini = relay
        .merge(provider_paths(Side::Relay(&gemini_relay), GEMINI, &unowned))
        .route_layer(from_fn(bounded_intake))
        .route_layer(from_fn(refuse_head));
    router.merge(gemini)
}
