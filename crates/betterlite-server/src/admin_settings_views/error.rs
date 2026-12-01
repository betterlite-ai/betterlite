use axum::response::{IntoResponse, Response};
use thiserror::Error;

use crate::config_fields::error::ConfigFieldError;
use crate::config_fields::ports::ConfigFieldRowError;

// every refusal these two routes raise; the bodies and statuses come from B8595's config field errors
#[derive(Debug, Error)]
pub enum AdminSettingsError {
    #[error("the request has no authenticated caller")]
    Unauthenticated,
    #[error("{detail}")]
    BadRequest { detail: String },
    #[error(transparent)]
    Row(#[from] ConfigFieldRowError),
    #[error(transparent)]
    ConfigFields(#[from] ConfigFieldError),
}

impl IntoResponse for AdminSettingsError {
    fn into_response(self) -> Response {
        match self {
            Self::Unauthenticated => ConfigFieldError::Unauthenticated.into_response(),
            Self::BadRequest { detail } => ConfigFieldError::BadRequest { detail }.into_response(),
            Self::Row(source) => ConfigFieldError::from(source).into_response(),
            Self::ConfigFields(error) => error.into_response(),
        }
    }
}
