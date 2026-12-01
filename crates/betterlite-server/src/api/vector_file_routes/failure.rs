use axum::Json;
use axum::http::StatusCode;
use axum::response::{IntoResponse as _, Response};
use betterlite_core::api::model_credentials::CredentialLookupError;
use betterlite_core::api::vector_endpoint_access::error::VectorEndpointAccessError;
use betterlite_error::proxy_exception::ProxyException;
use http::{HeaderName, HeaderValue};
use serde::Serialize;

use crate::api::vector_file_resolution::error::VectorFileResolutionError;
use crate::auth::auth_resource_grants::denial_response;

// HTTPException's plain detail envelope
#[derive(Serialize)]
struct DetailBody {
    detail: String,
}

// ProxyModelNotFoundError and the router check carry {"error": <text>} as their detail
#[derive(Serialize)]
struct NestedDetail {
    error: String,
}

#[derive(Serialize)]
struct NestedDetailBody {
    detail: NestedDetail,
}

// the proxy's unhandled-exception body: message and type only
#[derive(Serialize)]
struct InternalBody {
    error: InternalError,
}

#[derive(Serialize)]
struct InternalError {
    message: &'static str,
    #[serde(rename = "type")]
    error_type: &'static str,
}

pub(crate) fn detail_response(status: u16, detail: &str) -> Response {
    let code = StatusCode::from_u16(status).unwrap_or(StatusCode::INTERNAL_SERVER_ERROR);
    let body = Json(DetailBody {
        detail: detail.to_owned(),
    });
    (code, body).into_response()
}

fn nested_detail_response(status: u16, detail: &str) -> Response {
    let code = StatusCode::from_u16(status).unwrap_or(StatusCode::INTERNAL_SERVER_ERROR);
    let nested = NestedDetail {
        error: detail.to_owned(),
    };
    (code, Json(NestedDetailBody { detail: nested })).into_response()
}

pub(crate) fn internal_error() -> Response {
    (
        StatusCode::INTERNAL_SERVER_ERROR,
        Json(InternalBody {
            error: InternalError {
                message: "Internal server error",
                error_type: "internal_server_error",
            },
        }),
    )
        .into_response()
}

// openai_exception_handler: the code becomes the status and the exception's headers ride along
pub(crate) fn exception_response(exception: &ProxyException) -> Response {
    let mut response = denial_response(exception);
    for (name, value) in &exception.headers {
        let (Ok(header_name), Ok(header_value)) = (
            HeaderName::from_bytes(name.as_bytes()),
            HeaderValue::from_bytes(value.as_bytes()),
        ) else {
            continue;
        };
        response.headers_mut().insert(header_name, header_value);
    }
    response
}

// B1021's managed-id answer, B1075's grant and credential answers
pub(crate) fn resolution_response(
    error: &VectorFileResolutionError<ProxyException, ProxyException>,
) -> Response {
    match error {
        VectorFileResolutionError::ManagedId(source) => {
            detail_response(source.status(), &source.to_string())
        }
        VectorFileResolutionError::Authorization(exception) => exception_response(exception),
        VectorFileResolutionError::Lookup(source) => lookup_response(source),
        VectorFileResolutionError::Catalog { source, .. } => exception_response(source),
        VectorFileResolutionError::Caller(_)
        | VectorFileResolutionError::Store(_)
        | VectorFileResolutionError::StoreParams => internal_error(),
    }
}

fn lookup_response(source: &CredentialLookupError<ProxyException>) -> Response {
    match source {
        CredentialLookupError::RouterMissing | CredentialLookupError::ModelNotFound(_) => {
            nested_detail_response(
                source.status().unwrap_or(500),
                source.detail_error().unwrap_or_default(),
            )
        }
        CredentialLookupError::Source {
            source: exception, ..
        } => exception_response(exception),
    }
}

// B1061's 403 keeps its detail; a grant-document failure is an unhandled 500
pub(crate) fn endpoint_access_response(error: &VectorEndpointAccessError) -> Response {
    if matches!(error, VectorEndpointAccessError::Grants(_)) {
        return internal_error();
    }
    detail_response(error.status(), &error.to_string())
}
