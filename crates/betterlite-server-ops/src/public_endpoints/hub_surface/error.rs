use axum::Json;
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use betterlite_error::envelope::DetailBody;
use betterlite_models::model_metadata_resolution::finalize::error::FinalizeError;
use thiserror::Error;

use crate::public_endpoints::blog_feed::error::LocalPostsError;

#[derive(Debug, Error)]
pub enum HubSurfaceError {
    #[error("the adopted model cost map could not be serialized")]
    CostMap(#[source] serde_json::Error),
    #[error("the adopted model cost map could not be finalized")]
    Finalize(#[source] FinalizeError),
    #[error("the local blog posts backup could not be loaded")]
    BlogBackup(#[source] LocalPostsError),
}

impl IntoResponse for HubSurfaceError {
    fn into_response(self) -> Response {
        tracing::error!(error = %self, "a public hub response could not be built");
        match self {
            // the cost map route raises HTTPException(500, detail=f"Internal Server Error ({e})")
            Self::CostMap(_) | Self::Finalize(_) => {
                let body = DetailBody {
                    detail: format!("Internal Server Error ({self})"),
                };
                (StatusCode::INTERNAL_SERVER_ERROR, Json(body)).into_response()
            }
            // an exception outside any except reaches Starlette's plain text 500
            Self::BlogBackup(_) => {
                (StatusCode::INTERNAL_SERVER_ERROR, "Internal Server Error").into_response()
            }
        }
    }
}
