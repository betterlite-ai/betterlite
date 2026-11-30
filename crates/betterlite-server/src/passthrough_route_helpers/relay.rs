use async_stream::stream;
use axum::body::{Body, Bytes};
use axum::http::{HeaderMap, HeaderName, HeaderValue, StatusCode};
use axum::response::Response;
use betterlite_http::passthrough::get_response_headers;
use futures_util::StreamExt as _;

use crate::pass_through_lifecycle::handler::ports::SseByteStream;

// an upstream answer as the router hop hands it back: the whole body, its status and its headers
pub struct UpstreamResponse {
    pub status: u16,
    pub headers: Vec<(String, String)>,
    pub body: Bytes,
}

// _relay_upstream_response: the whole body under the upstream status and B3600's filtered headers
#[must_use]
pub fn relay_upstream_response(upstream: UpstreamResponse) -> Response {
    let headers = header_map(&upstream.headers);
    let response_headers = get_response_headers(&headers, None, None);
    let status = StatusCode::from_u16(upstream.status).unwrap_or(StatusCode::INTERNAL_SERVER_ERROR);
    let mut response = Response::new(Body::from(upstream.body));
    *response.status_mut() = status;
    *response.headers_mut() = response_headers;
    response
}

// _relay_upstream_bytes: every chunk unchanged, and the upstream closes however the relay ends
#[must_use]
pub fn relay_upstream_bytes(upstream: SseByteStream) -> SseByteStream {
    Box::pin(stream! {
        let mut source = upstream;
        while let Some(item) = source.next().await {
            let failed = item.is_err();
            yield item;
            if failed {
                break;
            }
        }
    })
}

pub(super) fn header_map(pairs: &[(String, String)]) -> HeaderMap {
    let mut headers = HeaderMap::new();
    for (raw_name, raw_value) in pairs {
        if let (Ok(name), Ok(value)) = (
            HeaderName::try_from(raw_name.as_str()),
            HeaderValue::try_from(raw_value.as_str()),
        ) {
            headers.append(name, value);
        }
    }
    headers
}
