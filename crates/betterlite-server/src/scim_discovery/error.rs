use axum::Json;
use axum::http::StatusCode;
use axum::response::{IntoResponse as _, Response};
use serde::Serialize;

#[derive(Debug, thiserror::Error)]
pub(super) enum DiscoveryError {
    #[error("ResourceType not found: {0}")]
    ResourceTypeNotFound(String),
    #[error("Schema not found: {0}")]
    SchemaNotFound(String),
    #[error("the SCIM discovery catalog is not readable")]
    Catalog(#[source] serde_json::Error),
    #[error("the SCIM discovery metadata is not encodable")]
    Encode(#[source] serde_json::Error),
}

impl IntoResponse for DiscoveryError {
    fn into_response(self) -> Response {
        match self {
            Self::ResourceTypeNotFound(resource_type_id) => {
                let message = format!("ResourceType not found: {resource_type_id}");
                not_found(message)
            }
            Self::SchemaNotFound(schema_id) => {
                let message = format!("Schema not found: {schema_id}");
                not_found(message)
            }
            Self::Catalog(error) => {
                tracing::error!(error = %error, "the SCIM discovery catalog is not readable");
                StatusCode::INTERNAL_SERVER_ERROR.into_response()
            }
            Self::Encode(error) => {
                tracing::error!(error = %error, "the SCIM discovery metadata is not encodable");
                StatusCode::INTERNAL_SERVER_ERROR.into_response()
            }
        }
    }
}

#[derive(Serialize)]
struct DetailBody {
    detail: Detail,
}

#[derive(Serialize)]
struct Detail {
    error: String,
}

fn not_found(message: String) -> Response {
    let body = DetailBody {
        detail: Detail { error: message },
    };
    (StatusCode::NOT_FOUND, Json(body)).into_response()
}
