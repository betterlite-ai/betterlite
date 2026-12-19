use crate::auxiliary_repository::repository::TableError;

#[derive(Debug, thiserror::Error)]
pub enum PostgresTableError {
    #[error(transparent)]
    Table(#[from] TableError),
    #[error("the table clause for {clause} is not supported")]
    UnsupportedClause { clause: String },
    #[error("the table statement needs a filter")]
    MissingFilter,
    #[error("the table clause has no columns")]
    NoColumns,
    #[error("the table clause is not valid JSON")]
    Json {
        #[source]
        source: serde_json::Error,
    },
}
