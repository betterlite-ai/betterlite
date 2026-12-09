use std::sync::Arc;

use axum::Router;
use axum::body::Body;
use axum::extract::State;
use axum::http::header::{CONTENT_TYPE, HOST};
use axum::http::{HeaderValue, Request, StatusCode};
use axum::response::{IntoResponse as _, Response};
use axum::routing::post;
use betterlite_core::api::request_intake::input::RequestFacts;
use indexmap::IndexMap;

use crate::auth::body_buffering::{BufferError, read_body};
use crate::auth::failures::{body_too_large_response, unreadable_body_response};
use crate::error_body::denial_response;

use super::auth;
use super::data::RealtimeCallsData;
use super::error::RealtimeFailure;
use super::hook_error::hook_failure;
use super::ports::{RealtimeCallsExchange, RealtimeCallsServices, UpstreamAnswer};

const DEFAULT_MEDIA_TYPE: &str = "application/sdp";
const TEXT_CHARSET_SUFFIX: &str = "; charset=utf-8";

// The three aliases proxy_server.py registers on one handler.
pub(crate) fn router(services: Arc<RealtimeCallsServices>) -> Router {
    Router::new()
        .route("/v1/realtime/calls", post(calls))
        .route("/realtime/calls", post(calls))
        .route("/openai/v1/realtime/calls", post(calls))
        .with_state(services)
}

// proxy_realtime_calls: decrypt, read the bounded body, route the token payload, then enrich, hook, route and call.
async fn calls(
    State(services): State<Arc<RealtimeCallsServices>>,
    request: Request<Body>,
) -> Response {
    let now = (services.now)();
    let limit = (services.body_limit)(&request);
    let facts = request_facts(&request, now);
    let decrypted = match auth::decrypt(request.headers(), services.signing_key.as_ref()) {
        Ok(token) => token,
        Err(rejection) => return rejection.response(),
    };
    let (parts, body) = request.into_parts();
    let sdp_body = match read_body(body, limit).await {
        Ok(bytes) => bytes,
        Err(BufferError::TooLarge { observed }) => return body_too_large_response(observed, limit),
        Err(BufferError::Unreadable(_error)) => return unreadable_body_response(),
    };
    // time.time() is read at the expiry check, after the body read, not when the request arrived.
    let checked_at = (services.now)();
    let prepared = match auth::prepare(&decrypted, parts.uri.query(), sdp_body, checked_at) {
        Ok(prepared) => prepared,
        Err(rejection) => return rejection.response(),
    };
    let mut data = prepared.data;
    match services
        .enrich
        .enrich(data.fields.clone(), &facts, &prepared.principal)
        .await
    {
        Ok(fields) => data.fields = fields,
        Err(failure) => return failed(&services, &data, failure).await,
    }
    match services.hooks.pre_call(data.clone()).await {
        Ok(updated) => data = updated,
        Err(error) => return failed(&services, &data, hook_failure(&error)).await,
    }
    let model = match data.text_field("model") {
        Ok(model) => model.to_owned(),
        Err(failure) => return failed(&services, &data, failure).await,
    };
    let routed = match services.routing.route(&model).await {
        Ok(routed) => routed,
        Err(failure) => return failed(&services, &data, failure).await,
    };
    let exchange = RealtimeCallsExchange {
        data: &data,
        routed: &routed,
    };
    match services.dispatch.exchange(exchange).await {
        Ok(answer) => answered(answer),
        Err(failure) => failed(&services, &data, failure).await,
    }
}

// The except block: the failure hook sees the data as it stood when the exception was raised.
async fn failed(
    services: &RealtimeCallsServices,
    data: &RealtimeCallsData,
    failure: RealtimeFailure,
) -> Response {
    services.hooks.post_call_failure(data, &failure).await;
    denial_response(&failure.proxy_exception())
}

// Response(content=upstream_resp.content, status_code=..., media_type=headers.get("content-type", "application/sdp")).
fn answered(answer: UpstreamAnswer) -> Response {
    let status = StatusCode::from_u16(answer.status).unwrap_or(StatusCode::INTERNAL_SERVER_ERROR);
    let media_type = media_type(answer.content_type.as_deref());
    let mut response = Response::new(Body::from(answer.body));
    *response.status_mut() = status;
    let header = HeaderValue::from_str(&media_type)
        .unwrap_or_else(|_error| HeaderValue::from_static(DEFAULT_MEDIA_TYPE));
    response.headers_mut().insert(CONTENT_TYPE, header);
    response
}

// Starlette appends the charset to a text media type that names none.
fn media_type(upstream: Option<&str>) -> String {
    let value = upstream.unwrap_or(DEFAULT_MEDIA_TYPE);
    let is_text = value.starts_with("text/");
    let has_charset = value.to_ascii_lowercase().contains("charset=");
    if is_text && !has_charset {
        format!("{value}{TEXT_CHARSET_SUFFIX}")
    } else {
        value.to_owned()
    }
}

// The request facts B1103 reads off the HTTP request, built before the body is consumed.
fn request_facts(request: &Request<Body>, now: f64) -> RequestFacts {
    let host = request
        .headers()
        .get(HOST)
        .and_then(|value| value.to_str().ok())
        .unwrap_or("localhost");
    let path_and_query = request
        .uri()
        .path_and_query()
        .map_or_else(|| request.uri().path().to_owned(), ToString::to_string);
    let query = request.uri().query().map_or_else(Vec::new, |text| {
        form_urlencoded::parse(text.as_bytes())
            .map(|(name, value)| (name.into_owned(), value.into_owned()))
            .collect()
    });
    let mut headers = IndexMap::new();
    for (name, value) in request.headers() {
        if let Ok(text) = value.to_str() {
            headers.insert(name.as_str().to_owned(), text.to_owned());
        }
    }
    RequestFacts {
        method: request.method().as_str().to_owned(),
        url: format!("http://{host}{path_and_query}"),
        route: request.uri().path().to_owned(),
        query,
        query_unavailable: false,
        headers,
        excluded_header_names: Vec::new(),
        client_host: None,
        received_at: Some(now),
        parent_span: None,
    }
}
