use axum::http::StatusCode;
use betterlite_db::team_repository::decoder::TeamRecordError;
use betterlite_server_base::team_access::error::TeamAccessError;

use crate::team_fields::rows::RefreshError;
use crate::team_models::store::TeamModelStoreError;

// LiteLLM raises the first three as HTTPException and lets every other failure reach the generic 500 handler
#[derive(Debug, thiserror::Error)]
pub enum TeamModelsError {
    #[error("No db connected")]
    NoDatabase,
    #[error("Team not found, passed team_id={team_id}")]
    TeamNotFound { team_id: String },
    #[error("Only proxy admin or team admin can modify team models")]
    Forbidden,
    #[error("the team access lookup is unavailable")]
    AccessLookup,
    #[error(transparent)]
    Store(#[from] TeamModelStoreError),
    #[error(transparent)]
    Record(#[from] TeamRecordError),
    #[error(transparent)]
    Access(#[from] TeamAccessError),
    #[error(transparent)]
    Refresh(#[from] RefreshError),
}

impl TeamModelsError {
    #[must_use]
    pub const fn status_code(&self) -> StatusCode {
        match self {
            Self::TeamNotFound { .. } => StatusCode::NOT_FOUND,
            Self::Forbidden => StatusCode::FORBIDDEN,
            Self::NoDatabase
            | Self::AccessLookup
            | Self::Store(_)
            | Self::Record(_)
            | Self::Access(_)
            | Self::Refresh(_) => StatusCode::INTERNAL_SERVER_ERROR,
        }
    }

    // the {"error": ...} detail the three declared failures answer with, None for the generic 500
    #[must_use]
    pub fn detail(&self) -> Option<String> {
        match self {
            Self::NoDatabase | Self::Forbidden | Self::TeamNotFound { .. } => {
                Some(self.to_string())
            }
            Self::AccessLookup
            | Self::Store(_)
            | Self::Record(_)
            | Self::Access(_)
            | Self::Refresh(_) => None,
        }
    }
}
