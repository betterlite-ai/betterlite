use axum::Json;
use axum::http::StatusCode;
use axum::response::{IntoResponse as _, Response};
use betterlite_error::envelope::DetailBody;
use betterlite_mcp::gateway_token::support::reply::{TokenBody, TokenReply};

use crate::mcp::oauth_browser::reply::{append_named, oauth_error_response};
use crate::mcp::oauth_routes::ports::FlowError;

use super::SERVER_NOT_FOUND;

pub(super) fn server_not_found() -> Response {
    (
        StatusCode::NOT_FOUND,
        Json(DetailBody {
            detail: SERVER_NOT_FOUND,
        }),
    )
        .into_response()
}

pub(super) fn flow_error_response(error: FlowError) -> Response {
    (
        error.status,
        Json(DetailBody {
            detail: error.detail,
        }),
    )
        .into_response()
}

// A gateway token reply keeps its status, body and headers; an OAuth error keeps its public body.
pub(super) fn token_reply_response(reply: TokenReply) -> Response {
    match reply {
        TokenReply::Json {
            status,
            body,
            headers,
        } => {
            let status_code =
                StatusCode::from_u16(status).unwrap_or(StatusCode::INTERNAL_SERVER_ERROR);
            let mut response = token_body_response(*body);
            *response.status_mut() = status_code;
            for (name, value) in &headers {
                append_named(&mut response, name, value);
            }
            response
        }
        TokenReply::Error(error) => oauth_error_response(&error),
    }
}

// B4676's four token bodies, each serialized through its own wire model.
fn token_body_response(body: TokenBody) -> Response {
    match body {
        TokenBody::SessionPair(pair) => Json(pair).into_response(),
        TokenBody::ProxyCredential(credential) => Json(credential).into_response(),
        TokenBody::Revoked(revoked) => Json(revoked).into_response(),
        TokenBody::Introspection(introspection) => Json(introspection).into_response(),
    }
}
