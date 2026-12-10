use betterlite_auth::auth_team_lookup::error::TeamLookupError;
use betterlite_cache::backend::BackendError;
use betterlite_core::duration::error::DurationError;
use betterlite_db::database_faults;
use betterlite_db::postgres_store::errors::DbError;
use betterlite_server_base::key_fields::error::DecodeError;
use rust_decimal::Decimal;

// The errors reset_key_spend_fn raises: LiteLLM's HTTPException details, the team lookup's own exception, and the exceptions its final except hands to B2400.
#[derive(Debug, thiserror::Error)]
pub enum KeySpendResetError {
    #[error("DB not connected. prisma_client is None")]
    NoDatabase,
    #[error("Key {key} not found.")]
    KeyNotFound { key: String },
    #[error("{message}")]
    BadRequest { message: String },
    #[error("You must be a proxy admin or team admin to reset key spend")]
    AccessDenied,
    #[error("Failed to update key spend")]
    UpdateFailed,
    // FastAPI request validation runs before the handler, so B8411's contract failure is a 422
    #[error("{message}")]
    RequestValidation { message: String },
    #[error(transparent)]
    Team(#[from] TeamLookupError),
    #[error(transparent)]
    Database(#[from] ResetDatabaseError),
    #[error(transparent)]
    Counter(#[from] CounterError),
    #[error(transparent)]
    Duration(#[from] DurationError),
    #[error(transparent)]
    Windows(#[from] DecodeError),
    #[error(transparent)]
    Json(#[from] serde_json::Error),
    #[error("the reset spend {0} has no finite cache form")]
    SpendOutOfRange(Decimal),
    #[error("the window reset time is out of range")]
    WindowOverflow,
}

impl KeySpendResetError {
    // the status of an HTTPException the handler raises; None is the final except, which B2400 projects
    #[must_use]
    pub const fn status(&self) -> Option<u16> {
        match self {
            Self::NoDatabase | Self::UpdateFailed => Some(500_u16),
            Self::KeyNotFound { .. } => Some(404_u16),
            Self::BadRequest { .. } => Some(400_u16),
            Self::AccessDenied => Some(403_u16),
            Self::RequestValidation { .. } => Some(422_u16),
            Self::Team(_)
            | Self::Database(_)
            | Self::Counter(_)
            | Self::Duration(_)
            | Self::Windows(_)
            | Self::Json(_)
            | Self::SpendOutOfRange(_)
            | Self::WindowOverflow => None,
        }
    }
}

// A failed store step keeps its cause; the handler's final except turns it into the gateway's 500.
#[derive(Debug, thiserror::Error)]
pub enum ResetDatabaseError {
    #[error(transparent)]
    Session(#[from] DbError),
    // a zero-row UPDATE raises no driver error, so the P2025 shape comes from the same fault type team_window_reset uses
    #[error(transparent)]
    Missing(#[from] database_faults::DbError),
    #[error(transparent)]
    Query(#[from] tokio_postgres::Error),
    #[error(transparent)]
    Decode(#[from] serde_json::Error),
}

// Their in-memory tiers refused the counter; the source lets a cache fault escape the handler.
#[derive(Debug, thiserror::Error)]
pub enum CounterError {
    #[error("the spend counter could not be held in memory")]
    Memory(#[from] BackendError),
}
