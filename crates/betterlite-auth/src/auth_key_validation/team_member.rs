use betterlite_db::team_rows::membership::{LiteLLMTeamMembership, MembershipBudget};
use chrono::Utc;
use rust_decimal::Decimal;

use crate::auth_errors::conversion::AuthFailure;
use crate::auth_key_budgets::key_budget::BUDGET_EXCEEDED_STATUS;
use crate::auth_key_budgets::team_member::{TeamMemberAlert, team_member_alert_check};
use crate::current_spend::{SpendQuery, WindowDescriptors};
use crate::resolved_key::auth::UserAPIKeyAuth;

use super::errors;
use super::ports::Dependencies;

// the membership cache entry lives for exactly five seconds, as the source's async_set_cache call
const MEMBER_CACHE_TTL: f64 = 5.0;

// Check 3: an early team-member budget rejects the request with the team-member alert sent first
pub(super) async fn check_team_member_budget(
    deps: &Dependencies<'_>,
    token: &UserAPIKeyAuth,
    user_email: Option<&str>,
) -> Result<(), AuthFailure> {
    let Some(fallback_spend) = token.view.team_member_spend else {
        return Ok(());
    };
    let (Some(user_id), Some(team_id)) = (
        token.view.token.user_id.as_deref(),
        token.view.token.team_id.as_deref(),
    ) else {
        return Ok(());
    };
    if !deps.has_database {
        return Ok(());
    }
    let Some(members) = deps.members else {
        return Ok(());
    };
    let Some(member) = membership(members, user_id, team_id).await? else {
        return Ok(());
    };
    let Some(budget) = member.litellm_budget_table.as_ref() else {
        return Ok(());
    };
    let effective = effective_budget(budget, deps)?;
    let Some(max_budget) = effective else {
        return Ok(());
    };
    if max_budget <= Decimal::ZERO {
        return Ok(());
    }
    let counter_key = format!("spend:team_member:{user_id}:{team_id}");
    let query = SpendQuery {
        counter_key: &counter_key,
        fallback_spend,
        max_budget: Some(max_budget),
        window: WindowDescriptors {
            entity_type: None,
            entity_id: None,
            duration: None,
            start: None,
        },
        fallback_authoritative: false,
    };
    let spend = deps
        .spend
        .read_spend(&query)
        .await
        .map_err(|error| errors::spend_failure(&error))?;
    if spend < max_budget {
        return Ok(());
    }
    let alert = TeamMemberAlert {
        team_id,
        team_alias: token.view.team_alias.as_deref(),
        team_metadata: token.view.team_metadata.as_ref().map(|payload| &payload.0),
        organization_id: token.view.token.org_id.as_deref(),
        user_id,
        user_email,
        spend,
        max_budget: crate::auth_key_budgets::money::Money::Finite(max_budget),
    };
    team_member_alert_check(&alert, deps.alerts);
    Err(AuthFailure::BudgetExceeded {
        message: format!(
            "Budget has been exceeded! TeamMember={user_id}:{team_id} Current cost: {spend}, Max budget: {max_budget}"
        ),
        status_code: Some(BUDGET_EXCEEDED_STATUS),
        llm_provider: String::new(),
    })
}

// the cache read, then the budget-including row query whose result is remembered for five seconds
async fn membership(
    members: &dyn super::ports::TeamMemberSource,
    user_id: &str,
    team_id: &str,
) -> Result<Option<LiteLLMTeamMembership>, AuthFailure> {
    if let Some(cached) = members.cached(user_id, team_id).await? {
        return Ok(Some(cached));
    }
    let Some(found) = members.find(user_id, team_id).await? else {
        return Ok(None);
    };
    members
        .remember(user_id, team_id, &found, MEMBER_CACHE_TTL)
        .await?;
    Ok(Some(found))
}

fn effective_budget(
    budget: &MembershipBudget,
    deps: &Dependencies<'_>,
) -> Result<Option<Decimal>, AuthFailure> {
    let now = deps.clock.now().with_timezone(&Utc);
    let effective = match budget {
        MembershipBudget::Full(row) => row.budget.effective_max_budget(now),
        MembershipBudget::Base(row) => row.effective_max_budget(now),
    };
    effective.map_err(|error| errors::other(error.to_string()))
}
