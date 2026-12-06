use axum::body::Body;
use axum::extract::Request;
use axum::http::HeaderValue;
use axum::response::Response;
use betterlite_auth::route_match::canonical::RequestRouteSource;
use serde::de::DeserializeOwned;

use crate::passthrough_openai_routes::testing::user_key;

pub fn source(path: &str) -> RequestRouteSource<'_> {
    RequestRouteSource {
        scope: None,
        url_path: path,
    }
}

pub fn request(method: &str, uri: &str) -> Request {
    Request::builder()
        .method(method)
        .uri(uri)
        .body(Body::empty())
        .expect("the test request builds")
}

pub fn authenticated(method: &str, uri: &str) -> Request {
    let mut request = request(method, uri);
    request
        .extensions_mut()
        .insert(user_key().expect("the test key builds"));
    request
}

pub fn upgrade(method: &str, uri: &str) -> Request {
    let mut request = authenticated(method, uri);
    upgrade_headers(&mut request);
    request
}

pub fn upgrade_anonymous(method: &str, uri: &str) -> Request {
    let mut request = request(method, uri);
    upgrade_headers(&mut request);
    request
}

fn upgrade_headers(request: &mut Request) {
    request
        .headers_mut()
        .insert("connection", HeaderValue::from_static("upgrade"));
    request
        .headers_mut()
        .insert("upgrade", HeaderValue::from_static("websocket"));
}

pub async fn body_json<T: DeserializeOwned>(response: Response) -> T {
    let bytes = axum::body::to_bytes(response.into_body(), 1_048_576)
        .await
        .expect("the response body reads");
    serde_json::from_slice(&bytes).expect("the response body parses")
}
