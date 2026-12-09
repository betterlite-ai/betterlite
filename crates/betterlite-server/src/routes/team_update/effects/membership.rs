use std::sync::Arc;

use async_trait::async_trait;
use betterlite_db::postgres_store::session::PostgresStore;
use betterlite_db::team_repository::repository::{TeamDatabase, TeamRepository};
use betterlite_db::team_rows::member::Member;
use betterlite_db::team_rows::membership::LiteLLMTeamMembership;
use betterlite_db::team_rows::team::LiteLLMTeamTable;
// ast-grep-ignore: no-long-names
use betterlite_server_management::team_member_budgets::backfill::backfill_team_member_budget_entries;
use betterlite_server_management::team_member_budgets::error::{
    MembershipDatabaseError, TeamMemberBudgetError,
};
use betterlite_server_management::team_member_budgets::input::RosterMember;
use betterlite_server_management::team_member_budgets::ports::{
    MemberBudgetTeamSource, TeamMembershipBackfill,
};
use betterlite_server_management::team_update::error::TeamUpdateError;
use tokio_postgres::types::ToSql;

const MEMBERSHIPS_SQL: &str = r#"SELECT row_to_json(entry)::TEXT FROM "LiteLLM_TeamMembership" AS entry WHERE entry."team_id" = $1"#;

// create_many(skip_duplicates=True): the primary key is the conflict target the race safety net needs
const CREATE_MISSING_SQL: &str = r#"INSERT INTO "LiteLLM_TeamMembership" ("user_id", "team_id", "budget_id")
    SELECT member.user_id, $1, $3 FROM unnest($2::TEXT[]) AS member(user_id)
    ON CONFLICT ("user_id", "team_id") DO NOTHING"#;

// update_many(where={"team_id": team_id, "budget_id": None}): every null row in the team, roster or not
const HEAL_SQL: &str = r#"UPDATE "LiteLLM_TeamMembership" SET "budget_id" = $2 WHERE "team_id" = $1 AND "budget_id" IS NULL"#;

// The team read and the membership backfill B802 drives, over the server's writer-pinned store.
struct RouteMembershipTables<'a> {
    store: &'a PostgresStore,
}

#[cfg_attr(test, mutants::skip)]
impl RouteMembershipTables<'_> {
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
#[cfg_attr(test, mutants::skip)]
impl MemberBudgetTeamSource for RouteMembershipTables<'_> {
    async fn find_team(
        &self,
        team_id: &str,
    ) -> Result<Option<LiteLLMTeamTable>, TeamMemberBudgetError> {
        let repository = TeamRepository {
            database: TeamDatabase {
                db: self.store,
                writer_db: self.store,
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
#[cfg_attr(test, mutants::skip)]
impl TeamMembershipBackfill for RouteMembershipTables<'_> {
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

// B802's backfill after a team member budget write: every member of the roster lands on the budget id.
#[cfg_attr(test, mutants::skip)]
pub(super) async fn backfill_member_budgets(
    team_id: &str,
    roster: &[Member],
    budget_id: &str,
    store: Option<&Arc<PostgresStore>>,
) -> Result<(), TeamUpdateError> {
    let Some(store) = store else {
        return Err(TeamUpdateError::plain("the database is not connected"));
    };
    let tables = RouteMembershipTables {
        store: store.as_ref(),
    };
    let members: Vec<RosterMember<'_>> = roster.iter().map(RosterMember::Typed).collect();
    // ast-grep-ignore: no-long-names
    backfill_team_member_budget_entries(&tables, team_id, &members, budget_id)
        .await
        .map_err(TeamUpdateError::from)
}
