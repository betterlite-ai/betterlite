use betterlite_db::auxiliary_repository::repository::TableError;
use betterlite_db::postgres_store::errors::DbError;

#[derive(Debug, thiserror::Error)]
pub enum TagWriteError {
    // The HTTPException detail a route's catch-all rethrows; the budget port carries text because spend depends on this crate.
    #[error("{detail}")]
    Detail { detail: String },
    #[error("{0}")]
    Database(#[source] DbError),
    #[error("{0}")]
    Table(#[source] TableError),
    #[error("{0}")]
    Encode(#[source] serde_json::Error),
    #[error("{0}")]
    Decode(#[source] serde_json::Error),
}

impl TagWriteError {
    // The HTTP body the route answers, as KeyDeleteError::detail renders its own texts.
    #[must_use]
    pub fn detail(&self) -> String {
        match self {
            Self::Detail { detail } => detail.clone(),
            Self::Database(source) => source.to_string(),
            Self::Table(source) => source.to_string(),
            Self::Encode(source) => source.to_string(),
            Self::Decode(source) => source.to_string(),
        }
    }
}
