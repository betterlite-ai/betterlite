use axum::Router;
use axum::extract::{MatchedPath, Request, State};
use axum::http::{Method, Uri, header::ALLOW};
use axum::middleware::{Next, from_fn_with_state};
use axum::response::{IntoResponse as _, Response};
use axum::routing::{MethodFilter, on};
use betterlite_auth::route_match::canonical::decoded_route_path;
use tower::ServiceExt as _;

use crate::api::vector_file_routes::failure::detail_response;

const ROOTS: [&str; 3] = ["/vllm/", "/gigachat/", "/watsonx/"];
const LISTED_METHODS: &str = "GET, POST, PUT, DELETE, PATCH";

pub(super) fn merge(native: Router, providers: Router) -> Router {
    // Both create handlers extract a single provider, so collection paths must not capture an endpoint too.
    let read_create = MethodFilter::GET.or(MethodFilter::POST);
    let other = MethodFilter::PUT
        .or(MethodFilter::DELETE)
        .or(MethodFilter::PATCH);
    let collection = on(read_create, dispatch)
        .with_state(native.clone())
        .merge(on(other, dispatch).with_state(providers.clone()));
    let mut routes = providers.route_layer(from_fn_with_state(native.clone(), native_items));
    for root in ROOTS {
        routes = routes
            .route(&format!("{root}v1/batches"), collection.clone())
            .route(&format!("{root}v1/files"), collection.clone());
    }
    // Keep the edge's generic method fallback from advertising axum's implicit HEAD.
    native.merge(routes.method_not_allowed_fallback(|uri: Uri| async move {
        refusal(&decoded_route_path(uri.path()).unwrap_or_default())
    }))
}

async fn dispatch(State(router): State<Router>, mut request: Request) -> Response {
    // This is a new match on the same URI, not a nested path to append to the first match.
    request.extensions_mut().remove::<MatchedPath>();
    let Ok(response) = router.oneshot(request).await;
    response
}

#[derive(Clone, Copy)]
enum Overlap<'route> {
    Collection,
    File(&'route str),
    Batch(&'route str),
}

// Starlette matches the decoded path, so an escaped name or separator still reaches the native route.
fn overlap(route: &str) -> Option<Overlap<'_>> {
    let endpoint = ROOTS.iter().find_map(|root| route.strip_prefix(root))?;
    let resource = endpoint.strip_prefix("v1/")?;
    match resource.split_once('/') {
        None if matches!(resource, "files" | "batches") => Some(Overlap::Collection),
        Some(("files", id)) => Some(Overlap::File(id)),
        Some(("batches", id)) => Some(Overlap::Batch(id)),
        Some(_) | None => None,
    }
}

fn native_serves(found: Overlap<'_>, method: &Method) -> bool {
    match found {
        // A create handler would read the catch-all's endpoint capture as a second provider.
        Overlap::Collection => *method == Method::GET,
        // An empty id gets the native router's answer, the same one /v1/files/ gets.
        Overlap::File(_) => matches!(*method, Method::GET | Method::DELETE),
        Overlap::Batch(id) => {
            *method == Method::GET || (*method == Method::POST && id.ends_with("/cancel"))
        }
    }
}

async fn native_items(state: State<Router>, mut request: Request, next: Next) -> Response {
    let Some(route) = decoded_route_path(request.uri().path()) else {
        return next.run(request).await;
    };
    let served = overlap(&route).filter(|found| native_serves(*found, request.method()));
    let Some(found) = served else {
        return next.run(request).await;
    };
    // Without a rebuilt URI the native router still answers, so an overlap never reaches the provider.
    if let Some(uri) = native_uri(&route, found, request.uri()) {
        *request.uri_mut() = uri;
    }
    dispatch(state, request).await
}

// An escaped name or separator would not match the native pattern, so only that prefix goes back decoded.
fn native_uri(route: &str, found: Overlap<'_>, original: &Uri) -> Option<Uri> {
    let prefix = match found {
        Overlap::Collection => route,
        Overlap::File(id) | Overlap::Batch(id) => route.strip_suffix(id)?,
    };
    // The id and query keep the client's escaping, so axum decodes the id once and the URI never grows.
    let mut tail = original.path();
    for _ in prefix.bytes() {
        tail = match tail.strip_prefix('%') {
            Some(escaped) => escaped.get(2..)?,
            None => tail.get(1..)?,
        };
    }
    let mut target = format!("{prefix}{tail}");
    if let Some(text) = original.query() {
        target.push('?');
        target.push_str(text);
    }
    Uri::try_from(target).ok()
}

// FastAPI checks the method before resolving the route's key dependency.
pub(crate) fn method_error(route: &str, request: &Request) -> Option<Response> {
    if matches!(
        *request.method(),
        Method::GET | Method::POST | Method::PUT | Method::DELETE | Method::PATCH
    ) {
        return None;
    }
    let pattern = request.extensions().get::<MatchedPath>()?.as_str();
    ROOTS
        .iter()
        .any(|root| pattern.starts_with(root))
        .then(|| refusal(route))
}

fn refusal(route: &str) -> Response {
    // Starlette reports the first partial match, even when later routes accept other methods.
    let allow = match overlap(route) {
        Some(Overlap::Collection) => "POST",
        Some(Overlap::Batch(_) | Overlap::File(_)) => "GET",
        None => LISTED_METHODS,
    };
    ([(ALLOW, allow)], detail_response(405, "Method Not Allowed")).into_response()
}
