use axum::Json;
use axum::http::StatusCode;
use axum::response::{IntoResponse as _, Response};
use betterlite_db::database_availability::projection::ServiceUnavailable;
use betterlite_server_management::password_policy::error::{
    ERROR_TYPE as PASSWORD_ERROR_TYPE, PARAM as PASSWORD_PARAM, STATUS as PASSWORD_STATUS,
};
use betterlite_server_management::ui_sessions::error::UiSessionError;
use serde::Serialize;

// Every explicit condition is the HTTPException(detail={"error": message}) body: no type, param or code.
// Everything else is the server's outer 500, except B731's 503 classification and the schema 422.
pub(crate) fn response(error: UiSessionError) -> Response {
    if let Some(unavailable) = error.unavailable() {
        return unavailable_response(unavailable);
    }
    if let Some(detail) = error.detail_error() {
        let status =
            StatusCode::from_u16(error.status_code()).unwrap_or(StatusCode::INTERNAL_SERVER_ERROR);
        return detail_response(status, detail);
    }
    match &error {
        UiSessionError::Password(policy) => {
            let status =
                StatusCode::from_u16(PASSWORD_STATUS).unwrap_or(StatusCode::INTERNAL_SERVER_ERROR);
            let body = ProxyBody {
                error: ProxyError {
                    message: policy.to_string(),
                    error_type: PASSWORD_ERROR_TYPE,
                    param: PASSWORD_PARAM,
                    code: PASSWORD_STATUS.to_string(),
                },
            };
            (status, Json(body)).into_response()
        }
        UiSessionError::Body(_) => schema_response("json_invalid", "JSON decode error".to_owned()),
        UiSessionError::Fields(fields) => {
            schema_response("value_error", format!("Value error, {fields}"))
        }
        UiSessionError::DatabaseNotConnected
        | UiSessionError::NotPasswordSession
        | UiSessionError::NotUiSession
        | UiSessionError::MissingIdentity
        | UiSessionError::MissingPassword
        | UiSessionError::WrongCurrentPassword
        | UiSessionError::SamePassword
        | UiSessionError::InvalidMetadata
        | UiSessionError::Store(_)
        | UiSessionError::Caller(_) => {
            tracing::error!("UI session request failed: {error}");
            internal_response()
        }
    }
}

fn detail_response(status: StatusCode, message: String) -> Response {
    let body = DetailBody {
        detail: DetailError { error: message },
    };
    (status, Json(body)).into_response()
}

fn schema_response(kind: &'static str, message: String) -> Response {
    let body = SchemaBody {
        detail: vec![SchemaIssue {
            kind,
            loc: vec!["body".to_owned()],
            msg: message,
        }],
    };
    (StatusCode::UNPROCESSABLE_ENTITY, Json(body)).into_response()
}

fn internal_response() -> Response {
    let body = InternalBody {
        error: InternalError {
            message: "Internal server error",
            error_type: "internal_server_error",
        },
    };
    (StatusCode::INTERNAL_SERVER_ERROR, Json(body)).into_response()
}

fn unavailable_response(unavailable: &ServiceUnavailable) -> Response {
    let status =
        StatusCode::from_u16(unavailable.status).unwrap_or(StatusCode::INTERNAL_SERVER_ERROR);
    let body = ProxyBody {
        error: ProxyError {
            message: unavailable.message.clone(),
            error_type: unavailable.error_type,
            param: unavailable.param,
            code: unavailable.code.to_owned(),
        },
    };
    (status, Json(body)).into_response()
}

#[derive(Serialize)]
struct DetailBody {
    detail: DetailError,
}

#[derive(Serialize)]
struct DetailError {
    error: String,
}

#[derive(Serialize)]
struct ProxyBody {
    error: ProxyError,
}

#[derive(Serialize)]
struct ProxyError {
    message: String,
    #[serde(rename = "type")]
    error_type: &'static str,
    param: &'static str,
    code: String,
}

#[derive(Serialize)]
struct SchemaBody {
    detail: Vec<SchemaIssue>,
}

#[derive(Serialize)]
struct SchemaIssue {
    #[serde(rename = "type")]
    kind: &'static str,
    loc: Vec<String>,
    msg: String,
}

#[derive(Serialize)]
struct InternalBody {
    error: InternalError,
}

#[derive(Serialize)]
struct InternalError {
    message: &'static str,
    #[serde(rename = "type")]
    error_type: &'static str,
}
