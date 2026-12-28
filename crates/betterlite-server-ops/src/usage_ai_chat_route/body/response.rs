use axum::Json;
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use betterlite_error::envelope::DetailBody;

use super::BodyError;
use super::issue::{IssueKind, LocPart, ValidationIssue};

const UNPARSABLE: &str = "There was an error parsing the body";

impl IntoResponse for BodyError {
    fn into_response(self) -> Response {
        match self {
            Self::Issues { issues } => (
                StatusCode::UNPROCESSABLE_ENTITY,
                Json(DetailBody { detail: issues }),
            )
                .into_response(),
            Self::InvalidJson { .. } => (
                StatusCode::UNPROCESSABLE_ENTITY,
                Json(DetailBody {
                    detail: vec![ValidationIssue::of(
                        IssueKind::JsonInvalid,
                        vec![LocPart::Field("body")],
                    )],
                }),
            )
                .into_response(),
            Self::NotUtf8 { .. } => (
                StatusCode::BAD_REQUEST,
                Json(DetailBody {
                    detail: UNPARSABLE.to_owned(),
                }),
            )
                .into_response(),
        }
    }
}
