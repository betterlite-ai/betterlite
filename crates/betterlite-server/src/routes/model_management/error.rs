use axum::Json;
use axum::http::StatusCode;
use axum::response::{IntoResponse as _, Response};
use betterlite_server_management::model_management::error::DependencyError;
use serde::Serialize;
use thiserror::Error;

use crate::lens_access::error::LensAccessError;

// B003's global handler answers a dependency failure: the listing's HTTPException status or a 500 envelope.
#[derive(Debug, Error)]
pub(crate) enum RouteError {
    #[error(transparent)]
    Dependency(#[from] DependencyError),
    #[error(transparent)]
    Caller(#[from] LensAccessError),
}

impl IntoResponse for RouteError {
    fn into_response(self) -> Response {
        match self {
            Self::Dependency(error) => dependency_response(&error),
            Self::Caller(error) => {
                tracing::error!(error = %error, "the caller key could not be rebuilt");
                internal_error()
            }
        }
    }
}

fn dependency_response(error: &DependencyError) -> Response {
    if let DependencyError::Listing(listing) = error {
        let status = listing.status();
        if status != StatusCode::INTERNAL_SERVER_ERROR {
            return (
                status,
                Json(DetailBody {
                    detail: error.to_string(),
                }),
            )
                .into_response();
        }
    }
    tracing::error!(error = %error, "the model management read failed");
    internal_error()
}

#[derive(Serialize)]
struct DetailBody {
    detail: String,
}

#[derive(Serialize)]
struct InternalBody {
    error: InternalMessage,
}

#[derive(Serialize)]
struct InternalMessage {
    message: &'static str,
    #[serde(rename = "type")]
    error_type: &'static str,
}

fn internal_error() -> Response {
    (
        StatusCode::INTERNAL_SERVER_ERROR,
        Json(InternalBody {
            error: InternalMessage {
                message: "Internal server error",
                error_type: "internal_server_error",
            },
        }),
    )
        .into_response()
}
