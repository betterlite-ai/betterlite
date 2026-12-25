use betterlite_db::team_rows::membership::{LiteLLMTeamMembership, MembershipBudget};
use chrono::Utc;
use rust_decimal::Decimal;

use crate::auth_errors::conversion::AuthFailure;
use crate::auth_key_budgets::key_budget::BUDGET_EXCEEDED_STATUS;
use crate::auth_key_budgets::money::Money;
use crate::auth_key_budgets::team_member::{TeamMemberAlert, team_member_alert_check};
use crate::current_spend::{SpendQuery, WindowDescriptors};
use crate::resolved_key::auth::UserAPIKeyAuth;

use super::errors;
use super::ports::{Dependencies, TeamMemberSource};

// the membership cache entry lives for exactly five seconds, as the source's async_set_cache call
const MEMBER_CACHE_TTL: f64 = 5.0;

// the gates before a team-member spend read: a spend, both ids, a database, a membership and a positive budget
#[derive(Clone, Copy)]
struct MemberBudget<'token> {
    user_id: &'token str,
    team_id: &'token str,
    max_budget: Decimal,
    fallback_spend: Decimal,
}

async fn member_budget<'token>(
    deps: &Dependencies<'_>,
    token: &'token UserAPIKeyAuth,
) -> Result<Option<MemberBudget<'token>>, Box<AuthFailure>> {
    let Some(fallback_spend) = token.view.team_member_spend else {
        return Ok(None);
    };
    let (Some(user_id), Some(team_id)) = (
        token.view.token.user_id.as_deref(),
        token.view.token.team_id.as_deref(),
    ) else {
        return Ok(None);
    };
    if !deps.has_database {
        return Ok(None);
    }
    let Some(members) = deps.members else {
        return Ok(None);
    };
    let Some(member) = membership(members, user_id, team_id).await? else {
        return Ok(None);
    };
    let Some(budget) = member.litellm_budget_table.as_ref() else {
        return Ok(None);
    };
    let Some(max_budget) = effective_budget(budget, deps)? else {
        return Ok(None);
    };
    if max_budget <= Decimal::ZERO {
        return Ok(None);
    }
    Ok(Some(MemberBudget {
        user_id,
        team_id,
        max_budget,
        fallback_spend,
    }))
}

// Check 3: an early team-member budget rejects the request with the team-member alert sent first
pub(super) async fn check_team_member_budget(
    deps: &Dependencies<'_>,
    token: &UserAPIKeyAuth,
    user_email: Option<&str>,
) -> Result<(), Box<AuthFailure>> {
    let Some(context) = member_budget(deps, token).await? else {
        return Ok(());
    };
    let counter_key = format!("spend:team_member:{}:{}", context.user_id, context.team_id);
    let query = SpendQuery {
        counter_key: &counter_key,
        fallback_spend: context.fallback_spend,
        max_budget: Some(context.max_budget),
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
        .map_err(|error| Box::new(errors::spend_failure(&error)))?;
    if spend < context.max_budget {
        return Ok(());
    }
    Err(Box::new(team_member_exceeded(
        deps, token, user_email, context, spend,
    )))
}

// the alert is sent before the rejection, and the counter names the member as user:team
fn team_member_exceeded(
    deps: &Dependencies<'_>,
    token: &UserAPIKeyAuth,
    user_email: Option<&str>,
    context: MemberBudget<'_>,
    spend: Decimal,
) -> AuthFailure {
    let MemberBudget {
        user_id,
        team_id,
        max_budget,
        ..
    } = context;
    let alert = TeamMemberAlert {
        team_id,
        team_alias: token.view.team_alias.as_deref(),
        team_metadata: token.view.team_metadata.as_ref().map(|payload| &payload.0),
        organization_id: token.view.token.org_id.as_deref(),
        user_id,
        user_email,
        spend,
        max_budget: Money::Finite(max_budget),
    };
    team_member_alert_check(&alert, deps.alerts);
    AuthFailure::BudgetExceeded {
        message: format!(
            "Budget has been exceeded! TeamMember={user_id}:{team_id} Current cost: {spend}, Max budget: {max_budget}"
        ),
        status_code: Some(BUDGET_EXCEEDED_STATUS),
        llm_provider: String::new(),
    }
}

// the cache read, then the budget-including row query whose result is remembered for five seconds
async fn membership(
    members: &dyn TeamMemberSource,
    user_id: &str,
    team_id: &str,
) -> Result<Option<LiteLLMTeamMembership>, Box<AuthFailure>> {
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
) -> Result<Option<Decimal>, Box<AuthFailure>> {
    let now = deps.clock.now().with_timezone(&Utc);
    let effective = match budget {
        MembershipBudget::Full(row) => row.budget.effective_max_budget(now),
        MembershipBudget::Base(row) => row.effective_max_budget(now),
    };
    effective.map_err(|error| Box::new(errors::other(error.to_string())))
}
