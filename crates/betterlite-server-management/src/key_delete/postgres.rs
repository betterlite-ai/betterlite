use async_trait::async_trait;
use betterlite_auth::auth_invalidation::AuthInvalidation;
use betterlite_db::auxiliary_repository::repository::PrismaClient;
use betterlite_db::database_replica::availability::Availability;
use betterlite_db::database_replica::pinned::WriterPinnedClient;
use betterlite_db::identity_rows::key::LiteLLMVerificationToken;
use betterlite_db::key_hash::KeyHash;
use betterlite_db::key_repository::VerificationTokenRepository;
use betterlite_db::key_repository::decode::decode_token_record;
use betterlite_db::postgres_store::errors::backend;
use betterlite_db::postgres_store::session::PostgresStore;
use betterlite_db::table_ops::deletes::TableDeletes as _;
use betterlite_db::team_repository::repository::{TeamDatabase, TeamRepository};
use betterlite_db::team_rows::team::LiteLLMTeamTable;
use secrecy::SecretString;

use super::caller::DeleteCaller;
use super::client::{PostgresKeyDeleteClient, TokenTableOps};
use super::error::KeyDeleteError;
use super::ports::{KeyDeleteTables, KeyGroupSync, KeyInvalidation};
use crate::access_group_sync::key::postgres::PostgresKeyMembership;
use crate::access_group_sync::key::sync_key_access_groups;
use crate::key_archive::clock::ArchiveClock;
// ast-grep-ignore: no-long-names
use crate::key_archive::persist_deleted_verification_tokens;

const FIND_ALIASES_SQL: &str = r#"SELECT row_to_json(entry)::TEXT FROM "LiteLLM_VerificationToken" AS entry WHERE entry."key_alias" = ANY($1::TEXT[])"#;

pub struct PostgresKeyDelete<'deps> {
    pub store: &'deps PostgresStore,
    pub clock: &'deps dyn ArchiveClock,
}

#[async_trait]
impl KeyDeleteTables for PostgresKeyDelete<'_> {
    async fn find_by_tokens(
        &self,
        hashed_tokens: &[String],
    ) -> Result<Vec<LiteLLMVerificationToken>, KeyDeleteError> {
        let client = PostgresKeyDeleteClient { store: self.store };
        let repository = VerificationTokenRepository {
            database: Some(WriterPinnedClient::Writer(&client)),
        };
        let keys = hashed_tokens
            .iter()
            .map(|token| KeyHash::from(token.as_str()))
            .collect();
        repository
            .find_many_in(keys)
            .await
            .map_err(KeyDeleteError::Read)
    }

    async fn find_by_aliases(
        &self,
        key_aliases: &[String],
    ) -> Result<Vec<LiteLLMVerificationToken>, KeyDeleteError> {
        // the typed token filters compare one value, so only the alias list keeps its statement
        let client = self
            .store
            .session()
            .await
            .map_err(KeyDeleteError::Database)?;
        let rows = client
            .query(FIND_ALIASES_SQL, &[&key_aliases])
            .await
            .map_err(backend)
            .map_err(KeyDeleteError::Database)?;
        let mut keys = Vec::with_capacity(rows.len());
        for row in &rows {
            let text: String = row
                .try_get(0)
                .map_err(backend)
                .map_err(KeyDeleteError::Database)?;
            keys.push(decode_token_record(text.as_bytes()).map_err(KeyDeleteError::Decode)?);
        }
        Ok(keys)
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
            .map_err(KeyDeleteError::Team)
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
        let tables = TokenTableOps::new(self.store);
        let tokens: Vec<SecretString> = hashed_tokens
            .iter()
            .map(|token| SecretString::from(token.as_str()))
            .collect();
        let deleted = tables
            .operations()
            .delete_keys(&tokens, None)
            .await
            .map_err(KeyDeleteError::Table)?;
        Ok(Some(deleted))
    }

    async fn delete_token(&self, hashed_token: Option<&str>) -> Result<(), KeyDeleteError> {
        let Some(token) = hashed_token else {
            return Ok(());
        };
        let tables = TokenTableOps::new(self.store);
        let tokens = [SecretString::from(token)];
        tables
            .operations()
            .delete_keys(&tokens, None)
            .await
            .map_err(KeyDeleteError::Table)?;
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
