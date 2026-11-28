use async_trait::async_trait;
use betterlite_db::identity_rows::key::LiteLLMVerificationToken;
use betterlite_db::identity_rows::user::LiteLLMUserTable;
use betterlite_db::key_repository::decode::decode_token_record;
use betterlite_db::postgres_store::errors::backend;
use betterlite_db::team_repository::repository::TeamRepository;
use betterlite_db::team_rows::member::Member;
use betterlite_db::user_repository::projection::decode_user_record;

// ast-grep-ignore: no-long-names
use crate::key_archive::persist_deleted_verification_tokens;

use super::{PostgresBatchTables, query_texts, sql};
use crate::access_group_sync::team::TEAM_ADVISORY_LOCK_SQL;
use crate::audit_events::identity::CallerIdentity;
use crate::bulk_team_removal::error::BulkRemovalError;
use crate::bulk_team_removal::removal::RemovalTables;

#[async_trait]
impl RemovalTables for PostgresBatchTables<'_, '_> {
    async fn lock_team(&self, team_id: &str) -> Result<(), BulkRemovalError> {
        self.session
            .query(TEAM_ADVISORY_LOCK_SQL, &[&team_id])
            .await
            .map_err(backend)?;
        Ok(())
    }

    async fn roster(&self, team_id: &str) -> Result<Option<Vec<Member>>, BulkRemovalError> {
        TeamRepository::get_members_with_roles_locked(self.session, team_id)
            .await
            .map_err(BulkRemovalError::from)
    }

    async fn users(
        &self,
        user_ids: &[String],
        user_emails: &[String],
    ) -> Result<Vec<LiteLLMUserTable>, BulkRemovalError> {
        let texts = query_texts(
            self.session,
            sql::REQUESTED_USERS_SQL,
            &[&user_ids, &user_emails],
        )
        .await?;
        let mut users = Vec::with_capacity(texts.len());
        for text in &texts {
            users.push(decode_user_record(text.as_bytes())?.ok_or(BulkRemovalError::MissingRow)?);
        }
        Ok(users)
    }

    async fn tokens(
        &self,
        team_id: &str,
        user_ids: &[String],
    ) -> Result<Vec<LiteLLMVerificationToken>, BulkRemovalError> {
        let texts = query_texts(self.session, sql::TEAM_KEYS_SQL, &[&team_id, &user_ids]).await?;
        let mut keys = Vec::with_capacity(texts.len());
        for text in &texts {
            keys.push(decode_token_record(text.as_bytes())?);
        }
        Ok(keys)
    }

    async fn write_roster(&self, team_id: &str, kept: &[Member]) -> Result<(), BulkRemovalError> {
        let roster = serde_json::to_string(kept)?;
        self.execute_removal(sql::WRITE_ROSTER_SQL, &[&team_id, &roster])
            .await
    }

    async fn write_user_teams(
        &self,
        user_id: &str,
        teams: &[String],
    ) -> Result<(), BulkRemovalError> {
        self.execute_removal(sql::WRITE_TEAMS_SQL, &[&user_id, &teams])
            .await
    }

    async fn delete_memberships(
        &self,
        team_id: &str,
        user_ids: &[String],
    ) -> Result<(), BulkRemovalError> {
        self.execute_removal(sql::DELETE_TEAM_MEMBERS_SQL, &[&team_id, &user_ids])
            .await
    }

    async fn archive_tokens(
        &self,
        keys: &[LiteLLMVerificationToken],
        caller: &CallerIdentity,
    ) -> Result<(), BulkRemovalError> {
        persist_deleted_verification_tokens(self.session, keys, caller, None, self.clock)
            .await
            .map_err(BulkRemovalError::from)
    }

    async fn delete_tokens(
        &self,
        team_id: &str,
        user_ids: &[String],
    ) -> Result<(), BulkRemovalError> {
        self.execute_removal(sql::DELETE_TEAM_KEYS_SQL, &[&team_id, &user_ids])
            .await
    }
}
