use axum::Json;
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use betterlite_db::postgres_store::errors::DbError;
use serde::Serialize;

// The two envelopes the tag routes answer: a plain detail from HTTPException and the daily
// activity port's nested {"detail": {"error": ...}} from B3091.
#[derive(Debug, thiserror::Error)]
pub enum TagReadError {
    #[error("Database not connected")]
    DatabaseNotConnected,
    #[error("{message}")]
    BadRequest { message: String },
    #[error("{message}")]
    Internal { message: String },
    #[error("{message}")]
    ActivityBadRequest { message: String },
    #[error("{message}")]
    ActivityFailed { message: String },
    #[error(transparent)]
    Database(#[from] DbError),
    #[error(transparent)]
    Decode(#[from] serde_json::Error),
}

impl TagReadError {
    #[must_use]
    pub const fn status_code(&self) -> StatusCode {
        match self {
            Self::BadRequest { .. } | Self::ActivityBadRequest { .. } => StatusCode::BAD_REQUEST,
            Self::DatabaseNotConnected
            | Self::Internal { .. }
            | Self::ActivityFailed { .. }
            | Self::Database(_)
            | Self::Decode(_) => StatusCode::INTERNAL_SERVER_ERROR,
        }
    }
}

#[derive(Serialize)]
struct DetailBody {
    detail: String,
}

#[derive(Serialize)]
struct NestedDetail {
    error: String,
}

#[derive(Serialize)]
struct NestedBody {
    detail: NestedDetail,
}

impl IntoResponse for TagReadError {
    fn into_response(self) -> Response {
        let status = self.status_code();
        match self {
            Self::ActivityBadRequest { message } | Self::ActivityFailed { message } => {
                let body = NestedBody {
                    detail: NestedDetail { error: message },
                };
                (status, Json(body)).into_response()
            }
            Self::DatabaseNotConnected => {
                let body = DetailBody {
                    detail: String::from("Database not connected"),
                };
                (status, Json(body)).into_response()
            }
            Self::BadRequest { message } | Self::Internal { message } => {
                let body = DetailBody { detail: message };
                (status, Json(body)).into_response()
            }
            Self::Database(error) => {
                let body = DetailBody {
                    detail: error.to_string(),
                };
                (status, Json(body)).into_response()
            }
            Self::Decode(error) => {
                let body = DetailBody {
                    detail: error.to_string(),
                };
                (status, Json(body)).into_response()
            }
        }
    }
}
