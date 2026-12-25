use std::convert::Infallible;

use betterlite_auth::auth_invalidation::error::InvalidationError;
use betterlite_auth::auth_key_lookup::jwt::JwtError;
use betterlite_db::key_repository::TokenRepositoryError;
use betterlite_db::key_repository::decode::TokenDecodeError;
use betterlite_db::postgres_store::errors::DbError;
use betterlite_db::table_ops::TableOpsError;
use betterlite_db::team_repository::repository::TeamQueryError;

use crate::access_group_sync::key::KeySyncError;
use crate::key_archive::KeyArchiveError;

#[derive(Debug, thiserror::Error)]
pub enum KeyDeleteError {
    #[error("Not connected to DB!")]
    NoDatabase,
    #[error("No keys found")]
    NoKeysFound,
    #[error("You are not authorized to delete this key")]
    NotAuthorized,
    #[error("Failed to delete keys got None response from delete_verification_token")]
    NullDeleteResult,
    #[error("Invalid request type")]
    InvalidRequest,
    #[error("the caller fields could not be read")]
    Caller(#[source] serde_json::Error),
    #[error("the database call failed")]
    Database(#[source] DbError),
    #[error("the key row did not decode")]
    Decode(#[source] TokenDecodeError),
    #[error("the key rows could not be read")]
    Read(#[source] TokenRepositoryError<Infallible>),
    #[error("the key rows could not be deleted")]
    Table(#[source] TableOpsError<Infallible>),
    #[error("the key rows could not be archived")]
    Archive(#[source] KeyArchiveError),
    #[error("the team could not be read")]
    Team(#[source] TeamQueryError),
    #[error("the JWT key mapping cache keys could not be read")]
    Jwt(#[source] JwtError),
    #[error("the cache eviction failed")]
    Invalidation(#[source] InvalidationError),
    #[error("the key access groups could not be synchronized")]
    GroupSync(#[source] KeySyncError),
}

impl KeyDeleteError {
    // handle_exception_on_proxy keeps the HTTPException status and turns everything else into 500
    #[must_use]
    pub const fn status_code(&self) -> u16 {
        match self {
            Self::NoKeysFound => 404,
            Self::NotAuthorized => 403,
            Self::NoDatabase
            | Self::NullDeleteResult
            | Self::InvalidRequest
            | Self::Caller(_)
            | Self::Database(_)
            | Self::Decode(_)
            | Self::Read(_)
            | Self::Table(_)
            | Self::Archive(_)
            | Self::Team(_)
            | Self::Jwt(_)
            | Self::Invalidation(_)
            | Self::GroupSync(_) => 500,
        }
    }

    // the detail LiteLLM raises before handle_exception_on_proxy sees it
    #[must_use]
    pub fn detail(&self) -> String {
        match self {
            Self::NoKeysFound => "No keys found".to_owned(),
            Self::NotAuthorized => "You are not authorized to delete this key".to_owned(),
            Self::NoDatabase => "Not connected to DB!".to_owned(),
            Self::NullDeleteResult
            | Self::InvalidRequest
            | Self::Caller(_)
            | Self::Database(_)
            | Self::Decode(_)
            | Self::Read(_)
            | Self::Table(_)
            | Self::Archive(_)
            | Self::Team(_)
            | Self::Jwt(_)
            | Self::Invalidation(_)
            | Self::GroupSync(_) => self.to_string(),
        }
    }
}
