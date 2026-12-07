use std::fmt::Display;
use std::io;

use axum::Json;
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use betterlite_db::database_availability::chain::Chain;
use betterlite_db::database_availability::projection::service_unavailable_error;
use betterlite_error::envelope::{ErrorObject, ErrorResponse, WireField};
use serde::Serialize;
use thiserror::Error;

use super::model::ThemeDecodeError;
use super::ports::{ConfigOverlayPortError, ThemeStorageError};
use super::url::UrlSyntaxError;

const INTERNAL_MESSAGE: &str = "Internal server error";
const INTERNAL_TYPE: &str = "internal_server_error";

pub const STORAGE_DISABLED: &str =
    "Set `'STORE_MODEL_IN_DB='True'` in your env to enable this feature.";
const AUTHENTICATION_REQUIRED: &str = "Authentication required";
const UPLOAD_FORBIDDEN: &str = "Only proxy admins can upload a UI logo.";
pub const INVALID_FILE_TYPE: &str = "Invalid file type. Allowed types: .png, .jpg, .jpeg, .svg";
const FILE_TOO_LARGE: &str = "File size too large. Maximum size is 5MB.";
const INVALID_MULTIPART: &str = "Invalid multipart form data.";
const INVALID_STRING: &str = "Input should be a valid string";
const JSON_DECODE_ERROR: &str = "JSON decode error";
const MISSING_FIELD: &str = "Field required";
const NOT_A_DICT: &str = "Input should be a valid dictionary or object to extract fields from";

#[derive(Debug, Error)]
pub enum ThemeError {
    #[error("Authentication required")]
    Unauthorized,
    #[error("Only proxy admins can upload a UI logo.")]
    UploadForbidden,
    #[error("Invalid file type. Allowed types: .png, .jpg, .jpeg, .svg")]
    InvalidFileType,
    #[error("File size too large. Maximum size is 5MB.")]
    FileTooLarge,
    #[error("Invalid multipart form data.")]
    Multipart,
    #[error("{0}")]
    InvalidUrl(String),
    #[error("{message}")]
    Unprocessable {
        field: Option<String>,
        kind: &'static str,
        message: &'static str,
    },
    #[error("Set `'STORE_MODEL_IN_DB='True'` in your env to enable this feature.")]
    StorageDisabled,
    #[error("the config database is not reachable")]
    DatabaseUnavailable,
    #[error("{0}")]
    Internal(String),
    #[error("the uploads directory could not be created")]
    UploadsDirectory {
        #[source]
        source: io::Error,
    },
    #[error("the logo file could not be written")]
    LogoWrite {
        #[source]
        source: io::Error,
    },
    #[error("the caller principal could not be decoded")]
    Principal {
        #[source]
        source: serde_json::Error,
    },
    #[error("the environment value is not a valid URL")]
    UrlSyntax {
        #[source]
        source: UrlSyntaxError,
    },
    #[error("the stored UI theme config is not valid")]
    StoredTheme {
        #[source]
        source: serde_path_to_error::Error<serde_json::Error>,
    },
}

impl From<ConfigOverlayPortError> for ThemeError {
    fn from(error: ConfigOverlayPortError) -> Self {
        match error {
            ConfigOverlayPortError::DatabaseUnavailable => Self::DatabaseUnavailable,
            ConfigOverlayPortError::Reload | ConfigOverlayPortError::PassThrough => {
                Self::Internal("the config could not be reloaded".to_owned())
            }
        }
    }
}

impl From<ThemeStorageError> for ThemeError {
    fn from(error: ThemeStorageError) -> Self {
        match error {
            ThemeStorageError::DatabaseUnavailable => Self::DatabaseUnavailable,
            ThemeStorageError::Save => Self::Internal("the config could not be saved".to_owned()),
        }
    }
}

impl From<ThemeDecodeError> for ThemeError {
    fn from(error: ThemeDecodeError) -> Self {
        let (field, kind, message) = match error {
            ThemeDecodeError::Missing => (None, "missing", MISSING_FIELD),
            ThemeDecodeError::Json(_) => (None, "json_invalid", JSON_DECODE_ERROR),
            ThemeDecodeError::NotAnObject => (None, "model_attributes_type", NOT_A_DICT),
            ThemeDecodeError::Field { field, .. } => (Some(field), "string_type", INVALID_STRING),
        };
        Self::Unprocessable {
            field,
            kind,
            message,
        }
    }
}

#[derive(Serialize)]
struct TextDetail<'detail> {
    detail: &'detail str,
}

struct TextResponse(StatusCode, &'static str);

impl IntoResponse for TextResponse {
    fn into_response(self) -> Response {
        let Self(status, detail) = self;
        let body = TextDetail { detail };
        (status, Json(body)).into_response()
    }
}

#[derive(Serialize)]
struct ObjectDetail {
    detail: ErrorDetail,
}

#[derive(Serialize)]
struct ErrorDetail {
    error: String,
}

#[derive(Serialize)]
struct ValidationBody {
    detail: Vec<ValidationItem>,
}

#[derive(Serialize)]
struct ValidationItem {
    #[serde(rename = "type")]
    kind: &'static str,
    loc: Vec<String>,
    msg: String,
}

// otel_unhandled_exception_handler's body: no param or code fields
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

impl IntoResponse for ThemeError {
    fn into_response(self) -> Response {
        match self {
            Self::Unauthorized => {
                TextResponse(StatusCode::UNAUTHORIZED, AUTHENTICATION_REQUIRED).into_response()
            }
            Self::UploadForbidden => {
                TextResponse(StatusCode::FORBIDDEN, UPLOAD_FORBIDDEN).into_response()
            }
            Self::InvalidFileType => {
                TextResponse(StatusCode::BAD_REQUEST, INVALID_FILE_TYPE).into_response()
            }
            Self::FileTooLarge => {
                TextResponse(StatusCode::BAD_REQUEST, FILE_TOO_LARGE).into_response()
            }
            Self::Multipart => {
                TextResponse(StatusCode::BAD_REQUEST, INVALID_MULTIPART).into_response()
            }
            Self::InvalidUrl(error) => error_detail(StatusCode::BAD_REQUEST, error),
            Self::Unprocessable {
                field,
                kind,
                message,
            } => validation_detail(field.as_deref(), kind, message),
            Self::StorageDisabled => error_detail(
                StatusCode::INTERNAL_SERVER_ERROR,
                STORAGE_DISABLED.to_owned(),
            ),
            Self::DatabaseUnavailable => database_unavailable(),
            Self::Internal(message) => unhandled_error("internal", &message),
            Self::UploadsDirectory { source } => unhandled_error("uploads_directory", &source),
            Self::LogoWrite { source } => unhandled_error("logo_write", &source),
            Self::Principal { source } => unhandled_error("principal", &source),
            Self::UrlSyntax { source } => unhandled_error("url_syntax", &source),
            Self::StoredTheme { source } => unhandled_error("stored_theme", &source),
        }
    }
}

fn error_detail(status: StatusCode, error: String) -> Response {
    let body = ObjectDetail {
        detail: ErrorDetail { error },
    };
    (status, Json(body)).into_response()
}

// FastAPI's RequestValidationError body, with the pydantic type of the failure that occurred
fn validation_detail(field: Option<&str>, kind: &'static str, message: &'static str) -> Response {
    let mut loc = vec!["body".to_owned()];
    loc.extend(field.map(str::to_owned));
    let body = ValidationBody {
        detail: vec![ValidationItem {
            kind,
            loc,
            msg: message.to_owned(),
        }],
    };
    (StatusCode::UNPROCESSABLE_ENTITY, Json(body)).into_response()
}

// B1217's projection, whose status is the 503 constant
fn database_unavailable() -> Response {
    let unavailable = service_unavailable_error(&Chain::default());
    let body = ErrorResponse {
        error: ErrorObject {
            message: unavailable.message,
            error_type: WireField::Text(unavailable.error_type.to_owned()),
            param: WireField::Text(unavailable.param.to_owned()),
            code: WireField::Text(unavailable.code.to_owned()),
        },
    };
    (StatusCode::SERVICE_UNAVAILABLE, Json(body)).into_response()
}

fn unhandled_error(context: &'static str, error: &dyn Display) -> Response {
    tracing::error!(context = %context, error = %error, "the UI theme request failed");
    let body = InternalBody {
        error: InternalMessage {
            message: INTERNAL_MESSAGE,
            error_type: INTERNAL_TYPE,
        },
    };
    (StatusCode::INTERNAL_SERVER_ERROR, Json(body)).into_response()
}
