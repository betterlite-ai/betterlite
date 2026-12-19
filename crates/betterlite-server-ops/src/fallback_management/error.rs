use super::Kind;
use axum::Json;
use axum::http::StatusCode as Status;
use axum::response::{IntoResponse, Response};
use betterlite_db::resource_repository::config::ConfigError;
use serde::Serialize;
use std::collections::{BTreeMap, BTreeSet};
use tokio::sync::AcquireError;
#[derive(Debug, thiserror::Error)]
pub enum FallbackError {
    #[error("Router not initialized")]
    NoRouter,
    #[error("Model '{0}' not found in router")]
    Unknown(String, BTreeSet<String>),
    #[error("Invalid fallback models: ['{0}']")]
    Invalid(String, BTreeSet<String>),
    #[error("Model '{0}' cannot be its own fallback")]
    Recursive(String),
    #[error(
        "Database storage not enabled. Set 'STORE_MODEL_IN_DB=True' in your environment to use this feature."
    )]
    Disabled,
    #[error("No {0} fallbacks configured for model '{1}'")]
    Missing(Kind, String),
    #[error("Failed to get fallback: expected model names")]
    Parameters,
    #[error("Failed to persist fallback")]
    Storage(#[from] ConfigError),
    #[error("Invalid router settings")]
    Settings(#[from] serde_json::Error),
    #[error("Fallback writer unavailable")]
    Closed(#[from] AcquireError),
}
#[derive(Serialize)]
struct Detail {
    error: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    available_models: Option<BTreeSet<String>>,
}
impl IntoResponse for FallbackError {
    fn into_response(self) -> Response {
        let error = self.to_string();
        let (status, available_models) = match self {
            Self::Invalid(_, models) => (Status::BAD_REQUEST, Some(models)),
            Self::Unknown(_, models) => (Status::NOT_FOUND, Some(models)),
            Self::Missing(..) => (Status::NOT_FOUND, None),
            Self::Disabled | Self::Recursive(_) => (Status::BAD_REQUEST, None),
            Self::Storage(_)
            | Self::Settings(_)
            | Self::Closed(_)
            | Self::NoRouter
            | Self::Parameters => (Status::INTERNAL_SERVER_ERROR, None),
        };
        let detail = Detail {
            error,
            available_models,
        };
        (status, Json(BTreeMap::from([("detail", detail)]))).into_response()
    }
}
