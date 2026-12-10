use async_trait::async_trait;
use betterlite_db::budget_permission_rows::JsonData;
use betterlite_db::identity_rows::key::LiteLLMVerificationToken;
use betterlite_db::identity_rows::user::LiteLLMUserTable;
use betterlite_db::key_repository::decode::{TokenDecodeError, decode_mapping};
use betterlite_db::postgres_store::errors::backend;
use betterlite_db::postgres_store::session::PostgresStore;
use betterlite_db::team_repository::decoder::{TeamRecord, decode_team_record};
use betterlite_db::team_rows::member::Member;
use betterlite_db::team_rows::team::LiteLLMTeamTable;
use betterlite_db::user_repository::projection::decode_user_record;
use deadpool_postgres::Client;
use serde::de::DeserializeOwned;
use tokio_postgres::types::ToSql;

use crate::user_bulk_delete::rows::OrganizationGrant;
use crate::user_delete::error::{UserDeleteError, UserDeleteRejection};
use crate::user_delete::hook::CreatedUserDirectory;
use crate::user_delete::session::UserDeleteSession;

const ORG_ADMIN_ROLE: &str = "org_admin";
// Prisma hands LiteLLM an empty list for a NULL admins, members or models column, so the decoder sees one too
const PRISMA_TEAM_LISTS: [&str; 3] = ["admins", "members", "models"];

const ORG_ADMIN_SQL: &str = r#"SELECT row_to_json(entry)::TEXT FROM "LiteLLM_OrganizationMembership" AS entry WHERE entry."user_id" = $1 AND entry."user_role" = $2"#;
const TARGET_ORGS_SQL: &str = r#"SELECT row_to_json(entry)::TEXT FROM "LiteLLM_OrganizationMembership" AS entry WHERE entry."user_id" = ANY($1::TEXT[])"#;
const USER_SQL: &str = r#"SELECT row_to_json(entry)::TEXT FROM "LiteLLM_UserTable" AS entry WHERE entry."user_id" = $1"#;
const TEAMS_SQL: &str = r#"SELECT row_to_json(entry)::TEXT FROM "LiteLLM_TeamTable" AS entry WHERE entry."team_id" = ANY($1::TEXT[]) ORDER BY entry."team_id""#;
const USER_KEYS_SQL: &str = r#"SELECT row_to_json(entry)::TEXT FROM "LiteLLM_VerificationToken" AS entry WHERE entry."user_id" = ANY($1::TEXT[]) ORDER BY entry."token""#;
const DELETE_USER_KEYS_SQL: &str =
    r#"DELETE FROM "LiteLLM_VerificationToken" WHERE "user_id" = ANY($1::TEXT[])"#;
const DELETE_INVITATIONS_SQL: &str = r#"DELETE FROM "LiteLLM_InvitationLink" WHERE "user_id" = ANY($1::TEXT[]) OR "created_by" = ANY($1::TEXT[]) OR "updated_by" = ANY($1::TEXT[])"#;
const DELETE_ORG_MEMBERSHIPS_SQL: &str =
    r#"DELETE FROM "LiteLLM_OrganizationMembership" WHERE "user_id" = ANY($1::TEXT[])"#;
const DELETE_TEAM_MEMBERSHIPS_SQL: &str =
    r#"DELETE FROM "LiteLLM_TeamMembership" WHERE "user_id" = ANY($1::TEXT[])"#;
const DELETE_USERS_SQL: &str =
    r#"DELETE FROM "LiteLLM_UserTable" WHERE "user_id" = ANY($1::TEXT[])"#;
// LiteLLM stores json.dumps(...) here and Prisma reparses it on read; the strict team decoder behind /team/info needs the array
const WRITE_ROSTER_SQL: &str = r#"UPDATE "LiteLLM_TeamTable" SET "members_with_roles" = $2::text::jsonb, "updated_at" = (NOW() AT TIME ZONE 'UTC') WHERE "team_id" = $1"#;

pub struct PostgresUserDelete<'deps> {
    pub store: Option<&'deps PostgresStore>,
}

impl PostgresUserDelete<'_> {
    async fn client(&self) -> Result<Client, UserDeleteError> {
        let Some(store) = self.store else {
            return Err(UserDeleteError::from(UserDeleteRejection::NoDatabase));
        };
        Ok(store.session().await?)
    }

    async fn texts(
        &self,
        sql: &str,
        parameters: &[&(dyn ToSql + Sync)],
    ) -> Result<Vec<String>, UserDeleteError> {
        let client = self.client().await?;
        let rows = client.query(sql, parameters).await.map_err(backend)?;
        let mut texts = Vec::with_capacity(rows.len());
        for row in &rows {
            texts.push(row.try_get(0).map_err(backend)?);
        }
        Ok(texts)
    }

    async fn json_rows<T>(
        &self,
        sql: &str,
        parameters: &[&(dyn ToSql + Sync)],
    ) -> Result<Vec<T>, UserDeleteError>
    where
        T: DeserializeOwned,
    {
        let texts = self.texts(sql, parameters).await?;
        let mut rows = Vec::with_capacity(texts.len());
        for text in &texts {
            rows.push(serde_json::from_str(text)?);
        }
        Ok(rows)
    }

    async fn exec(
        &self,
        sql: &str,
        parameters: &[&(dyn ToSql + Sync)],
    ) -> Result<u64, UserDeleteError> {
        let affected = self
            .client()
            .await?
            .execute(sql, parameters)
            .await
            .map_err(backend)?;
        Ok(affected)
    }
}

// LiteLLM's key row reads the NULL models column as an empty list, the same way its team rows do
fn decode_token_row(text: &str) -> Result<LiteLLMVerificationToken, TokenDecodeError> {
    let JsonData::Object(mut fields) =
        serde_json::from_str::<JsonData>(text).map_err(TokenDecodeError::RowJson)?
    else {
        return Err(TokenDecodeError::NotAnObject);
    };
    if matches!(fields.get("models"), Some(JsonData::Null)) {
        fields.insert(String::from("models"), JsonData::Array(Vec::new()));
    }
    decode_mapping(fields)
}

fn fill_prisma_team_lists(record: &mut TeamRecord) {
    for column in PRISMA_TEAM_LISTS {
        if matches!(record.fields.get(column), Some(JsonData::Null)) {
            record
                .fields
                .insert(String::from(column), JsonData::Array(Vec::new()));
        }
    }
}

fn decode_team_rows(texts: &[String]) -> Result<Vec<LiteLLMTeamTable>, UserDeleteError> {
    let mut teams = Vec::with_capacity(texts.len());
    for text in texts {
        let Some(mut record) = TeamRecord::parse(text.as_bytes())? else {
            continue;
        };
        fill_prisma_team_lists(&mut record);
        let Some(team) = decode_team_record(Some(&record))? else {
            continue;
        };
        teams.push(team);
    }
    Ok(teams)
}

#[async_trait]
impl UserDeleteSession for PostgresUserDelete<'_> {
    fn database_connected(&self) -> bool {
        self.store.is_some()
    }

    async fn org_admin_org_ids(&self, user_id: &str) -> Result<Vec<String>, UserDeleteError> {
        let grants: Vec<OrganizationGrant> = self
            .json_rows(ORG_ADMIN_SQL, &[&user_id, &ORG_ADMIN_ROLE])
            .await?;
        Ok(grants
            .into_iter()
            .map(|grant| grant.organization_id)
            .collect())
    }

    async fn target_org_memberships(
        &self,
        user_ids: &[String],
    ) -> Result<Vec<OrganizationGrant>, UserDeleteError> {
        self.json_rows(TARGET_ORGS_SQL, &[&user_ids]).await
    }

    async fn user_by_id(&self, user_id: &str) -> Result<Option<LiteLLMUserTable>, UserDeleteError> {
        let client = self.client().await?;
        let found = client
            .query_opt(USER_SQL, &[&user_id])
            .await
            .map_err(backend)?;
        let Some(row) = found else {
            return Ok(None);
        };
        let text: String = row.try_get(0).map_err(backend)?;
        Ok(decode_user_record(text.as_bytes())?)
    }

    async fn teams_by_ids(
        &self,
        team_ids: &[String],
    ) -> Result<Vec<LiteLLMTeamTable>, UserDeleteError> {
        let texts = self.texts(TEAMS_SQL, &[&team_ids]).await?;
        decode_team_rows(&texts)
    }

    async fn write_roster(&self, team_id: &str, members: &[Member]) -> Result<(), UserDeleteError> {
        let roster = serde_json::to_string(members)?;
        self.exec(WRITE_ROSTER_SQL, &[&team_id, &roster]).await?;
        Ok(())
    }

    async fn keys_for_users(
        &self,
        user_ids: &[String],
    ) -> Result<Vec<LiteLLMVerificationToken>, UserDeleteError> {
        let texts = self.texts(USER_KEYS_SQL, &[&user_ids]).await?;
        let mut keys = Vec::with_capacity(texts.len());
        for text in &texts {
            keys.push(decode_token_row(text)?);
        }
        Ok(keys)
    }

    async fn delete_keys(&self, user_ids: &[String]) -> Result<(), UserDeleteError> {
        self.exec(DELETE_USER_KEYS_SQL, &[&user_ids]).await?;
        Ok(())
    }

    async fn delete_invitations(&self, user_ids: &[String]) -> Result<(), UserDeleteError> {
        self.exec(DELETE_INVITATIONS_SQL, &[&user_ids]).await?;
        Ok(())
    }

    async fn delete_org_memberships(&self, user_ids: &[String]) -> Result<(), UserDeleteError> {
        self.exec(DELETE_ORG_MEMBERSHIPS_SQL, &[&user_ids]).await?;
        Ok(())
    }

    async fn delete_team_memberships(&self, user_ids: &[String]) -> Result<(), UserDeleteError> {
        self.exec(DELETE_TEAM_MEMBERSHIPS_SQL, &[&user_ids]).await?;
        Ok(())
    }

    async fn delete_users(&self, user_ids: &[String]) -> Result<u64, UserDeleteError> {
        self.exec(DELETE_USERS_SQL, &[&user_ids]).await
    }
}

pub struct PostgresCreatedUserDirectory<'deps> {
    pub store: &'deps PostgresStore,
}

#[async_trait]
impl CreatedUserDirectory for PostgresCreatedUserDirectory<'_> {
    async fn find_by_id(&self, user_id: &str) -> Result<Option<LiteLLMUserTable>, UserDeleteError> {
        PostgresUserDelete {
            store: Some(self.store),
        }
        .user_by_id(user_id)
        .await
    }
}
