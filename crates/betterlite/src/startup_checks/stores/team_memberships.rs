use async_trait::async_trait;
use betterlite_auth::auth_invalidation::AuthInvalidation;
use betterlite_auth::auth_invalidation::error::InvalidationError;
use betterlite_auth::auth_invalidation::registry::MembershipInflight;
use betterlite_auth::auth_user_lookup::ports::PortError;
use betterlite_auth::membership_load::load::MembershipLoad;
use betterlite_db::team_rows::member::Member;
use betterlite_server_management::team_org_move::eviction::{
    MembershipCacheEviction,
    // ast-grep-ignore: no-long-names
    evict_created_membership_caches,
};
use betterlite_server_management::team_org_move::validate::member_user_ids;
use betterlite_server_management::team_update::error::TeamUpdateError;
use deadpool_postgres::Transaction;

use crate::startup_checks::stores::deadline::{
    deadline_budget, statement_timeout_millis, within_deadline,
};
use crate::startup_checks::stores::team_budgets::{DatabaseTeamBudgets, TeamUpdateFailure};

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

#[async_trait]
pub(super) trait TeamMembershipSync {
    async fn sync_memberships(
        &self,
        team_id: &str,
        roster: &[Member],
        budget_id: &str,
    ) -> Result<(), PortError>;
}

#[async_trait]
impl TeamMembershipSync for DatabaseTeamBudgets {
    async fn sync_memberships(
        &self,
        team_id: &str,
        roster: &[Member],
        budget_id: &str,
    ) -> Result<(), PortError> {
        if roster.is_empty() {
            return Ok(());
        }
        let deadline_seconds = self.deadline_seconds;
        let user_ids = member_user_ids(roster);
        backfill_memberships(self, team_id, &user_ids, budget_id, deadline_seconds).await?;
        if user_ids.is_empty() {
            return Ok(());
        }
        let eviction = TeamMembershipEviction {
            invalidation: self.invalidation.as_ref(),
            inflight: self.inflight.as_ref(),
        };
        within_deadline(
            "team budget evict memberships",
            deadline_seconds,
            // ast-grep-ignore: no-long-names
            evict_created_membership_caches(&user_ids, team_id, &eviction),
        )
        .await
        .map_err(PortError::from_error)?
        .map_err(PortError::from_error)
    }
}

async fn backfill_memberships(
    budgets: &DatabaseTeamBudgets,
    team_id: &str,
    user_ids: &[String],
    budget_id: &str,
    deadline_seconds: f64,
) -> Result<(), PortError> {
    let members = user_ids.to_vec();
    let backfill = within_deadline(
        "team budget backfill memberships",
        deadline_seconds,
        async {
            let mut client = budgets
                .database
                .store
                .session()
                .await
                .map_err(PortError::from_error)?;
            let transaction = client.transaction().await.map_err(PortError::from_error)?;
            let timeout_ms = statement_timeout_millis(
                deadline_budget("team budget backfill memberships", deadline_seconds)
                    .map_err(PortError::from_error)?,
            );
            let limits = format!(
                "SET LOCAL statement_timeout = {timeout_ms}; SET LOCAL lock_timeout = {timeout_ms}"
            );
            transaction
                .batch_execute(&limits)
                .await
                .map_err(PortError::from_error)?;
            insert_team_members(&transaction, team_id, &members, budget_id).await?;
            fill_missing_member_budgets(&transaction, team_id, budget_id).await?;
            transaction.commit().await.map_err(PortError::from_error)
        },
    )
    .await
    .map_err(PortError::from_error)?;
    backfill.map_err(|error| {
        PortError::from_error(TeamUpdateFailure(TeamUpdateError::plain(&error.message)))
    })?;
    Ok(())
}

async fn insert_team_members(
    transaction: &Transaction<'_>,
    team_id: &str,
    members: &[String],
    budget_id: &str,
) -> Result<(), PortError> {
    transaction
        .execute(
            "INSERT INTO \"LiteLLM_TeamMembership\" (\"user_id\", \"team_id\", \"budget_id\") \
             SELECT member.user_id, $1, $3 FROM unnest($2::TEXT[]) AS member(user_id) \
             ON CONFLICT (\"user_id\", \"team_id\") DO NOTHING",
            &[&team_id, &members, &budget_id],
        )
        .await
        .map_err(PortError::from_error)?;
    Ok(())
}

async fn fill_missing_member_budgets(
    transaction: &Transaction<'_>,
    team_id: &str,
    budget_id: &str,
) -> Result<(), PortError> {
    transaction
        .execute(
            "UPDATE \"LiteLLM_TeamMembership\" SET \"budget_id\" = $2 WHERE \"team_id\" = $1 AND \"budget_id\" IS NULL",
            &[&team_id, &budget_id],
        )
        .await
        .map_err(PortError::from_error)?;
    Ok(())
}
