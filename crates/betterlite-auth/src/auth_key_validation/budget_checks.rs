use betterlite_db::identity_rows::user::LiteLLMUserTable;
use betterlite_models::model_registration::JsonObject;
use chrono::Utc;

use crate::auth_context_sources::budgets::model_names_for_budget_checks;
use crate::auth_errors::conversion::AuthFailure;
use crate::auth_key_budgets::Admission;
use crate::auth_key_budgets::KeyBudgets;
use crate::auth_key_budgets::key_budget::virtual_key_max_budget_check;
use crate::auth_key_budgets::max_alert::max_budget_alert_check;
use crate::auth_key_budgets::soft::virtual_key_soft_budget_check;
use crate::auth_model_budgets::checks::check_user_model_budget;
use crate::auth_request_models::RequestedModels;
use crate::resolved_key::auth::UserAPIKeyAuth;
use crate::route_match::classifier::is_llm_api_route;
use crate::route_match::templates::RouteValue;

use super::errors;
use super::ports::Dependencies;

pub(super) struct BudgetCheck<'request, 'deps> {
    pub(super) deps: &'request Dependencies<'deps>,
    pub(super) token: &'request mut UserAPIKeyAuth,
    pub(super) user: Option<&'request LiteLLMUserTable>,
    pub(super) request_data: &'request mut JsonObject,
    pub(super) route: &'request str,
    pub(super) model: Option<RequestedModels>,
    pub(super) budgets: KeyBudgets,
}

// the threshold alert, the hard check on LLM routes, and the soft check, in that order
pub(super) async fn budget_checks(context: &mut BudgetCheck<'_, '_>) -> Result<(), AuthFailure> {
    let admission = Admission {
        reader: context.deps.spend,
        alerts: context.deps.alerts,
        durations: context.deps.durations,
        global_alert_emails: context.deps.global_alert_emails,
        alert_fraction: context.deps.alert_fraction,
        throttle_pct: context.deps.throttle_pct,
        now: context.deps.clock.now().with_timezone(&Utc),
        user_email: context.user.and_then(|row| row.user_email.as_deref()),
    };
    max_budget_alert_check(context.token, &context.budgets, &admission)
        .map_err(|error| errors::other(error.to_string()))?;
    if is_llm_api_route(&RouteValue::Text(context.route)) {
        virtual_key_max_budget_check(context.token, &context.budgets, &admission)
            .await
            .map_err(errors::key_budget_failure)?;
    }
    virtual_key_soft_budget_check(
        context.token,
        &context.budgets,
        admission.user_email,
        context.deps.alerts,
    );
    let models = model_budget_checks(context).await?;
    user_and_end_user_budgets(context, &models).await
}

// the key's per-model budgets, then the model names recomputed after a fallback rewrite
async fn model_budget_checks(
    context: &mut BudgetCheck<'_, '_>,
) -> Result<Vec<String>, AuthFailure> {
    let mut models = context
        .model
        .as_ref()
        .map_or_else(Vec::new, model_names_for_budget_checks);
    let configured = !context.token.view.token.model_max_budget.0.is_empty()
        && context.deps.has_database
        && !models.is_empty()
        && context.token.view.token.token.is_some();
    if !configured {
        return Ok(models);
    }
    if let Some(key_budget) = context.deps.key_budget {
        for name in &models {
            key_budget
                .check(context.token, name, context.request_data, context.route)
                .await?;
        }
    }
    context.model = model_from_request(
        context.deps,
        context.request_data,
        context.route,
        context.token,
    )?;
    models = context
        .model
        .as_ref()
        .map_or_else(Vec::new, model_names_for_budget_checks);
    Ok(models)
}

async fn user_and_end_user_budgets(
    context: &mut BudgetCheck<'_, '_>,
    models: &[String],
) -> Result<(), AuthFailure> {
    if models.is_empty() {
        return Ok(());
    }
    if let Some(user_budget) = context.deps.user_model_budget {
        check_user_model_budget(user_budget, context.token, models)
            .await
            .map_err(|error| errors::class_failure(&error))?;
    }
    let Some(end_user_budget) = context.deps.end_user_model_budget else {
        return Ok(());
    };
    let Some(budget) = context.token.view.end_user_model_max_budget.as_ref() else {
        return Ok(());
    };
    if budget.0.is_empty() {
        return Ok(());
    }
    let Some(end_user_id) = context.token.view.end_user_id.as_deref() else {
        return Ok(());
    };
    for model in models {
        end_user_budget
            .is_end_user_within_model_budget(end_user_id, &budget.0, model)
            .await
            .map_err(|error| errors::class_failure(&error))?;
    }
    Ok(())
}

fn model_from_request(
    deps: &Dependencies<'_>,
    request_data: &JsonObject,
    route: &str,
    token: &UserAPIKeyAuth,
) -> Result<Option<RequestedModels>, AuthFailure> {
    deps.models
        .model(request_data, route, token.view.token.team_id.as_deref())
}
