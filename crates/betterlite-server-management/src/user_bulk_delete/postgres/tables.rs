use async_trait::async_trait;
use betterlite_db::identity_rows::key::LiteLLMVerificationToken;
use betterlite_db::key_repository::decode::decode_token_record;

// ast-grep-ignore: no-long-names
use crate::key_archive::persist_deleted_verification_tokens;

use super::{PostgresBatchTables, query_texts, sql};
use crate::user_bulk_delete::error::UserBatchError;
use crate::user_bulk_delete::tables::UserBatchTables;
use betterlite_server_base::audit_events::identity::CallerIdentity;

#[async_trait]
impl UserBatchTables for PostgresBatchTables<'_, '_> {
    async fn existing_teams(&self, team_ids: &[String]) -> Result<Vec<String>, UserBatchError> {
        query_texts(self.session, sql::EXISTING_TEAMS_SQL, &[&team_ids])
            .await
            .map_err(UserBatchError::from)
    }

    async fn user_keys(
        &self,
        user_ids: &[String],
    ) -> Result<Vec<LiteLLMVerificationToken>, UserBatchError> {
        let texts = query_texts(self.session, sql::USER_KEYS_SQL, &[&user_ids]).await?;
        let mut keys = Vec::with_capacity(texts.len());
        for text in &texts {
            keys.push(decode_token_record(text.as_bytes())?);
        }
        Ok(keys)
    }

    async fn archive_user_tokens(
        &self,
        keys: &[LiteLLMVerificationToken],
        caller: &CallerIdentity,
        changed_by: Option<&str>,
    ) -> Result<(), UserBatchError> {
        // ast-grep-ignore: no-long-names
        persist_deleted_verification_tokens(self.session, keys, caller, changed_by, self.clock)
            .await?;
        Ok(())
    }

    async fn delete_user_keys(&self, user_ids: &[String]) -> Result<(), UserBatchError> {
        self.execute(sql::DELETE_USER_KEYS_SQL, &[&user_ids]).await
    }

    async fn delete_invitations(&self, user_ids: &[String]) -> Result<(), UserBatchError> {
        self.execute(sql::DELETE_INVITATIONS_SQL, &[&user_ids])
            .await
    }

    async fn delete_org_memberships(&self, user_ids: &[String]) -> Result<(), UserBatchError> {
        self.execute(sql::DELETE_ORG_MEMBERSHIPS_SQL, &[&user_ids])
            .await
    }

    async fn delete_team_memberships(&self, user_ids: &[String]) -> Result<(), UserBatchError> {
        self.execute(sql::DELETE_TEAM_MEMBERSHIPS_SQL, &[&user_ids])
            .await
    }

    async fn delete_users(&self, user_ids: &[String]) -> Result<(), UserBatchError> {
        self.execute(sql::DELETE_USERS_SQL, &[&user_ids]).await
    }
}
