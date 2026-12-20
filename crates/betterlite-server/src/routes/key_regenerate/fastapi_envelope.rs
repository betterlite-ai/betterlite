use axum::Json;
use axum::http::StatusCode;
use axum::response::{IntoResponse as _, Response};
use betterlite_auth::auth_team_lookup::error::{Detail, TeamLookupError};
use serde::Serialize;

// FastAPI's HTTPException(detail=<string>)
#[derive(Serialize)]
struct TextDetail {
    detail: String,
}

// FastAPI's HTTPException(detail={"error": <string>})
#[derive(Serialize)]
struct ObjectDetail {
    detail: ErrorDetail,
}

#[derive(Serialize)]
struct ErrorDetail {
    error: String,
}

// FastAPI's request-validation handler sends one issue per failed field, with the body prefix.
#[derive(Serialize)]
struct IssuesDetail {
    detail: Vec<ValidationIssue>,
}

#[derive(Serialize)]
struct ValidationIssue {
    #[serde(rename = "type")]
    kind: &'static str,
    loc: [&'static str; 2],
    msg: String,
}

// B737 raises its own HTTPException; B757 renders the same status and detail shape.
#[cfg_attr(test, mutants::skip)]
pub(crate) fn render_lookup(error: &TeamLookupError) -> Response {
    match error.http() {
        Some((status, Detail::Error)) => detail(Some(status), true, error.to_string()),
        Some((status, Detail::Text)) => detail(Some(status), false, error.to_string()),
        None => (StatusCode::INTERNAL_SERVER_ERROR, "Internal Server Error").into_response(),
    }
}

// FastAPI renders HTTPException(detail=...) as {"detail": <detail unchanged>}; a failure with no HTTP status keeps the gateway's plain 500.
#[cfg_attr(test, mutants::skip)]
pub(crate) fn detail(status_code: Option<u16>, object: bool, message: String) -> Response {
    let Some(carried) = status_code else {
        return (StatusCode::INTERNAL_SERVER_ERROR, "Internal Server Error").into_response();
    };
    let status = StatusCode::from_u16(carried).unwrap_or(StatusCode::INTERNAL_SERVER_ERROR);
    if object {
        return (
            status,
            Json(ObjectDetail {
                detail: ErrorDetail { error: message },
            }),
        )
            .into_response();
    }
    (status, Json(TextDetail { detail: message })).into_response()
}

#[cfg_attr(test, mutants::skip)]
pub(crate) fn validation(message: &str) -> Response {
    let issue = if message.contains("missing field") {
        ValidationIssue {
            kind: "missing",
            loc: ["body", "reset_to"],
            msg: "Field required".to_owned(),
        }
    } else if message.contains("not a boolean") {
        ValidationIssue {
            kind: "value_error",
            loc: ["body", "reset_to"],
            msg: format!("Value error, {message}"),
        }
    } else {
        ValidationIssue {
            kind: "float_parsing",
            loc: ["body", "reset_to"],
            msg: "Input should be a valid number".to_owned(),
        }
    };
    (
        StatusCode::UNPROCESSABLE_ENTITY,
        Json(IssuesDetail {
            detail: vec![issue],
        }),
    )
        .into_response()
}
