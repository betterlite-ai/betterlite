use betterlite_error::error::details::BudgetExceededDetails;

use crate::auth_errors::conversion::budget_details_exception;
use crate::auth_key_budgets::key_budget::BUDGET_EXCEEDED_STATUS;
use crate::auth_key_budgets::windows::virtual_key_multi_budget_check;
use crate::auth_pricing::request::{RequestFacts, reject_clientside_tags_check};
use crate::auth_tenant_budgets::{access_groups, organization, tags};
use crate::current_spend::{SpendQuery, WindowDescriptors};
use crate::team_budget_admission::TeamRequest;
use crate::team_budget_admission::hard::team_max_budget_check;
use crate::team_budget_admission::member::check_team_member_budget;
use crate::team_budget_admission::soft::team_soft_budget_check;
use crate::team_budget_admission::windows::team_multi_budget_check;

use super::context::{Collaborators, RequestState, USER_EVENT_GROUP, UserBudgetAlert};
use super::error::CommonChecksError;
use super::pre::Preloaded;

// the post-stamp tag refusal, then the budget scopes whose first failure in scope order escapes after every sibling settled
pub async fn run(
    request: &mut RequestState<'_>,
    deps: &Collaborators<'_>,
    pre: &Preloaded,
    matched: &[String],
) -> Result<(), CommonChecksError> {
    reject_clientside_tags_check(
        request.pricing_settings.reject_clientside_tags,
        &RequestFacts {
            method: request.method,
            route: request.route,
            body: request.body,
        },
    )
    .map_err(CommonChecksError::Proxy)?;
    if pre.skip_all {
        return Ok(());
    }
    // the key tags reach the tag budget check only when both run before the gathered scopes
    if let Some(token) = request.token.as_deref() {
        deps.metadata.pre_seed_metadata(request.body, request.route);
        deps.metadata
            .apply_key_tags(request.body, &token.view.token.metadata);
    }
    let request_tags = deps.metadata.tags(request.body);
    let mut first = None;
    record(
        &mut first,
        team_max_budget_check(deps.teams, &team_request(request, pre))
            .await
            .map_err(|error| CommonChecksError::team_budget(error)),
    );
    record(
        &mut first,
        team_multi_budget_check(deps.teams, request.team)
            .await
            .map_err(|error| CommonChecksError::team_budget(error)),
    );
    record(&mut first, check_key_windows(request, deps).await);
    // the soft scope never denies; it only queues its alert
    team_soft_budget_check(
        request.team,
        request.token.as_deref(),
        deps.teams.team_alerts,
    );
    record(
        &mut first,
        organization::max_budget_check(
            request.token.as_deref_mut(),
            request.team,
            deps.tenant_sources.organizations,
            deps.tenant,
        )
        .await
        .map_err(|error| CommonChecksError::tenant(error)),
    );
    record(
        &mut first,
        tags::max_budget_check(&request_tags, deps.tenant_sources, deps.tenant)
            .await
            .map_err(|error| CommonChecksError::tenant(error)),
    );
    let group_budget = if matched.is_empty() {
        Ok(())
    } else {
        access_groups::access_group_max_budget_check(matched, deps.tenant_sources, deps.tenant)
            .await
            .map_err(|error| CommonChecksError::tenant(error))
    };
    record(&mut first, group_budget);
    record(&mut first, check_user_budget(request, deps).await);
    record(
        &mut first,
        check_team_member_budget(deps.teams, &team_request(request, pre))
            .await
            .map_err(|error| CommonChecksError::team_budget(error)),
    );
    if let (Some(end_user), Some(budget)) = (request.end_user, deps.end_user_budget)
        && end_user.litellm_budget_table.is_some()
    {
        record(
            &mut first,
            budget.check_budget(end_user, request.route).await,
        );
    }
    first.map_or(Ok(()), Err)
}

fn team_request<'state>(
    request: &'state RequestState<'_>,
    pre: &'state Preloaded,
) -> TeamRequest<'state> {
    TeamRequest {
        team: request.team,
        token: request.token.as_deref(),
        user_email: request.user.and_then(|row| row.user_email.as_deref()),
        model: &pre.model,
        membership: pre.membership.clone(),
    }
}

// _virtual_key_multi_budget_check runs in the batch only for a request that carries a token
async fn check_key_windows(
    request: &RequestState<'_>,
    deps: &Collaborators<'_>,
) -> Result<(), CommonChecksError> {
    let Some(token) = request.token.as_deref() else {
        return Ok(());
    };
    virtual_key_multi_budget_check(
        token,
        deps.teams.reader,
        deps.teams.durations,
        deps.teams.now,
    )
    .await
    .map_err(|error| CommonChecksError::key_budget(error))
}

// _user_max_budget_check: a missing row or ceiling skips, and a team key needs the setting's exact true
async fn check_user_budget(
    request: &RequestState<'_>,
    deps: &Collaborators<'_>,
) -> Result<(), CommonChecksError> {
    let Some(budget) = request.user_budget else {
        return Ok(());
    };
    if !request.settings.apply_user_budget_to_team_keys && request.team.is_some() {
        return Ok(());
    }
    let counter_key = format!("spend:user:{}", budget.user_id.as_str());
    let query = SpendQuery {
        counter_key: &counter_key,
        fallback_spend: budget.spend,
        max_budget: budget.max_budget.finite_value(),
        window: WindowDescriptors {
            entity_type: None,
            entity_id: None,
            duration: None,
            start: None,
        },
        fallback_authoritative: false,
    };
    let spend = deps.teams.reader.read_spend(&query).await?;
    if let Some(sink) = deps.user_alerts {
        sink.schedule_user_budget(UserBudgetAlert {
            spend,
            max_budget: budget.max_budget,
            user_id: budget.user_id.clone(),
            user_email: budget.user_email.clone(),
            event_group: USER_EVENT_GROUP,
        });
    }
    // the alert is scheduled before the finite equality denial, and a nonfinite ceiling never denies
    let Some(ceiling) = budget.max_budget.finite_value() else {
        return Ok(());
    };
    if spend < ceiling {
        return Ok(());
    }
    let message = format!(
        "ExceededBudget: User={} over budget. Spend={spend}, Budget={ceiling}",
        budget.user_id.as_str()
    );
    Err(CommonChecksError::Proxy(Box::new(
        budget_details_exception(&BudgetExceededDetails {
            current_cost: spend,
            max_budget: ceiling,
            message: Some(message),
            provider: String::new(),
            entity_type: Some(USER_EVENT_GROUP.to_owned()),
            entity_id: Some(budget.user_id.clone()),
            status_code: BUDGET_EXCEEDED_STATUS,
        }),
    )))
}

// return_exceptions=True: every sibling settles, and only the first error in scope order escapes
fn record(first: &mut Option<CommonChecksError>, result: Result<(), CommonChecksError>) {
    if let Err(error) = result
        && first.is_none()
    {
        *first = Some(error);
    }
}
