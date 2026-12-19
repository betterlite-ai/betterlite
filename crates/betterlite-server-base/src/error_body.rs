use axum::Json;
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use betterlite_error::envelope::{ErrorObject, ErrorResponse, WireField};
use betterlite_error::proxy_exception::ProxyException;
use serde::Serialize;
mod tests;
pub enum AuthenticationFailure {
    Missing,
    Invalid,
}
#[must_use]
pub fn json_error(status: StatusCode, message: &str, error_type: &str, code: &str) -> Response {
    let body = ErrorResponse {
        error: ErrorObject {
            message: message.to_owned(),
            error_type: WireField::Text(error_type.to_owned()),
            param: WireField::Null,
            code: WireField::Text(code.to_owned()),
        },
    };
    (status, Json(body)).into_response()
}

// LiteLLM's auth_error carries param "None" rather than null, which WireField::MISSING serializes
#[must_use]
pub fn unauthenticated() -> Response {
    let body = ErrorResponse {
        error: ErrorObject {
            message: "the API key is not valid".to_owned(),
            error_type: WireField::Text("auth_error".to_owned()),
            param: WireField::MISSING,
            code: WireField::Text("401".to_owned()),
        },
    };
    (StatusCode::UNAUTHORIZED, Json(body)).into_response()
}

#[must_use]
pub fn authentication_error(failure: &AuthenticationFailure) -> Response {
    match failure {
        AuthenticationFailure::Missing => {
            (StatusCode::INTERNAL_SERVER_ERROR, "Internal Server Error").into_response()
        }
        AuthenticationFailure::Invalid => json_error(
            StatusCode::BAD_REQUEST,
            "the API key is not valid",
            "no_db_connection",
            "400",
        ),
    }
}
// ProxyException's response fields, with the code deciding the HTTP status as LiteLLM's handler does
#[must_use]
pub fn denial_response(exception: &ProxyException) -> Response {
    let body = ErrorResponse {
        error: ErrorObject {
            message: exception.message.clone(),
            error_type: WireField::Text(exception.error_type.clone()),
            param: exception
                .param
                .clone()
                .map_or(WireField::Null, WireField::Text),
            code: WireField::Text(exception.code.clone()),
        },
    };
    let status = exception
        .code
        .parse::<u16>()
        .ok()
        .and_then(|value| StatusCode::from_u16(value).ok())
        .unwrap_or(StatusCode::INTERNAL_SERVER_ERROR);
    (status, Json(body)).into_response()
}

pub enum ModelError {
    InvalidFlags(Vec<&'static str>),
    Detail(StatusCode, String),
    Unsupported(String),
}
#[derive(Serialize)]
struct DetailBody<Detail> {
    detail: Detail,
}
#[derive(Serialize)]
struct FlagIssue {
    loc: [&'static str; 2],
    msg: &'static str,
    #[serde(rename = "type")]
    issue_type: &'static str,
}
impl IntoResponse for ModelError {
    fn into_response(self) -> Response {
        match self {
            Self::InvalidFlags(names) => {
                let detail: Vec<FlagIssue> = names
                    .into_iter()
                    .map(|name| FlagIssue {
                        loc: ["query", name],
                        msg: "not a boolean",
                        issue_type: "bool_parsing",
                    })
                    .collect();
                (
                    StatusCode::UNPROCESSABLE_ENTITY,
                    Json(DetailBody { detail }),
                )
                    .into_response()
            }
            Self::Detail(status, detail) => (status, Json(DetailBody { detail })).into_response(),
            Self::Unsupported(feature) => {
                let detail = format!("betterlite does not support {feature} yet");
                (StatusCode::NOT_IMPLEMENTED, Json(DetailBody { detail })).into_response()
            }
        }
    }
}
