use axum::Json;
use axum::http::StatusCode;
use axum::response::{IntoResponse as _, Response};
use betterlite_error::proxy_exception::body::ProxyErrorBody;
use betterlite_server_management::member_request_contracts::MemberContractError;
use betterlite_server_management::team_member_writes::error::MemberWriteError;
use serde::Serialize;

#[derive(Serialize)]
struct ErrorDetail {
    error: String,
}

#[derive(Serialize)]
struct DetailBody<T> {
    detail: T,
}

#[derive(Serialize)]
struct ProxyEnvelope {
    error: ProxyErrorBody,
}

#[derive(Serialize)]
struct InternalEnvelope {
    error: InternalBody,
}

#[derive(Serialize)]
struct InternalBody {
    message: &'static str,
    #[serde(rename = "type")]
    kind: &'static str,
}

pub(super) fn unprocessable(error: &MemberContractError) -> Response {
    respond_error(&MemberWriteError::Text {
        status: 422_u16,
        message: error.to_string(),
    })
}

pub(super) fn internal_error() -> Response {
    (
        StatusCode::INTERNAL_SERVER_ERROR,
        Json(InternalEnvelope {
            error: InternalBody {
                message: "Internal server error",
                kind: "internal_server_error",
            },
        }),
    )
        .into_response()
}

pub(super) fn respond_error(error: &MemberWriteError) -> Response {
    match error {
        MemberWriteError::Detail { status, message } => detail_error(
            StatusCode::from_u16(*status).unwrap_or(StatusCode::INTERNAL_SERVER_ERROR),
            message.clone(),
        ),
        MemberWriteError::Text { status, message } => {
            let body = Json(DetailBody {
                detail: message.clone(),
            });
            (
                StatusCode::from_u16(*status).unwrap_or(StatusCode::INTERNAL_SERVER_ERROR),
                body,
            )
                .into_response()
        }
        MemberWriteError::Proxy(exception) => {
            let body = Json(ProxyEnvelope {
                error: exception.to_body(),
            });
            (
                StatusCode::from_u16(exception.code.parse::<u16>().unwrap_or(500_u16))
                    .unwrap_or(StatusCode::INTERNAL_SERVER_ERROR),
                body,
            )
                .into_response()
        }
        MemberWriteError::Database(_)
        | MemberWriteError::Team(_)
        | MemberWriteError::Invalidation(_)
        | MemberWriteError::Caller(_)
        | MemberWriteError::Budget(_)
        | MemberWriteError::Internal(_) => {
            tracing::error!(error = %error, "the team member write failed");
            internal_error()
        }
    }
}

fn detail_error(status: StatusCode, message: String) -> Response {
    let body = Json(DetailBody {
        detail: ErrorDetail { error: message },
    });
    (status, body).into_response()
}
