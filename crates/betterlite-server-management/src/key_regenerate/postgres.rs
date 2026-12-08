use std::convert::Infallible;

use async_trait::async_trait;
use betterlite_db::identity_rows::key::LiteLLMVerificationToken;
use betterlite_db::key_repository::decode::decode_token_record;
use betterlite_db::postgres_store::errors::backend;
use betterlite_db::postgres_store::session::PostgresStore;

use super::ports::{KeyRowError, KeyRows};

// VerificationTokenRepository.find_unique(where={"token": hashed}), read as the row the route's guards need
const FIND_TOKEN_SQL: &str = r#"SELECT row_to_json(entry)::TEXT FROM "LiteLLM_VerificationToken" AS entry WHERE entry."token" = $1"#;

pub struct PostgresKeyRows<'deps> {
    pub store: &'deps PostgresStore,
}

#[async_trait]
impl KeyRows for PostgresKeyRows<'_> {
    async fn find(&self, hashed: &str) -> Result<Option<LiteLLMVerificationToken>, KeyRowError> {
        let client = self
            .store
            .session()
            .await
            .map_err(|source| KeyRowError::Read {
                message: source.to_string(),
            })?;
        let stored = client
            .query_opt(FIND_TOKEN_SQL, &[&hashed])
            .await
            .map_err(|source| KeyRowError::Read {
                message: backend::<Infallible>(source).to_string(),
            })?;
        stored
            .map(|row| {
                let text: String = row.try_get(0).map_err(|source| KeyRowError::Read {
                    message: backend::<Infallible>(source).to_string(),
                })?;
                decode_token_record(text.as_bytes()).map_err(KeyRowError::Decode)
            })
            .transpose()
    }
}
