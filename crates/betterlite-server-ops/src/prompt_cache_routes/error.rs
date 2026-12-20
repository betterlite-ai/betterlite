use axum::{
    Json,
    extract::rejection::BytesRejection,
    http::StatusCode,
    response::{IntoResponse, Response},
};
use betterlite_auth::{
    auth_request_models::catalog::CatalogError, entity_model_access::error::EntityModelAccessError,
};
use betterlite_core::api::claude_plugin_policy::DB_NOT_CONNECTED;
use betterlite_db::postgres_store::errors::DbError;
use betterlite_models::savings_evidence::error::SavingsEvidenceError;
use betterlite_rate_limit::pre_call_hook::{PreCallHookError, PreCallHookRejection};
use betterlite_server_base::{
    error_body::{denial_response, unauthenticated},
    json_body::BodyError,
};

#[derive(Debug, thiserror::Error)]
pub enum RouteError {
    #[error("Authentication is required")]
    Unauthenticated,
    #[error("Model router is unavailable")]
    NoRouter,
    #[error("Deployment not found")]
    NoDeployment,
    #[error("Only proxy admin roles can view prompt caching requests")]
    Forbidden,
    #[error("cursor_start_time and cursor_request_id must be provided together")]
    CursorPair,
    #[error("{DB_NOT_CONNECTED}")]
    NoDatabase,
    #[error("end_date must not be earlier than start_date")]
    DateOrder,
    #[error(transparent)]
    Validation(#[from] BodyError),
    #[error(transparent)]
    Body(#[from] BytesRejection),
    #[error(transparent)]
    Catalog(#[from] CatalogError),
    #[error(transparent)]
    Access(#[from] EntityModelAccessError),
    #[error(transparent)]
    Capacity(#[from] PreCallHookError),
    #[error(transparent)]
    Database(#[from] DbError),
    #[error(transparent)]
    Json(#[from] serde_json::Error),
    #[error(transparent)]
    Evidence(#[from] SavingsEvidenceError),
}

#[derive(serde::Serialize)]
struct Detail<T> {
    detail: T,
}

impl IntoResponse for RouteError {
    fn into_response(self) -> Response {
        let detail = self.to_string();
        let status = match self {
            Self::Unauthenticated => return unauthenticated(),
            Self::Validation(error) => return error.into_response(),
            Self::Body(error) => return error.into_response(),
            Self::NoRouter => StatusCode::SERVICE_UNAVAILABLE,
            Self::NoDeployment => StatusCode::NOT_FOUND,
            Self::Forbidden => StatusCode::FORBIDDEN,
            Self::CursorPair | Self::DateOrder => StatusCode::BAD_REQUEST,
            Self::Access(error) => {
                if let Some(denial) = error.denial() {
                    return denial_response(denial.as_proxy_exception());
                }
                StatusCode::INTERNAL_SERVER_ERROR
            }
            Self::Capacity(error) => return capacity_error(&error),
            Self::NoDatabase
            | Self::Catalog(_)
            | Self::Database(_)
            | Self::Json(_)
            | Self::Evidence(_) => StatusCode::INTERNAL_SERVER_ERROR,
        };
        (status, Json(Detail { detail })).into_response()
    }
}

fn capacity_error(error: &PreCallHookError) -> Response {
    match error.rejection() {
        Some(PreCallHookRejection::RateLimited(limited)) => limited.clone().into_response(),
        Some(PreCallHookRejection::Unverifiable(unverifiable)) => (
            StatusCode::SERVICE_UNAVAILABLE,
            Json(Detail {
                detail: unverifiable.detail.clone(),
            }),
        )
            .into_response(),
        None => (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(Detail {
                detail: error.to_string(),
            }),
        )
            .into_response(),
    }
}
