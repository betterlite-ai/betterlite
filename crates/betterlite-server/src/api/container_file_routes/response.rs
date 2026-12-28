use std::sync::Arc;

use axum::Json;
use axum::http::StatusCode;
use axum::http::header::CONTENT_TYPE;
use axum::http::request::Parts;
use axum::response::{IntoResponse, Response};
use betterlite_core::api::container_ownership::errors::ContainerOwnershipError;
use betterlite_db::auxiliary_repository::repository::TableError;
use betterlite_db::database_availability::chain::Chain;
use betterlite_db::database_availability::projection::service_unavailable_error;
use betterlite_db::database_faults::native::is_native_transport_error;
use betterlite_db::database_faults::{DbError as DatabaseFault, ErrorType};
use betterlite_db::postgres_store::errors::DbError;
use betterlite_error::envelope::{ErrorObject, ErrorResponse, WireField};
use deadpool_postgres::PoolError;
use tokio_postgres::error::DbError as PostgresDiagnostic;

use crate::api::container_file_requests::{
    ContainerFileDownload, ContainerFileRequestError as Failure, ContainerProcessingBody,
    ContainerProcessingReply,
};
use crate::api::container_routes::error::ContainerRouteError;
use crate::api::llm_api_exception::response::failure_response;
use crate::api::vector_file_routes::failure::{detail_response, internal_error};
use crate::state::ServerState;

pub(super) fn render<T>(parts: &Parts, result: Result<T, Failure>) -> Response
where
    T: IntoResponse,
{
    match result {
        Ok(reply) => reply.into_response(),
        Err(Failure::Processing(exception)) => {
            let server = parts.extensions.get::<Arc<ServerState>>();
            let settings = server.map(|state| &state.config.sections.error_body_call_id);
            failure_response(
                &exception,
                settings.is_some_and(|config| config.include_call_id_in_error_body),
            )
        }
        Err(Failure::AccessDenied(ContainerOwnershipError::Table(TableError::Database(
            source,
        )))) => {
            let Some(chain) = lookup_outage(&source) else {
                return internal_error();
            };
            let outage = service_unavailable_error(&chain);
            let error = ErrorObject {
                message: outage.message,
                error_type: WireField::Text(outage.error_type.to_owned()),
                param: WireField::Text(outage.param.to_owned()),
                code: WireField::Text(outage.code.to_owned()),
            };
            (
                StatusCode::SERVICE_UNAVAILABLE,
                Json(ErrorResponse { error }),
            )
                .into_response()
        }
        Err(Failure::AccessDenied(ContainerOwnershipError::NoIdentityScope)) => {
            detail_response(403, "Forbidden")
        }
        Err(Failure::AccessDenied(error)) => ContainerRouteError::Access(error).into_response(),
        Err(error @ (Failure::Form(_) | Failure::MissingFileField)) => {
            detail_response(400, &error.to_string())
        }
    }
}

fn lookup_outage(native: &DbError) -> Option<Chain> {
    let (error_type, message, meta_code) = if is_native_transport_error(native) {
        (ErrorType::Connect, String::new(), None)
    } else {
        let diagnostic = postgres_diagnostic(native)?;
        (
            ErrorType::RawQuery,
            diagnostic.message().to_owned(),
            Some(diagnostic.code().code().to_owned()),
        )
    };
    let chain = Chain::from_error(&DatabaseFault {
        error_type,
        message,
        code: None,
        meta_code,
        traceback_modules: Vec::new(),
        cause: None,
    });
    chain.find_outage()?;
    Some(chain)
}

// Display omits the message that distinguishes outages from other errors with the same SQLSTATE.
fn postgres_diagnostic(native: &DbError) -> Option<&PostgresDiagnostic> {
    let driver = match native {
        DbError::SqlState { source, .. }
        | DbError::UniqueViolation { source, .. }
        | DbError::Backend { source } => &source.driver,
        DbError::Pool { source } => {
            let PoolError::Backend(backend) = &source.driver else {
                return None;
            };
            backend
        }
        DbError::NoDbConnected | DbError::InvalidRecord { .. } | DbError::CreateNull => {
            return None;
        }
    };
    driver.as_db_error()
}

impl IntoResponse for ContainerFileDownload {
    fn into_response(self) -> Response {
        if self.headers.contains_key(CONTENT_TYPE) {
            return (self.headers, self.bytes).into_response();
        }
        let media = if self.content_type.starts_with("text/") {
            format!("{}; charset=utf-8", self.content_type)
        } else {
            self.content_type.to_owned()
        };
        (self.headers, [(CONTENT_TYPE, media)], self.bytes).into_response()
    }
}

impl IntoResponse for ContainerProcessingReply {
    fn into_response(self) -> Response {
        match self.body {
            ContainerProcessingBody::Json(object) => (self.headers, Json(object)).into_response(),
            ContainerProcessingBody::Bytes(bytes) => (self.headers, bytes).into_response(),
        }
    }
}
