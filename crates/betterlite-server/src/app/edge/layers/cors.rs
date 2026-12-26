use std::collections::BTreeMap;

use axum::extract::{Request, State};
use axum::http::{HeaderMap, HeaderValue, Method, StatusCode, header};
use axum::middleware::Next;
use axum::response::{IntoResponse as _, Response};
use betterlite_server_ops::app_setup::cors::{LITELLM_UI_ALLOW_HEADERS, cors_config, cors_layer};
use tower::{Layer as _, Service as _, ServiceExt as _};
use tower_http::cors::CorsLayer;

const PRIVATE_NETWORK: &str = "access-control-request-private-network";
const PREFLIGHT_VARY: &str = "Origin, Access-Control-Request-Method, Access-Control-Request-Headers, Access-Control-Request-Private-Network";
const METHODS: &str = "DELETE, GET, HEAD, OPTIONS, PATCH, POST, PUT, QUERY";

pub(crate) fn settings(env: &BTreeMap<String, String>) -> CorsLayer {
    let config = cors_config(
        env.get("LITELLM_CORS_ORIGINS").map(String::as_str),
        env.get("LITELLM_CORS_ALLOW_CREDENTIALS")
            .map(String::as_str),
    );
    cors_layer(&config).vary([])
}

pub(crate) async fn apply(
    State(layer): State<CorsLayer>,
    mut request: Request,
    next: Next,
) -> Response {
    if !request.headers().contains_key(header::ORIGIN) {
        let mut response = next.run(request).await;
        vary_origin(response.headers_mut());
        return response;
    }
    if request.method() == Method::OPTIONS
        && let Some(method) = request
            .headers()
            .get(header::ACCESS_CONTROL_REQUEST_METHOD)
            .cloned()
    {
        let private = request.headers().contains_key(PRIVATE_NETWORK);
        let preflight_response = layer.layer(next).call(request);
        let Ok(answer) = preflight_response.await;
        return preflight(answer.into_parts().0.headers, &method, private);
    }
    // Tower treats every OPTIONS as preflight. Restore the actual method before routing.
    let serving = if request.method() == Method::OPTIONS {
        *request.method_mut() = Method::GET;
        let restored = next.map_request(|mut original: Request| {
            *original.method_mut() = Method::OPTIONS;
            original
        });
        layer.layer(restored).call(request)
    } else {
        layer.layer(next).call(request)
    };
    let Ok(mut response) = serving.await;
    let headers = response.headers_mut();
    vary_origin(headers);
    if let Ok(exposed) = HeaderValue::from_str(&LITELLM_UI_ALLOW_HEADERS.join(", ")) {
        headers.insert(header::ACCESS_CONTROL_EXPOSE_HEADERS, exposed);
    }
    response
}

fn vary_origin(headers: &mut HeaderMap) {
    let mut values = Vec::new();
    for value in headers.get_all(header::VARY) {
        values.extend_from_slice(value.as_bytes());
        values.extend_from_slice(b", ");
    }
    values.extend_from_slice(b"Origin");
    if let Ok(vary) = HeaderValue::from_bytes(&values) {
        headers.insert(header::VARY, vary);
    }
}

fn preflight(mut headers: HeaderMap, method: &HeaderValue, private: bool) -> Response {
    headers.insert(header::VARY, HeaderValue::from_static(PREFLIGHT_VARY));
    headers.insert(
        header::ACCESS_CONTROL_ALLOW_METHODS,
        HeaderValue::from_static(METHODS),
    );
    let mut refused = Vec::new();
    if !headers.contains_key(header::ACCESS_CONTROL_ALLOW_ORIGIN) {
        refused.push("origin");
    }
    if !METHODS.split(", ").any(|allowed| method == allowed) {
        refused.push("method");
    }
    if private {
        refused.push("private-network");
    }
    if refused.is_empty() {
        (headers, "OK").into_response()
    } else {
        (
            StatusCode::BAD_REQUEST,
            headers,
            format!("Disallowed CORS {}", refused.join(", ")),
        )
            .into_response()
    }
}
