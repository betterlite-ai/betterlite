use std::sync::Arc;

use async_trait::async_trait;
use betterlite_db::postgres_store::session::PostgresStore;
use betterlite_db::team_repository::repository::{TeamDatabase, TeamRepository};
use betterlite_db::team_rows::membership::LiteLLMTeamMembership;
use betterlite_db::team_rows::team::LiteLLMTeamTable;
use tokio_postgres::types::ToSql;

use super::error::{MembershipDatabaseError, TeamMemberBudgetError};
use super::ports::{MemberBudgetTeamSource, TeamMembershipBackfill};

const MEMBERSHIPS_SQL: &str = r#"SELECT row_to_json(entry)::TEXT FROM "LiteLLM_TeamMembership" AS entry WHERE entry."team_id" = $1"#;

// create_many(skip_duplicates=True): the primary key is the conflict target the race safety net needs
const CREATE_MISSING_SQL: &str = r#"INSERT INTO "LiteLLM_TeamMembership" ("user_id", "team_id", "budget_id")
    SELECT member.user_id, $1, $3 FROM unnest($2::TEXT[]) AS member(user_id)
    ON CONFLICT ("user_id", "team_id") DO NOTHING"#;

// update_many(where={"team_id": team_id, "budget_id": None}): every null row in the team, roster or not
const HEAL_SQL: &str = r#"UPDATE "LiteLLM_TeamMembership" SET "budget_id" = $2 WHERE "team_id" = $1 AND "budget_id" IS NULL"#;

// the production team and membership tables B714's writer-pinned read and the backfill writes use
pub struct PostgresMemberBudgetTables {
    store: Arc<PostgresStore>,
}

impl PostgresMemberBudgetTables {
    #[must_use]
    pub const fn new(store: Arc<PostgresStore>) -> Self {
        Self { store }
    }

    async fn execute(
        &self,
        sql: &str,
        params: &[&(dyn ToSql + Sync)],
    ) -> Result<u64, TeamMemberBudgetError> {
        let client = self
            .store
            .session()
            .await
            .map_err(MembershipDatabaseError::from)?;
        let changed = client
            .execute(sql, params)
            .await
            .map_err(MembershipDatabaseError::from)?;
        Ok(changed)
    }
}

#[async_trait]
impl MemberBudgetTeamSource for PostgresMemberBudgetTables {
    async fn find_team(
        &self,
        team_id: &str,
    ) -> Result<Option<LiteLLMTeamTable>, TeamMemberBudgetError> {
        let repository = TeamRepository {
            database: TeamDatabase {
                db: self.store.as_ref(),
                writer_db: self.store.as_ref(),
            },
            use_writer: true,
        };
        repository
            .find_by_id(team_id)
            .await
            .map_err(TeamMemberBudgetError::from)
    }
}

#[async_trait]
impl TeamMembershipBackfill for PostgresMemberBudgetTables {
    async fn memberships(
        &self,
        team_id: &str,
    ) -> Result<Vec<LiteLLMTeamMembership>, TeamMemberBudgetError> {
        let client = self
            .store
            .session()
            .await
            .map_err(MembershipDatabaseError::from)?;
        let rows = client
            .query(MEMBERSHIPS_SQL, &[&team_id])
            .await
            .map_err(MembershipDatabaseError::from)?;
        let mut memberships = Vec::with_capacity(rows.len());
        for row in &rows {
            let text: String = row.try_get(0).map_err(MembershipDatabaseError::from)?;
            let membership = serde_json::from_str::<LiteLLMTeamMembership>(&text)
                .map_err(MembershipDatabaseError::from)?;
            memberships.push(membership);
        }
        Ok(memberships)
    }

    async fn create_missing(
        &self,
        team_id: &str,
        user_ids: &[String],
        budget_id: &str,
    ) -> Result<u64, TeamMemberBudgetError> {
        let members = user_ids.to_vec();
        self.execute(CREATE_MISSING_SQL, &[&team_id, &members, &budget_id])
            .await
    }

    async fn heal_nulls(
        &self,
        team_id: &str,
        budget_id: &str,
    ) -> Result<u64, TeamMemberBudgetError> {
        self.execute(HEAL_SQL, &[&team_id, &budget_id]).await
    }
}
