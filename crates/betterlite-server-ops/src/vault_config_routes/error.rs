use axum::{
    Json,
    http::StatusCode,
    response::{IntoResponse, Response},
};
use betterlite_db::auxiliary_repository::repository::TableError;
use betterlite_secret_managers::{
    secret_read_dispatch::http_transport::HttpError, vault::error::VaultError,
};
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
pub enum RouteError {
    #[error("Only proxy administrators can change Vault settings")]
    Forbidden,
    #[error("Database not connected. Please connect a database.")]
    NoDatabase,
    #[error("Vault address is required")]
    Address,
    #[error("A complete Vault authentication method is required")]
    Authentication,
    #[error("Hashicorp Vault is not configured")]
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
        let status = match &self {
            Self::Forbidden => StatusCode::FORBIDDEN,
            Self::Address | Self::Authentication | Self::NotVault => StatusCode::BAD_REQUEST,
            Self::Login(_) | Self::Probe(_) | Self::ProbeStatus => StatusCode::BAD_GATEWAY,
            Self::Decode(_) => StatusCode::UNPROCESSABLE_ENTITY,
            Self::NoDatabase
            | Self::Initialize(_)
            | Self::Stored(_)
            | Self::Database(_)
            | Self::Persist(_)
            | Self::Encrypt(_)
            | Self::Serialize(_) => StatusCode::INTERNAL_SERVER_ERROR,
        };
        (
            status,
            Json(Detail {
                detail: self.to_string(),
            }),
        )
            .into_response()
    }
}

impl fmt::Debug for RouteError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(formatter, "{self}")
    }
}
