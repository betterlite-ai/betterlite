use axum::Json;
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use betterlite_auth::resolved_key::auth::AuthError;
use betterlite_logging::logging_metadata::exception::ExceptionFacts;
use betterlite_policy::competitor_enrich::error::EnrichmentError;
use betterlite_policy::template_catalog::TemplateCatalogError;
use serde::Serialize;
use thiserror::Error;

use crate::error_handlers::request::failure_facts;

use super::request::EnrichRequestError;

#[derive(Debug, Error)]
pub enum EnrichError {
    #[error("Template '{template_id}' not found")]
    NotFound { template_id: String },
    #[error("Template does not support LLM enrichment")]
    NotEnrichable,
    #[error("competitors list exceeds maximum of {maximum}")]
    TooManyCompetitors { maximum: usize },
    #[error("Parameter '{parameter}' is required")]
    MissingParameter { parameter: String },
    #[error(transparent)]
    Request(#[from] EnrichRequestError),
    #[error("the management default auth could not be built")]
    DefaultAuth(#[source] AuthError),
    #[error("the local policy templates could not be read")]
    Catalog(#[source] TemplateCatalogError),
    #[error("the template's llm_enrichment is not usable")]
    Enrichment(#[source] EnrichmentError),
    #[error("{message}")]
    Internal { message: String },
}

impl EnrichError {
    #[must_use]
    pub fn not_found(template_id: &str) -> Self {
        Self::NotFound {
            template_id: template_id.to_owned(),
        }
    }

    #[must_use]
    pub fn missing_parameter(parameter: &str) -> Self {
        Self::MissingParameter {
            parameter: parameter.to_owned(),
        }
    }

    #[must_use]
    pub fn internal(message: &str) -> Self {
        Self::Internal {
            message: message.to_owned(),
        }
    }

    #[must_use]
    pub const fn status(&self) -> StatusCode {
        match self {
            Self::NotFound { .. } => StatusCode::NOT_FOUND,
            Self::NotEnrichable
            | Self::TooManyCompetitors { .. }
            | Self::MissingParameter { .. } => StatusCode::BAD_REQUEST,
            Self::Request(_) => StatusCode::UNPROCESSABLE_ENTITY,
            Self::DefaultAuth(_)
            | Self::Catalog(_)
            | Self::Enrichment(_)
            | Self::Internal { .. } => StatusCode::INTERNAL_SERVER_ERROR,
        }
    }

    #[must_use]
    pub fn facts(&self) -> ExceptionFacts {
        failure_facts(
            "HTTPException",
            self.to_string(),
            Some(self.status().as_u16()),
        )
    }
}

#[derive(Serialize)]
struct DetailBody {
    detail: String,
}

impl IntoResponse for EnrichError {
    fn into_response(self) -> Response {
        if let Self::Request(error) = self {
            return error.into_response();
        }
        let status = self.status();
        if status == StatusCode::INTERNAL_SERVER_ERROR {
            return (status, "Internal Server Error").into_response();
        }
        (
            status,
            Json(DetailBody {
                detail: self.to_string(),
            }),
        )
            .into_response()
    }
}
