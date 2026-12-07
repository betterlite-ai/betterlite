use axum::Router;
use axum::body::{Body, to_bytes};
use axum::extract::Request;
use axum::http::HeaderValue;
use axum::response::Response;
use serde::de::DeserializeOwned;
use tower::ServiceExt as _;

use crate::passthrough_openai_routes::tests::testing::user_key;

pub(crate) fn request(method: &str, uri: &str) -> Request {
    Request::builder()
        .method(method)
        .uri(uri)
        .body(Body::empty())
        .expect("the test request builds")
}

pub(crate) fn authenticated(method: &str, uri: &str) -> Request {
    let mut request = request(method, uri);
    request
        .extensions_mut()
        .insert(user_key().expect("the test key builds"));
    request
}

pub(crate) fn with_body(request: Request, body: &'static str) -> Request {
    let (parts, _) = request.into_parts();
    Request::from_parts(parts, Body::from(body))
}

pub(crate) fn with_header(
    mut request: Request,
    name: &'static str,
    value: &'static str,
) -> Request {
    request
        .headers_mut()
        .insert(name, HeaderValue::from_static(value));
    request
}

pub(crate) async fn send(router: Router, request: Request) -> Response {
    router.oneshot(request).await.expect("the router answers")
}

pub(crate) async fn body_json<T>(response: Response) -> T
where
    T: DeserializeOwned,
{
    let bytes = to_bytes(response.into_body(), 0x0010_0000)
        .await
        .expect("the response body reads");
    serde_json::from_slice(&bytes).expect("the response body parses")
}
