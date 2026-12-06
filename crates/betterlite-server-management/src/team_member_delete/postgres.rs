use std::time::Duration;

use async_trait::async_trait;
use betterlite_auth::auth_key_lookup::jwt::JwtMappingSource;
use betterlite_db::budget_permission_rows::JsonData;
use betterlite_db::identity_rows::key::LiteLLMVerificationToken;
use betterlite_db::identity_rows::user::LiteLLMUserTable;
use betterlite_db::key_repository::decode::{TokenDecodeError, decode_mapping};
use betterlite_db::postgres_store::errors::backend;
use betterlite_db::postgres_store::session::{DbSession, PostgresStore};
use betterlite_db::team_repository::decoder::{TeamRecord, decode_team_record};
use betterlite_db::team_repository::repository::{TeamQueryError, TeamRepository, TeamTable};
use betterlite_db::team_rows::member::Member;
use betterlite_db::team_rows::team::LiteLLMTeamTable;
use betterlite_db::user_repository::projection::decode_user_record;
use tokio::time::timeout;
use tokio_postgres::types::ToSql;

use super::deletion::{
    DeletionOutcome, MemberDeleteSession, MemberDeleteTables, delete_members_from_team,
};
use super::error::MemberDeleteError;
use super::projection::MemberAddress;
use crate::access_group_sync::team::TEAM_ADVISORY_LOCK_SQL;
use crate::key_archive::clock::ArchiveClock;

// ast-grep-ignore: no-long-names
use crate::key_archive::persist_deleted_verification_tokens;
use betterlite_server_base::audit_events::identity::CallerIdentity;

// prisma_client.tx defaults to five seconds; a timeout rolls the transaction back
pub const MEMBER_TX_TIMEOUT: Duration = Duration::from_secs(5);

const USERS_BY_IDS_SQL: &str = r#"SELECT row_to_json(entry)::TEXT FROM "LiteLLM_UserTable" AS entry WHERE entry."user_id" = ANY($1::TEXT[]) ORDER BY entry."user_id""#;
const USERS_BY_EMAIL_SQL: &str = r#"SELECT row_to_json(entry)::TEXT FROM "LiteLLM_UserTable" AS entry WHERE entry."user_email" = $1 ORDER BY entry."user_id""#;
const KEYS_SQL: &str = r#"SELECT row_to_json(entry)::TEXT FROM "LiteLLM_VerificationToken" AS entry WHERE entry."team_id" = $1 AND entry."user_id" = ANY($2::TEXT[]) ORDER BY entry."token""#;
const WRITE_ROSTER_SQL: &str = r#"UPDATE "LiteLLM_TeamTable" SET "members_with_roles" = to_jsonb($2::TEXT), "updated_at" = (NOW() AT TIME ZONE 'UTC') WHERE "team_id" = $1"#;
const WRITE_TEAMS_SQL: &str = r#"UPDATE "LiteLLM_UserTable" SET "teams" = $2::TEXT[], "updated_at" = (NOW() AT TIME ZONE 'UTC') WHERE "user_id" = $1"#;
const DELETE_MEMBERSHIP_SQL: &str =
    r#"DELETE FROM "LiteLLM_TeamMembership" WHERE "team_id" = $1 AND "user_id" = $2"#;
const DELETE_KEYS_SQL: &str = r#"DELETE FROM "LiteLLM_VerificationToken" WHERE "team_id" = $1 AND "user_id" = ANY($2::TEXT[])"#;

// the team lists the pinned schema declares nullable without a default; the generated Prisma client
// hands LiteLLM an empty list for a NULL, so the decoder must see one too
const PRISMA_TEAM_LISTS: [&str; 3] = ["admins", "members", "models"];

pub(super) fn fill_prisma_team_lists(record: &mut TeamRecord) {
    for column in PRISMA_TEAM_LISTS {
        if matches!(record.fields.get(column), Some(JsonData::Null)) {
            record
                .fields
                .insert(String::from(column), JsonData::Array(Vec::new()));
        }
    }
}

// LiteLLM's key row reads the NULL models column as an empty list, the same way its team rows do
pub(super) fn decode_token_row(text: &str) -> Result<LiteLLMVerificationToken, MemberDeleteError> {
    let JsonData::Object(mut fields) = serde_json::from_str::<JsonData>(text)? else {
        return Err(MemberDeleteError::KeyRecord(TokenDecodeError::NotAnObject));
    };
    if matches!(fields.get("models"), Some(JsonData::Null)) {
        fields.insert(String::from("models"), JsonData::Array(Vec::new()));
    }
    decode_mapping(fields).map_err(MemberDeleteError::from)
}

pub struct PostgresMemberDelete<'deps> {
    pub store: &'deps PostgresStore,
    pub clock: &'deps dyn ArchiveClock,
    pub timeout: Duration,
}

struct PostgresMemberDeleteTables<'tables, 'client> {
    session: &'tables DbSession<'client>,
    clock: &'tables dyn ArchiveClock,
}

impl PostgresMemberDeleteTables<'_, '_> {
    async fn exec(
        &self,
        sql: &str,
        parameters: &[&(dyn ToSql + Sync)],
    ) -> Result<(), MemberDeleteError> {
        self.session
            .execute(sql, parameters)
            .await
            .map_err(backend)?;
        Ok(())
    }

    async fn user_rows(
        &self,
        sql: &str,
        parameters: &[&(dyn ToSql + Sync)],
    ) -> Result<Vec<LiteLLMUserTable>, MemberDeleteError> {
        let rows = self.session.query(sql, parameters).await.map_err(backend)?;
        let mut users = Vec::with_capacity(rows.len());
        for row in &rows {
            let text: String = row.try_get(0).map_err(backend)?;
            let user = decode_user_record(text.as_bytes())?.ok_or(MemberDeleteError::MissingRow)?;
            users.push(user);
        }
        Ok(users)
    }
}

#[async_trait]
impl MemberDeleteSession for PostgresMemberDelete<'_> {
    async fn find_team(
        &self,
        team_id: &str,
    ) -> Result<Option<LiteLLMTeamTable>, MemberDeleteError> {
        let table = TeamTable { store: self.store };
        let Some(mut record) = table.find_unique(team_id).await? else {
            return Ok(None);
        };
        fill_prisma_team_lists(&mut record);
        let team = decode_team_record(Some(&record)).map_err(TeamQueryError::from)?;
        Ok(team)
    }

    async fn delete_member(
        &self,
        team_id: &str,
        address: &MemberAddress,
        caller: &CallerIdentity,
        jwt: &dyn JwtMappingSource,
    ) -> Result<DeletionOutcome, MemberDeleteError> {
        let mut client = self.store.session().await?;
        let transaction = client.transaction().await.map_err(backend)?;
        let tables = PostgresMemberDeleteTables {
            session: &transaction,
            clock: self.clock,
        };
        let outcome = match timeout(
            self.timeout,
            delete_members_from_team(&tables, team_id, address, caller, jwt),
        )
        .await
        {
            Ok(outcome) => outcome?,
            Err(_) => {
                return Err(MemberDeleteError::Timeout {
                    seconds: self.timeout.as_secs(),
                });
            }
        };
        transaction.commit().await.map_err(backend)?;
        Ok(outcome)
    }
}

#[async_trait]
impl MemberDeleteTables for PostgresMemberDeleteTables<'_, '_> {
    async fn lock_team(&self, team_id: &str) -> Result<(), MemberDeleteError> {
        self.session
            .query(TEAM_ADVISORY_LOCK_SQL, &[&team_id])
            .await
            .map_err(backend)?;
        Ok(())
    }

    async fn roster(&self, team_id: &str) -> Result<Option<Vec<Member>>, MemberDeleteError> {
        TeamRepository::get_members_with_roles_locked(self.session, team_id)
            .await
            .map_err(MemberDeleteError::from)
    }

    async fn users_by_ids(
        &self,
        user_ids: &[String],
    ) -> Result<Vec<LiteLLMUserTable>, MemberDeleteError> {
        self.user_rows(USERS_BY_IDS_SQL, &[&user_ids]).await
    }

    async fn users_by_email(
        &self,
        email: &str,
    ) -> Result<Vec<LiteLLMUserTable>, MemberDeleteError> {
        self.user_rows(USERS_BY_EMAIL_SQL, &[&email]).await
    }

    async fn tokens(
        &self,
        team_id: &str,
        user_ids: &[String],
    ) -> Result<Vec<LiteLLMVerificationToken>, MemberDeleteError> {
        self.session
            .query(KEYS_SQL, &[&team_id, &user_ids])
            .await
            .map_err(backend)?
            .iter()
            .map(|row| {
                let text: String = row.try_get(0).map_err(backend)?;
                decode_token_row(&text)
            })
            .collect()
    }

    async fn write_roster(&self, team_id: &str, kept: &[Member]) -> Result<(), MemberDeleteError> {
        let roster = serde_json::to_string(kept)?;
        self.exec(WRITE_ROSTER_SQL, &[&team_id, &roster]).await
    }

    async fn write_user_teams(
        &self,
        user_id: &str,
        teams: &[String],
    ) -> Result<(), MemberDeleteError> {
        self.exec(WRITE_TEAMS_SQL, &[&user_id, &teams]).await
    }

    async fn delete_membership(
        &self,
        team_id: &str,
        user_id: &str,
    ) -> Result<(), MemberDeleteError> {
        self.exec(DELETE_MEMBERSHIP_SQL, &[&team_id, &user_id])
            .await
    }

    async fn archive_tokens(
        &self,
        keys: &[LiteLLMVerificationToken],
        caller: &CallerIdentity,
    ) -> Result<(), MemberDeleteError> {
        // ast-grep-ignore: no-long-names
        persist_deleted_verification_tokens(self.session, keys, caller, None, self.clock)
            .await
            .map_err(MemberDeleteError::from)
    }

    async fn delete_tokens(
        &self,
        team_id: &str,
        user_ids: &[String],
    ) -> Result<(), MemberDeleteError> {
        self.exec(DELETE_KEYS_SQL, &[&team_id, &user_ids]).await
    }
}
