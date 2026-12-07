use std::time::Duration;

use async_trait::async_trait;
use betterlite_auth::auth_invalidation::AuthInvalidation;
use betterlite_config::sections::settings::JsonValue;
use betterlite_db::identity_rows::key::LiteLLMVerificationToken;
use betterlite_db::identity_rows::user::LiteLLMUserTable;
use betterlite_db::key_repository::decode::decode_token_record;
use betterlite_db::postgres_store::errors::backend;
use betterlite_db::postgres_store::session::PostgresStore;
use betterlite_db::team_repository::decoder::{TeamRecord, decode_team_record};
use betterlite_db::team_repository::repository::TeamQueryError;
use betterlite_db::team_rows::team::LiteLLMTeamTable;
use serde::ser::Error as _;
use tokio::time::timeout;
use tokio_postgres::Transaction;
use tokio_postgres::types::ToSql;
use uuid::Uuid;

use super::error::TeamDeleteError;
use super::ports::TeamDeleteTables;
use crate::access_group_sync::team::{TEAM_ADVISORY_LOCK_SQL, sync_team_access_groups};
use crate::key_archive::clock::ArchiveClock;
// ast-grep-ignore: no-long-names
use crate::key_archive::persist_deleted_verification_tokens;
use crate::team_fields::tables::user_table;
use betterlite_server_base::audit_events::identity::CallerIdentity;

// Prisma hands LiteLLM an empty list for a NULL admins, members or models column, so the decoder sees one too
const FIND_TEAM_SQL: &str = "SELECT (to_jsonb(x) || jsonb_build_object('admins', COALESCE(to_jsonb(x.\"admins\"), '[]'::jsonb), 'members', COALESCE(to_jsonb(x.\"members\"), '[]'::jsonb), 'models', COALESCE(to_jsonb(x.\"models\"), '[]'::jsonb)))::text FROM (SELECT t.* FROM \"LiteLLM_TeamTable\" t WHERE t.\"team_id\" = $1) x";

const AUDIT_TEAM_SQL: &str = "SELECT (to_jsonb(x) || jsonb_build_object('admins', COALESCE(to_jsonb(x.\"admins\"), '[]'::jsonb), 'members', COALESCE(to_jsonb(x.\"members\"), '[]'::jsonb), 'models', COALESCE(to_jsonb(x.\"models\"), '[]'::jsonb), 'litellm_model_table', CASE WHEN m.\"id\" IS NULL THEN NULL ELSE ((to_jsonb(m.*) - 'aliases') || jsonb_build_object('model_aliases', to_jsonb(m.\"aliases\"))) END))::text FROM (SELECT t.* FROM \"LiteLLM_TeamTable\" t WHERE t.\"team_id\" = $1) x LEFT JOIN \"LiteLLM_ModelTable\" m ON x.\"model_id\" = m.\"id\"";

const ARCHIVE_TEAM_SQL: &str = "INSERT INTO \"LiteLLM_DeletedTeamTable\" SELECT * FROM jsonb_populate_record(NULL::\"LiteLLM_DeletedTeamTable\", $1::JSONB)";

const KEYS_SQL: &str = "SELECT (to_jsonb(entry) || jsonb_build_object('models', COALESCE(to_jsonb(entry.\"models\"), '[]'::jsonb), 'allowed_cache_controls', COALESCE(to_jsonb(entry.\"allowed_cache_controls\"), '[]'::jsonb)))::text FROM \"LiteLLM_VerificationToken\" AS entry WHERE entry.\"team_id\" = ANY($1::TEXT[]) ORDER BY entry.\"token\"";

const DELETE_KEYS_SQL: &str =
    r#"DELETE FROM "LiteLLM_VerificationToken" WHERE "team_id" = ANY($1::TEXT[])"#;
const STRIP_TEAM_SQL: &str =
    r#"UPDATE "LiteLLM_UserTable" SET teams = array_remove(teams, $1) WHERE $1 = ANY(teams)"#;
const DELETE_MEMBERSHIPS_SQL: &str =
    r#"DELETE FROM "LiteLLM_TeamMembership" WHERE "team_id" = ANY($1::TEXT[])"#;
const DELETE_TEAMS_SQL: &str =
    r#"DELETE FROM "LiteLLM_TeamTable" WHERE "team_id" = ANY($1::TEXT[])"#;

pub struct PostgresTeamDelete<'deps> {
    pub store: &'deps PostgresStore,
    pub cache: &'deps AuthInvalidation,
    pub clock: &'deps dyn ArchiveClock,
    pub timeout: Duration,
}

impl PostgresTeamDelete<'_> {
    async fn team_row(
        &self,
        sql: &str,
        team_id: &str,
    ) -> Result<Option<LiteLLMTeamTable>, TeamQueryError> {
        let session = self.store.session().await?;
        let row = session
            .query_opt(sql, &[&team_id])
            .await
            .map_err(|source| TeamQueryError::Database {
                source: backend(source),
            })?;
        let Some(row) = row else {
            return Ok(None);
        };
        let text: String = row.try_get(0).map_err(|source| TeamQueryError::Database {
            source: backend(source),
        })?;
        let record = TeamRecord::parse(text.as_bytes())?;
        decode_team_record(record.as_ref()).map_err(TeamQueryError::from)
    }

    async fn exec(&self, sql: &str, team_ids: &[String]) -> Result<(), TeamDeleteError> {
        let session = self.store.session().await?;
        session.execute(sql, &[&team_ids]).await.map_err(backend)?;
        Ok(())
    }
}

#[async_trait]
impl TeamDeleteTables for PostgresTeamDelete<'_> {
    async fn find_team(&self, team_id: &str) -> Result<Option<LiteLLMTeamTable>, TeamQueryError> {
        self.team_row(FIND_TEAM_SQL, team_id).await
    }

    async fn find_team_for_audit(
        &self,
        team_id: &str,
    ) -> Result<Option<LiteLLMTeamTable>, TeamQueryError> {
        self.team_row(AUDIT_TEAM_SQL, team_id).await
    }

    async fn archive_teams(&self, records: &[JsonValue]) -> Result<(), TeamDeleteError> {
        let session = self.store.session().await?;
        for record in records {
            let mut value = record.clone();
            let JsonValue::Object(fields) = &mut value else {
                return Err(TeamDeleteError::Encode(serde_json::Error::custom(
                    "a deleted team record is not a JSON object",
                )));
            };
            fields.insert(
                "id".to_owned(),
                JsonValue::String(Uuid::new_v4().to_string()),
            );
            let text = serde_json::to_string(&value)?;
            session
                .execute(ARCHIVE_TEAM_SQL, &[&text])
                .await
                .map_err(backend)?;
        }
        Ok(())
    }

    async fn team_keys(
        &self,
        team_ids: &[String],
    ) -> Result<Vec<LiteLLMVerificationToken>, TeamDeleteError> {
        let session = self.store.session().await?;
        let rows = session
            .query(KEYS_SQL, &[&team_ids])
            .await
            .map_err(backend)?;
        let mut keys = Vec::with_capacity(rows.len());
        for row in &rows {
            let text: String = row.try_get(0).map_err(backend)?;
            keys.push(decode_token_record(text.as_bytes()).map_err(TeamDeleteError::KeyRecord)?);
        }
        Ok(keys)
    }

    async fn archive_keys(
        &self,
        keys: &[LiteLLMVerificationToken],
        caller: &CallerIdentity,
        litellm_changed_by: Option<&str>,
        clock: &dyn ArchiveClock,
    ) -> Result<(), TeamDeleteError> {
        // LiteLLM passes a pooled client here, never a transaction
        let client = self.store.session().await?;
        // ast-grep-ignore: no-long-names
        persist_deleted_verification_tokens(&client, keys, caller, litellm_changed_by, clock)
            .await?;
        Ok(())
    }

    async fn delete_team_keys(&self, team_ids: &[String]) -> Result<(), TeamDeleteError> {
        self.exec(DELETE_KEYS_SQL, team_ids).await
    }

    async fn strip_user_reference(&self, team_id: &str) -> Result<(), TeamDeleteError> {
        let session = self.store.session().await?;
        session
            .execute(STRIP_TEAM_SQL, &[&team_id])
            .await
            .map_err(backend)?;
        Ok(())
    }

    async fn delete_memberships(&self, team_ids: &[String]) -> Result<(), TeamDeleteError> {
        self.exec(DELETE_MEMBERSHIPS_SQL, team_ids).await
    }

    async fn users_by_emails(
        &self,
        emails: &[String],
    ) -> Result<Vec<LiteLLMUserTable>, TeamDeleteError> {
        user_table(Some(self.store))
            .find_by_emails(emails)
            .await
            .map_err(TeamDeleteError::UserLookup)
    }

    async fn delete_teams_and_resweep(&self, team_ids: &[String]) -> Result<(), TeamDeleteError> {
        let mut client = self.store.session().await?;
        let transaction = client.transaction().await.map_err(backend)?;
        match timeout(self.timeout, delete_teams_in(transaction, team_ids)).await {
            Ok(outcome) => outcome?,
            Err(_) => {
                return Err(TeamDeleteError::Timeout {
                    seconds: self.timeout.as_secs(),
                });
            }
        }
        Ok(())
    }

    async fn sync_access_groups(&self, team_id: &str) -> Result<(), TeamDeleteError> {
        sync_team_access_groups(self.store, self.cache, team_id).await?;
        Ok(())
    }
}

// the lock, the team delete and the second sweep commit or roll back together
async fn delete_teams_in(
    transaction: Transaction<'_>,
    team_ids: &[String],
) -> Result<(), TeamDeleteError> {
    let mut sorted: Vec<&String> = team_ids.iter().collect();
    sorted.sort_unstable();
    for team_id in sorted {
        transaction
            .query(TEAM_ADVISORY_LOCK_SQL, &[&team_id])
            .await
            .map_err(backend)?;
    }
    transaction
        .execute(DELETE_TEAMS_SQL, &[&team_ids])
        .await
        .map_err(backend)?;
    for team_id in team_ids {
        transaction
            .execute(STRIP_TEAM_SQL, &[&team_id])
            .await
            .map_err(backend)?;
    }
    transaction
        .execute(DELETE_MEMBERSHIPS_SQL, &[&team_ids])
        .await
        .map_err(backend)?;
    transaction.commit().await.map_err(backend)?;
    Ok(())
}
