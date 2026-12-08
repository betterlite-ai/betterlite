use betterlite_db::database_faults::{ErrorType, is_infrastructure_error};

// the write-side failures B793 turns into per-row text; only a Database fault can mean the outage took the batch
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum BulkWriteError {
    #[error("{message}")]
    Database {
        message: String,
        error_type: ErrorType,
    },
    #[error("{message}")]
    Store { message: String },
    #[error("Team id={team_id} does not exist")]
    TeamNotFound { team_id: String },
    #[error("{message}")]
    Payload { message: String },
}

impl BulkWriteError {
    // is_database_infrastructure_error: an outage may have landed the whole batch, a data error never did
    #[must_use]
    pub const fn is_infrastructure(&self) -> bool {
        match self {
            Self::Database { error_type, .. } => is_infrastructure_error(*error_type),
            Self::Store { .. } | Self::TeamNotFound { .. } | Self::Payload { .. } => false,
        }
    }

    // the class name LiteLLM logs beside a best-effort failure, without its message
    #[must_use]
    pub const fn kind(&self) -> &'static str {
        match self {
            Self::Database { .. } => "Database",
            Self::Store { .. } => "Store",
            Self::TeamNotFound { .. } => "TeamNotFound",
            Self::Payload { .. } => "Payload",
        }
    }
}
