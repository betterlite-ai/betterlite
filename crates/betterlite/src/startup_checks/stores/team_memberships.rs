use async_trait::async_trait;
use betterlite_auth::auth_invalidation::AuthInvalidation;
use betterlite_auth::auth_invalidation::error::InvalidationError;
use betterlite_auth::auth_invalidation::registry::MembershipInflight;
use betterlite_auth::auth_user_lookup::ports::PortError;
use betterlite_auth::membership_load::load::MembershipLoad;
use betterlite_db::postgres_store::deadline::{begin_write, within_deadline};
use betterlite_db::team_rows::member::Member;
use betterlite_db::team_rows::membership::LiteLLMTeamMembership;
// ast-grep-ignore: no-long-names
use betterlite_server_management::team_member_budgets::backfill::backfill_team_member_budget_entries as backfill_entries;
use betterlite_server_management::team_member_budgets::error::{
    MembershipDatabaseError, TeamMemberBudgetError,
};
use betterlite_server_management::team_member_budgets::input::RosterMember;
use betterlite_server_management::team_member_budgets::ports::TeamMembershipBackfill;
use betterlite_server_management::team_org_move::eviction::{
    MembershipCacheEviction,
    // ast-grep-ignore: no-long-names
    evict_created_membership_caches,
};
use betterlite_server_management::team_org_move::validate::member_user_ids;
use deadpool_postgres::Transaction;
use tokio_postgres::types::ToSql;

use crate::startup_checks::stores::team_budgets::DatabaseTeamBudgets;

struct TeamMembershipEviction<'deps> {
    invalidation: &'deps AuthInvalidation,
    inflight: &'deps MembershipInflight<MembershipLoad>,
}

#[async_trait]
impl MembershipCacheEviction for TeamMembershipEviction<'_> {
    async fn evict_membership(
        &self,
        user_id: &str,
        team_id: &str,
    ) -> Result<(), InvalidationError> {
        self.invalidation
            .invalidate_team_member_spend(self.inflight, user_id, team_id, None)
            .await
    }
}

pub(super) async fn sync_memberships(
    budgets: &DatabaseTeamBudgets,
    team_id: &str,
    roster: &[Member],
    budget_id: &str,
) -> Result<(), PortError> {
    if roster.is_empty() {
        return Ok(());
    }
    let operation = "team budget backfill memberships";
    let deadline = budgets.deadline_seconds;
    let store = budgets.database.store.as_ref();
    within_deadline(operation, deadline, async {
        let mut client = store.session().await.map_err(PortError::from_error)?;
        let rows = MembershipRows {
            transaction: begin_write(&mut client, operation, deadline)
                .await
                .map_err(PortError::from_error)?,
        };
        let members: Vec<_> = roster.iter().map(RosterMember::Typed).collect();
        backfill_entries(&rows, team_id, &members, budget_id)
            .await
            .map_err(PortError::from_error)?;
        rows.transaction
            .commit()
            .await
            .map_err(PortError::from_error)
    })
    .await
    .map_err(PortError::from_error)??;
    evict_members(budgets, team_id, roster).await
}

async fn evict_members(
    budgets: &DatabaseTeamBudgets,
    team_id: &str,
    roster: &[Member],
) -> Result<(), PortError> {
    let user_ids = member_user_ids(roster);
    let eviction = TeamMembershipEviction {
        invalidation: budgets.invalidation.as_ref(),
        inflight: budgets.inflight.as_ref(),
    };
    within_deadline(
        "team budget evict memberships",
        budgets.deadline_seconds,
        // ast-grep-ignore: no-long-names
        evict_created_membership_caches(&user_ids, team_id, &eviction),
    )
    .await
    .map_err(PortError::from_error)?
    .map_err(PortError::from_error)
}

struct MembershipRows<'client> {
    transaction: Transaction<'client>,
}

impl MembershipRows<'_> {
    async fn execute(
        &self,
        sql: &str,
        parameters: &[&(dyn ToSql + Sync)],
    ) -> Result<u64, TeamMemberBudgetError> {
        let changed = self
            .transaction
            .execute(sql, parameters)
            .await
            .map_err(MembershipDatabaseError::from)?;
        Ok(changed)
    }
}

const CREATE_MISSING: &str = r#"INSERT INTO "LiteLLM_TeamMembership" (user_id, team_id, budget_id)
    SELECT member.user_id, $1, $3 FROM unnest($2::text[]) AS member(user_id)
    ON CONFLICT (user_id, team_id) DO NOTHING"#;

const HEAL_NULLS: &str = r#"UPDATE "LiteLLM_TeamMembership" SET budget_id = $2
    WHERE team_id = $1 AND budget_id IS NULL"#;

#[async_trait]
impl TeamMembershipBackfill for MembershipRows<'_> {
    async fn memberships(
        &self,
        team_id: &str,
    ) -> Result<Vec<LiteLLMTeamMembership>, TeamMemberBudgetError> {
        let sql = r#"SELECT row_to_json(entry)::text FROM "LiteLLM_TeamMembership" AS entry WHERE team_id = $1"#;
        let rows = self
            .transaction
            .query(sql, &[&team_id])
            .await
            .map_err(MembershipDatabaseError::from)?;
        rows.iter()
            .map(|row| {
                let text: &str = row.try_get(0).map_err(MembershipDatabaseError::from)?;
                serde_json::from_str(text).map_err(MembershipDatabaseError::from)
            })
            .collect::<Result<Vec<_>, _>>()
            .map_err(TeamMemberBudgetError::from)
    }

    async fn create_missing(
        &self,
        team_id: &str,
        user_ids: &[String],
        budget_id: &str,
    ) -> Result<u64, TeamMemberBudgetError> {
        self.execute(CREATE_MISSING, &[&team_id, &user_ids, &budget_id])
            .await
    }

    async fn heal_nulls(
        &self,
        team_id: &str,
        budget_id: &str,
    ) -> Result<u64, TeamMemberBudgetError> {
        self.execute(HEAL_NULLS, &[&team_id, &budget_id]).await
    }
}
