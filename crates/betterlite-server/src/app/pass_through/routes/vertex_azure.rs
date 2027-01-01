mod azure_deps;
mod azure_router;
mod caller_keys;
mod live;
mod loader;
mod native;
mod relay;
mod rewrite;
mod vertex_deps;

mod tests;

use std::sync::Arc;

use axum::Router;
use axum::extract::{MatchedPath, Request, State};
use axum::http::{Uri, header};
use axum::middleware::{Next, from_fn_with_state};
use axum::response::{IntoResponse as _, Response};
use axum::routing::any;
use betterlite_auth::resolved_key::auth::UserAPIKeyAuth;
use betterlite_auth::route_match::canonical::decoded_route_path;
use betterlite_server_passthrough::passthrough_vertex_live::LIVE_ENDPOINT;
use tower::ServiceExt as _;

use self::azure_deps::azure_router;
use self::live::live_router;
use self::vertex_deps::vertex_deps;
use super::deps::PassThroughState;
use crate::api::vector_file_routes::failure::detail_response;
use crate::app::pass_through::IntakeDone;
use crate::app::pass_through::ports::vertex::RelayAdapter;
use crate::auth::failures::stage_failure_response;
use crate::state::ServerState;
use crate::vertex_passthrough_routes::vertex_routes_router;
use crate::virtual_key_auth::authorize;

// LiteLLM includes the batch and file routers ahead of the pass-through router, so /{provider}/v1/... still reaches them under these prefixes
const PREFIXES: [&str; 5] = ["/vertex_ai", "/vertex-ai", "/azure", "/azure_ai", "/milvus"];
const COLLECTIONS: [&str; 2] = ["/v1/batches", "/v1/files"];
const METHODS: &[&str] = &["GET", "POST", "PUT", "DELETE", "PATCH"];

// Admission must use the matched template so other routes under the same prefix keep their own policy.
pub(crate) fn methods(path: &MatchedPath) -> Option<&'static [&'static str]> {
    let pattern = path.as_str();
    if matches!(pattern, LIVE_ENDPOINT | "/vertex_ai/discovery/{*endpoint}") {
        return Some(METHODS);
    }
    let prefix = pattern.strip_suffix("/{*endpoint}").or_else(|| {
        COLLECTIONS
            .into_iter()
            .find_map(|tail| pattern.strip_suffix(tail))
    })?;
    PREFIXES.contains(&prefix).then_some(METHODS)
}

// router already holds the /{provider}/v1 batch and file routes the catch-all routes would shadow
pub fn mount(router: Router, ps: &PassThroughState) -> Router {
    let relay = Arc::<RelayAdapter>::clone(&ps.ports.relay);
    let families = vertex_routes_router(vertex_deps(ps, relay)).merge(azure_router(ps));
    let mut mounted = families.clone().merge(live_router(ps, families.clone()));
    // a collection path gets a route without a capture, since a second match appends its captures and Path<String> refuses two
    for prefix in PREFIXES {
        for collection in COLLECTIONS {
            let path = format!("{prefix}{collection}");
            let target = families.clone();
            mounted = mounted.route(&path, any(move |request| rerouted(target, request)));
        }
    }
    let front = (router.clone(), Arc::clone(&ps.routes.server));
    // The edge mapper replaces default method fallbacks and would advertise Axum's implicit HEAD.
    let pass_through = mounted
        .route_layer(from_fn_with_state(front, family_front))
        .method_not_allowed_fallback(refused);
    router.merge(pass_through)
}

// FastAPI declares the five methods without HEAD, and axum's GET would answer it
async fn family_front(
    State((provider, server)): State<(Router, Arc<ServerState>)>,
    mut request: Request,
    next: Next,
) -> Response {
    if !METHODS.contains(&request.method().as_str()) {
        return refused(request.uri().clone()).await;
    }
    let Some(route) = decoded_route_path(request.uri().path()) else {
        return detail_response(404, "Not Found");
    };
    if let Some(IntakeDone(done)) = request.extensions_mut().remove::<IntakeDone>() {
        // Configured public routes skip the outer key check. Resolve their public principal while the upload is still bounded.
        if request.extensions().get::<UserAPIKeyAuth>().is_none() {
            let master = server.config.general_settings.master_key.clone();
            request =
                match Box::pin(authorize(server, master, request, stage_failure_response)).await {
                    Ok(authorized) => authorized,
                    Err(denial) => return *denial.response,
                };
        }
        done.notify_one();
    }
    if let Some(target) = native::resolve(&route)
        && target.methods.contains(&request.method().as_str())
    {
        if target.prepare(&mut request).is_none() {
            return detail_response(404, "Not Found");
        }
        return rerouted(provider, request).await;
    }
    next.run(request).await
}

pub(crate) fn allow_header(route: &str, methods: &[&str]) -> String {
    native::resolve(route)
        .and_then(|target| target.methods.first())
        .map_or_else(|| methods.join(", "), |method| (*method).to_owned())
}

async fn refused(uri: Uri) -> Response {
    let Some(route) = decoded_route_path(uri.path()) else {
        return detail_response(404, "Not Found");
    };
    let allow = allow_header(&route, METHODS);
    (
        [(header::ALLOW, allow)],
        detail_response(405, "Method Not Allowed"),
    )
        .into_response()
}

// the inner router appends its template to a MatchedPath it finds, so the outer one goes first
async fn rerouted(target: Router, mut request: Request) -> Response {
    request.extensions_mut().remove::<MatchedPath>();
    target
        .oneshot(request)
        .await
        .unwrap_or_else(|never| match never {})
}
