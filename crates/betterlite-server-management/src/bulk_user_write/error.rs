use std::convert::Infallible;

use betterlite_core::duration::error::DurationError;
use betterlite_db::database_faults::{ErrorType, is_infrastructure_error};
use betterlite_db::postgres_store::errors::DbError;
use betterlite_db::team_repository::decoder::TeamRecordError;

// the write-side failures B793 turns into per-row text; only a Database fault can mean the outage took the batch
#[derive(Debug, thiserror::Error)]
pub enum BulkWriteError {
    #[error("{source}")]
    Database {
        #[source]
        source: DbError<Infallible>,
        error_type: ErrorType,
    },
    #[error("{source}")]
    Store {
        #[source]
        source: TeamRecordError,
    },
    #[error("Team id={team_id} does not exist")]
    TeamNotFound { team_id: String },
    #[error("{source}")]
    Payload {
        #[source]
        source: serde_json::Error,
    },
    #[error("{source}")]
    ResetTime {
        #[source]
        source: DurationError,
    },
    #[error("no team write for {team_id}")]
    MissingTeamWrite { team_id: String },
}

impl BulkWriteError {
    // is_database_infrastructure_error: an outage may have landed the whole batch, a data error never did
    #[must_use]
    pub const fn is_infrastructure(&self) -> bool {
        match self {
            Self::Database { error_type, .. } => is_infrastructure_error(*error_type),
            Self::Store { .. }
            | Self::TeamNotFound { .. }
            | Self::Payload { .. }
            | Self::ResetTime { .. }
            | Self::MissingTeamWrite { .. } => false,
        }
    }

    // the class name LiteLLM logs beside a best-effort failure, without its message
    #[must_use]
    pub const fn kind(&self) -> &'static str {
        match self {
            Self::Database { .. } => "Database",
            Self::Store { .. } | Self::MissingTeamWrite { .. } => "Store",
            Self::TeamNotFound { .. } => "TeamNotFound",
            Self::Payload { .. } | Self::ResetTime { .. } => "Payload",
        }
    }
}
