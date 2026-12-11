use axum::{
    Json,
    extract::rejection::BytesRejection,
    http::StatusCode,
    response::{IntoResponse, Response},
};
use betterlite_db::auxiliary_repository::repository::TableError;
use betterlite_secret_managers::{
    cyberark::error::CyberArkError, secret_read_dispatch::http_transport::HttpError,
};
use betterlite_server_base::{error_body::unauthenticated, json_body::BodyError};
use betterlite_server_management::config_override_support::{
    decode::{OverrideDecodeError, StoredOverrideError},
    persist::PersistOverrideError,
    state::SecretManagerInitError,
};
use serde::Serialize;
use std::fmt;

#[derive(thiserror::Error)]
pub(super) enum RouteError {
    #[error("Authentication is required")]
    Unauthenticated,
    #[error("Only admin users can {0}")]
    Forbidden(&'static str),
    #[error(
        "DB not connected. This endpoint needs a database; set DATABASE_URL to a PostgreSQL connection string (postgresql://...) to enable it. See https://docs.litellm.ai/docs/proxy/virtual_keys"
    )]
    NoDatabase,
    #[error("CyberArk API Base is required")]
    Address,
    #[error(
        "At least one authentication method is required: provide an API Key, or both Client Certificate and Client Key"
    )]
    Credentials,
    #[error("CyberArk is not configured. Save a configuration first.")]
    NotCyberArk,
    #[error("Failed to initialize secret manager")]
    Initialize(#[source] SecretManagerInitError),
    #[error("Failed to persist CyberArk configuration")]
    Persist(#[from] PersistOverrideError),
    #[error("CyberArk authentication failed")]
    Login(#[source] CyberArkError<HttpError>),
    #[error("CyberArk token validation failed")]
    Probe(#[source] HttpError),
    #[error("CyberArk token validation failed")]
    ProbeStatus,
    #[error("Invalid request body")]
    Body(#[from] BytesRejection),
    #[error("Invalid CyberArk configuration")]
    Decode(#[from] OverrideDecodeError),
    #[error("Invalid stored configuration")]
    Stored(#[from] StoredOverrideError),
    #[error("CyberArk database operation failed")]
    Database(#[from] TableError),
}
#[derive(Serialize)]
struct Detail {
    detail: String,
}
#[derive(Serialize)]
struct Internal {
    error: InternalMessage,
}
#[derive(Serialize)]
struct InternalMessage {
    message: &'static str,
    #[serde(rename = "type")]
    kind: &'static str,
}
impl IntoResponse for RouteError {
    fn into_response(self) -> Response {
        let detail = self.to_string();
        let status = match self {
            Self::Unauthenticated => return unauthenticated(),
            Self::Body(source) => return source.into_response(),
            Self::Forbidden(_) => StatusCode::FORBIDDEN,
            Self::Address | Self::Credentials | Self::NotCyberArk => StatusCode::BAD_REQUEST,
            Self::Login(_) | Self::Probe(_) | Self::ProbeStatus => StatusCode::BAD_GATEWAY,
            Self::Decode(source) => return validation(source).into_response(),
            Self::NoDatabase | Self::Initialize(_) | Self::Persist(_) => {
                StatusCode::INTERNAL_SERVER_ERROR
            }
            Self::Stored(_) | Self::Database(_) => {
                return (
                    StatusCode::INTERNAL_SERVER_ERROR,
                    Json(Internal {
                        error: InternalMessage {
                            message: "Internal server error",
                            kind: "internal_server_error",
                        },
                    }),
                )
                    .into_response();
            }
        };
        (status, Json(Detail { detail })).into_response()
    }
}
fn validation(source: OverrideDecodeError) -> BodyError {
    let mut path = vec!["body".to_owned()];
    if let OverrideDecodeError::Field { source: field, .. } = source {
        path.push(field.path().to_string());
    }
    let parts: Vec<&str> = path.iter().map(String::as_str).collect();
    BodyError::value_error(
        &parts,
        "Expected a JSON object with string or null fields".to_owned(),
    )
}
impl fmt::Debug for RouteError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(formatter, "{self}")
    }
}
