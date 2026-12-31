use axum::Router;
use axum::extract::{MatchedPath, Request, State};
use axum::http::{Method, Uri, header::ALLOW};
use axum::middleware::{Next, from_fn_with_state};
use axum::response::{IntoResponse as _, Response};
use axum::routing::{MethodFilter, on};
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
    native.merge(routes.method_not_allowed_fallback(|uri: Uri| async move { refusal(uri.path()) }))
}

async fn dispatch(State(router): State<Router>, mut request: Request) -> Response {
    // This is a new match on the same URI, not a nested path to append to the first match.
    request.extensions_mut().remove::<MatchedPath>();
    let Ok(response) = router.oneshot(request).await;
    response
}

enum Overlap<'path> {
    Collection,
    File,
    Batch(&'path str),
}

fn overlap(path: &str) -> Option<Overlap<'_>> {
    let endpoint = ROOTS.iter().find_map(|root| path.strip_prefix(root))?;
    let resource = endpoint.strip_prefix("v1/")?;
    match resource.split_once('/') {
        None if matches!(resource, "files" | "batches") => Some(Overlap::Collection),
        Some(("files", id)) if !id.is_empty() => Some(Overlap::File),
        Some(("batches", id)) if !id.is_empty() => Some(Overlap::Batch(id)),
        Some(_) | None => None,
    }
}

async fn native_items(state: State<Router>, request: Request, next: Next) -> Response {
    let serves = match overlap(request.uri().path()) {
        Some(Overlap::File) => matches!(*request.method(), Method::GET | Method::DELETE),
        Some(Overlap::Batch(id)) => {
            request.method() == Method::GET
                || (request.method() == Method::POST && id.ends_with("/cancel"))
        }
        Some(Overlap::Collection) | None => false,
    };
    if serves {
        return dispatch(state, request).await;
    }
    next.run(request).await
}

// FastAPI checks the method before resolving the route's key dependency.
pub(crate) fn method_error(request: &Request) -> Option<Response> {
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
        .then(|| refusal(request.uri().path()))
}

fn refusal(path: &str) -> Response {
    // Starlette reports the first partial match, even when later routes accept other methods.
    let allow = match overlap(path) {
        Some(Overlap::Collection) => "POST",
        Some(Overlap::Batch(_) | Overlap::File) => "GET",
        None => LISTED_METHODS,
    };
    ([(ALLOW, allow)], detail_response(405, "Method Not Allowed")).into_response()
}
