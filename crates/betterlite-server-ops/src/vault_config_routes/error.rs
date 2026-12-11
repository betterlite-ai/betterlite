use axum::{
    Json,
    extract::rejection::BytesRejection,
    http::StatusCode,
    response::{IntoResponse, Response},
};
use betterlite_db::auxiliary_repository::repository::TableError;
use betterlite_secret_managers::{
    secret_read_dispatch::http_transport::HttpError, vault::error::VaultError,
};
use betterlite_server_base::{error_body::unauthenticated, json_body::BodyError};
use betterlite_server_management::{
    config_override_support::{
        decode::{OverrideDecodeError, StoredOverrideError},
        persist::ConfigOverrideStoreError,
        state::SecretManagerInitError,
    },
    env_value_codec::EnvValueCodecError,
};
use serde::Serialize;
use std::fmt;

#[derive(thiserror::Error)]
pub(super) enum RouteError {
    #[error("Authentication is required")]
    Unauthenticated,
    #[error("Unable to read the request body")]
    Body(#[from] BytesRejection),
    #[error("Only admin users can {0}")]
    Forbidden(&'static str),
    #[error(
        "DB not connected. This endpoint needs a database; set DATABASE_URL to a PostgreSQL connection string (postgresql://...) to enable it. See https://docs.litellm.ai/docs/proxy/virtual_keys"
    )]
    NoDatabase,
    #[error("Vault Address is required")]
    Address,
    #[error(
        "At least one authentication method is required: provide a Token, both AppRole Role ID and Secret ID, or both Client Certificate and Client Key"
    )]
    Authentication,
    #[error("Hashicorp Vault is not configured. Save a configuration first.")]
    NotVault,
    #[error("Failed to initialize Vault")]
    Initialize(#[source] SecretManagerInitError),
    #[error("Vault authentication failed")]
    Login(#[source] VaultError<HttpError>),
    #[error("Vault token validation failed")]
    Probe(#[source] HttpError),
    #[error("Vault token validation failed")]
    ProbeStatus,
    #[error("Invalid Vault request")]
    Decode(#[from] OverrideDecodeError),
    #[error("Invalid stored Vault configuration")]
    Stored(#[from] StoredOverrideError),
    #[error("Vault database operation failed")]
    Database(#[from] TableError),
    #[error("Vault persistence failed")]
    Persist(#[from] ConfigOverrideStoreError),
    #[error("Vault encryption failed")]
    Encrypt(#[from] EnvValueCodecError),
    #[error("Vault configuration serialization failed")]
    Serialize(#[from] serde_json::Error),
}
#[derive(Serialize)]
struct Detail {
    detail: String,
}
impl IntoResponse for RouteError {
    fn into_response(self) -> Response {
        let detail = self.to_string();
        let status = match self {
            Self::Unauthenticated => return unauthenticated(),
            Self::Body(error) => return error.into_response(),
            Self::Forbidden(_) => StatusCode::FORBIDDEN,
            Self::Address | Self::Authentication | Self::NotVault => StatusCode::BAD_REQUEST,
            Self::Login(_) | Self::Probe(_) | Self::ProbeStatus => StatusCode::BAD_GATEWAY,
            Self::Decode(error) => return validation_error(&error).into_response(),
            Self::NoDatabase | Self::Initialize(_) => StatusCode::INTERNAL_SERVER_ERROR,
            Self::Stored(_)
            | Self::Database(_)
            | Self::Persist(_)
            | Self::Encrypt(_)
            | Self::Serialize(_) => {
                let body = InternalBody {
                    error: InternalMessage {
                        message: "Internal server error",
                        error_type: "internal_server_error",
                    },
                };
                return (StatusCode::INTERNAL_SERVER_ERROR, Json(body)).into_response();
            }
        };
        (status, Json(Detail { detail })).into_response()
    }
}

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

fn validation_error(error: &OverrideDecodeError) -> BodyError {
    match error {
        OverrideDecodeError::Field { source, .. } => BodyError::value_error(
            &["body", &source.path().to_string()],
            "Expected a string or null".to_owned(),
        ),
        OverrideDecodeError::Json(_) => {
            BodyError::value_error(&["body"], "Invalid JSON".to_owned())
        }
        OverrideDecodeError::NotAnObject => {
            BodyError::value_error(&["body"], "Expected an object".to_owned())
        }
    }
}

impl fmt::Debug for RouteError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{self}")
    }
}
