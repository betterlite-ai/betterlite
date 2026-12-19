use betterlite_db::key_repository::decode::TokenDecodeError;
use betterlite_db::postgres_store::errors::DbError;

// _set_user_keys_blocked: a failed read leaves every row alone, and a failed write leaves the rows before it changed and unevicted.
#[derive(Debug, thiserror::Error)]
pub enum ScimKeyBlockError {
    #[error("the SCIM key rows for the user could not be read")]
    Read(#[source] ScimKeyRowError),
    #[error("the SCIM key block could not be written")]
    Write(#[source] ScimKeyRowError),
    #[error("a SCIM key row carries no token")]
    MissingToken,
}

#[derive(Debug, thiserror::Error)]
pub enum ScimKeyRowError {
    #[error(transparent)]
    Session(#[from] DbError),
    #[error("the key statement failed")]
    Statement(#[source] tokio_postgres::Error),
    #[error("the key row did not decode")]
    Decode(#[source] TokenDecodeError),
    #[error("the key metadata could not be encoded")]
    Encode(#[source] serde_json::Error),
}
