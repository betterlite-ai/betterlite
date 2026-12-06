use async_trait::async_trait;
use betterlite_auth::auth_invalidation::AuthInvalidation;
use betterlite_db::auxiliary_repository::repository::PrismaClient;
use betterlite_db::database_replica::availability::Availability;
use betterlite_db::identity_rows::key::LiteLLMVerificationToken;
use betterlite_db::key_repository::decode::decode_token_record;
use betterlite_db::postgres_store::errors::backend;
use betterlite_db::postgres_store::session::PostgresStore;
use betterlite_db::team_repository::repository::{TeamDatabase, TeamRepository};
use betterlite_db::team_rows::team::LiteLLMTeamTable;

use super::caller::DeleteCaller;
use super::error::KeyDeleteError;
use super::ports::{KeyDeleteTables, KeyGroupSync, KeyInvalidation};
use crate::access_group_sync::key::postgres::PostgresKeyMembership;
use crate::access_group_sync::key::sync_key_access_groups;
use crate::key_archive::clock::ArchiveClock;
// ast-grep-ignore: no-long-names
use crate::key_archive::persist_deleted_verification_tokens;

const FIND_TOKENS_SQL: &str = r#"SELECT row_to_json(entry)::TEXT FROM "LiteLLM_VerificationToken" AS entry WHERE entry."token" = ANY($1::TEXT[])"#;
const FIND_ALIASES_SQL: &str = r#"SELECT row_to_json(entry)::TEXT FROM "LiteLLM_VerificationToken" AS entry WHERE entry."key_alias" = ANY($1::TEXT[])"#;
const DELETE_TOKENS_SQL: &str =
    r#"DELETE FROM "LiteLLM_VerificationToken" WHERE "token" = ANY($1::TEXT[]) RETURNING "token""#;
const DELETE_ONE_SQL: &str =
    r#"DELETE FROM "LiteLLM_VerificationToken" WHERE "token" = $1 RETURNING "token""#;

pub struct PostgresKeyDelete<'deps> {
    pub store: &'deps PostgresStore,
    pub clock: &'deps dyn ArchiveClock,
}

impl PostgresKeyDelete<'_> {
    async fn token_rows(
        &self,
        sql: &str,
        parameters: &[&(dyn tokio_postgres::types::ToSql + Sync)],
    ) -> Result<Vec<LiteLLMVerificationToken>, KeyDeleteError> {
        let client = self
            .store
            .session()
            .await
            .map_err(KeyDeleteError::Database)?;
        let rows = client
            .query(sql, parameters)
            .await
            .map_err(backend)
            .map_err(KeyDeleteError::Database)?;
        let mut keys = Vec::with_capacity(rows.len());
        for row in &rows {
            let text: String = row
                .try_get(0)
                .map_err(backend)
                .map_err(KeyDeleteError::Database)?;
            keys.push(decode_row(&text)?);
        }
        Ok(keys)
    }
}

#[async_trait]
impl KeyDeleteTables for PostgresKeyDelete<'_> {
    async fn find_by_tokens(
        &self,
        hashed_tokens: &[String],
    ) -> Result<Vec<LiteLLMVerificationToken>, KeyDeleteError> {
        self.token_rows(FIND_TOKENS_SQL, &[&hashed_tokens]).await
    }

    async fn find_by_aliases(
        &self,
        key_aliases: &[String],
    ) -> Result<Vec<LiteLLMVerificationToken>, KeyDeleteError> {
        self.token_rows(FIND_ALIASES_SQL, &[&key_aliases]).await
    }

    async fn find_team(&self, team_id: &str) -> Result<Option<LiteLLMTeamTable>, KeyDeleteError> {
        let repository = TeamRepository {
            database: TeamDatabase {
                db: self.store,
                writer_db: self.store,
            },
            use_writer: false,
        };
        repository
            .find_by_id(team_id)
            .await
            .map_err(|source| KeyDeleteError::Team(Box::new(source)))
    }

    async fn archive(
        &self,
        rows: &[LiteLLMVerificationToken],
        caller: &DeleteCaller,
        litellm_changed_by: Option<&str>,
    ) -> Result<(), KeyDeleteError> {
        // LiteLLM passes a pooled client here, never a transaction
        let client = self
            .store
            .session()
            .await
            .map_err(KeyDeleteError::Database)?;
        // ast-grep-ignore: no-long-names
        persist_deleted_verification_tokens(
            &client,
            rows,
            &caller.identity(),
            litellm_changed_by,
            self.clock,
        )
        .await
        .map_err(KeyDeleteError::Archive)
    }

    async fn delete_tokens(&self, hashed_tokens: &[String]) -> Result<Option<u64>, KeyDeleteError> {
        let client = self
            .store
            .session()
            .await
            .map_err(KeyDeleteError::Database)?;
        let deleted = client
            .execute(DELETE_TOKENS_SQL, &[&hashed_tokens])
            .await
            .map_err(backend)
            .map_err(KeyDeleteError::Database)?;
        Ok(Some(deleted))
    }

    async fn delete_token(&self, hashed_token: Option<&str>) -> Result<(), KeyDeleteError> {
        let client = self
            .store
            .session()
            .await
            .map_err(KeyDeleteError::Database)?;
        client
            .execute(DELETE_ONE_SQL, &[&hashed_token])
            .await
            .map_err(backend)
            .map_err(KeyDeleteError::Database)?;
        Ok(())
    }
}

// B878's key-object eviction and JWT mapping broadcast, as B777's two effects
pub struct AuthStoreInvalidation<'deps> {
    pub invalidation: &'deps AuthInvalidation,
}

#[async_trait]
impl KeyInvalidation for AuthStoreInvalidation<'_> {
    #[cfg_attr(test, mutants::skip)]
    async fn evict_jwt_mappings(&self, cache_keys: &[String]) -> Result<(), KeyDeleteError> {
        self.invalidation
            .transport
            .evict_and_broadcast(cache_keys, self.invalidation)
            .await;
        Ok(())
    }

    #[cfg_attr(test, mutants::skip)]
    async fn delete_key_object(&self, hashed_token: &str) -> Result<(), KeyDeleteError> {
        self.invalidation
            .delete_cache_key_object(hashed_token)
            .await;
        Ok(())
    }
}

// B819's detach from previous access groups, over the writer-pinned membership table
pub struct PostgresKeyGroups<'deps> {
    pub store: &'deps PostgresStore,
    pub availability: &'deps Availability,
    pub cache: &'deps AuthInvalidation,
}

#[async_trait]
impl KeyGroupSync for PostgresKeyGroups<'_> {
    #[cfg_attr(test, mutants::skip)]
    async fn detach(
        &self,
        key_token: &str,
        previous_access_group_ids: &[String],
    ) -> Result<(), KeyDeleteError> {
        let membership = PostgresKeyMembership {
            client: Some(PrismaClient {
                writer: self.store,
                reader: self.store,
                availability: self.availability,
            }),
        };
        sync_key_access_groups(
            &membership,
            self.cache,
            key_token,
            Some(previous_access_group_ids),
            None,
        )
        .await
        .map_err(KeyDeleteError::GroupSync)
    }
}

fn decode_row(text: &str) -> Result<LiteLLMVerificationToken, KeyDeleteError> {
    decode_token_record(text.as_bytes()).map_err(KeyDeleteError::Decode)
}
