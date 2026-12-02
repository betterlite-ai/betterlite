use std::collections::BTreeMap;

use axum::body::Body;
use axum::http::{HeaderMap, HeaderName, HeaderValue, StatusCode};
use axum::response::Response;
use betterlite_core::api::file_content_route::ErrorEnvelope;
use betterlite_error::proxy_exception::ProxyException;

use super::ports::BufferedReply;
use crate::auth::auth_resource_grants::denial_response;

pub(super) fn buffered_response(reply: BufferedReply) -> Response {
    let mut response = Response::new(Body::from(reply.body));
    *response.status_mut() =
        StatusCode::from_u16(reply.status).unwrap_or(StatusCode::INTERNAL_SERVER_ERROR);
    insert_headers(response.headers_mut(), &reply.headers);
    response
}

pub(super) fn stream_response(headers: HeaderMap, body: Body) -> Response {
    let mut response = Response::new(body);
    *response.status_mut() = StatusCode::OK;
    *response.headers_mut() = headers;
    response
}

fn insert_headers(target: &mut HeaderMap, source: &indexmap::IndexMap<String, String>) {
    for (name, value) in source {
        let (Ok(header), Ok(content)) = (
            HeaderName::from_bytes(name.as_bytes()),
            HeaderValue::from_bytes(value.as_bytes()),
        ) else {
            continue;
        };
        target.insert(header, content);
    }
}

pub(super) fn envelope_response(envelope: &ErrorEnvelope) -> Response {
    let exception = ProxyException {
        message: envelope.message.clone(),
        error_type: envelope.error_type.clone(),
        param: envelope.param.clone(),
        code: envelope.code.clone(),
        openai_code: None,
        headers: BTreeMap::new(),
        provider_specific_fields: BTreeMap::new(),
    };
    denial_response(&exception)
}

pub(super) fn exception_envelope(exception: &ProxyException) -> ErrorEnvelope {
    ErrorEnvelope {
        status: exception.code.parse::<u16>().unwrap_or(500),
        message: exception.message.clone(),
        error_type: exception.error_type.clone(),
        param: exception.param.clone().filter(|param| param != "None"),
        code: exception.code.clone(),
    }
}
