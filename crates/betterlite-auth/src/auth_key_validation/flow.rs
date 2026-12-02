use betterlite_db::budget_permission_rows::JsonData;
use betterlite_db::identity_rows::PydanticBool;
use betterlite_db::identity_rows::user::LiteLLMUserTable;
use betterlite_models::model_registration::JsonObject;
use chrono::Utc;
use secrecy::SecretString;
use tracing::{debug, info};

use crate::auth_errors::conversion::AuthFailure;
use crate::auth_key_budgets::effective_budgets;
use crate::auth_key_budgets::key_budget::KeyBudgets;
use crate::auth_key_budgets::money::Money;
use crate::auth_request_models::RequestedModels;
use crate::auth_user_lookup::lookup::UserLookupRequest;
use crate::resolved_key::auth::UserAPIKeyAuth;

use super::budget_checks::{BudgetCheck, budget_checks};
use super::errors;
use super::ports::{Dependencies, ProjectSnapshot, model_from_request};
use super::session;
use super::team_member::check_team_member_budget;

const BLOCKED_KEY: &str = "Key is blocked. Update via `/key/unblock` if you're an admin.";

// the request's route and credential facts the checks read without the whole stage request
pub(super) struct Stage<'request> {
    pub(super) route: &'request str,
    pub(super) presented: Option<&'request SecretString>,
    pub(super) end_user_id: Option<&'request str>,
}

// the shared checks in the pinned order: every earlier failure stops the checks after it
pub(super) async fn validate_token(
    deps: &Dependencies<'_>,
    token: &mut UserAPIKeyAuth,
    request_data: &mut JsonObject,
    stage: &Stage<'_>,
) -> Result<Option<LiteLLMUserTable>, Box<AuthFailure>> {
    let Prepared {
        user,
        model,
        skip,
        budgets,
    } = prepare(deps, token, request_data, stage).await?;
    if !skip {
        let mut checks = BudgetCheck {
            deps,
            token,
            user: user.as_ref(),
            request_data,
            route: stage.route,
            model,
            budgets,
        };
        budget_checks(&mut checks).await?;
    }
    session::refresh_team(deps, token).await?;
    if let (Some(project_id), Some(source)) =
        (token.view.token.project_id.as_deref(), deps.projects)
        && let Some(ProjectSnapshot { metadata, alias }) = source.get(project_id).await?
    {
        token.view.project_metadata = metadata;
        token.view.project_alias = alias;
    }
    session::schedule_global_alert(deps, token).await?;
    Ok(user)
}

// what the budget checks need from the checks that ran before them
struct Prepared {
    user: Option<LiteLLMUserTable>,
    model: Option<RequestedModels>,
    skip: bool,
    budgets: KeyBudgets,
}

// the checks up to and including expiry, whose verdict decides the budget block
async fn prepare(
    deps: &Dependencies<'_>,
    token: &mut UserAPIKeyAuth,
    request_data: &mut JsonObject,
    stage: &Stage<'_>,
) -> Result<Prepared, Box<AuthFailure>> {
    let budgets = apply_temp_budget(deps, token)?;
    if token.view.token.blocked == Some(PydanticBool(true)) {
        return Err(Box::new(errors::other(BLOCKED_KEY.to_owned())));
    }
    if let Some(access) = deps.access {
        access.enforce(token, request_data, stage.route).await?;
    }
    deps.prefetch.prefetch(token, stage.end_user_id).await;
    let user = load_user(deps, token).await?;
    let model = model_from_request(deps, request_data, stage.route, token)?;
    let skip = skip_budget_checks(deps, model.as_ref());
    if !skip {
        let user_email = user.as_ref().and_then(|row| row.user_email.as_deref());
        check_team_member_budget(deps, token, user_email).await?;
    }
    if token.view.token.expires.is_some() {
        session::check_expiry(
            token,
            stage.presented,
            deps.minimum_custom_key_length,
            deps.clock.now(),
        )?;
    }
    Ok(Prepared {
        user,
        model,
        skip,
        budgets,
    })
}

// the model_copy keeps the adjusted maximum for every later budget check
fn apply_temp_budget(
    deps: &Dependencies<'_>,
    token: &mut UserAPIKeyAuth,
) -> Result<KeyBudgets, Box<AuthFailure>> {
    let now = deps.clock.now().with_timezone(&Utc);
    let budgets = effective_budgets(token, now)
        .map_err(|error| Box::new(errors::other(error.to_string())))?;
    if let Some(maximum) = budgets.max_budget.and_then(Money::finite_value) {
        token.view.token.max_budget = Some(maximum);
    }
    Ok(budgets)
}

// get_user_object(upsert=False): every failure logs at debug and the user stays absent
async fn load_user(
    deps: &Dependencies<'_>,
    token: &mut UserAPIKeyAuth,
) -> Result<Option<LiteLLMUserTable>, Box<AuthFailure>> {
    let Some(user_id) = token.view.token.user_id.clone() else {
        return Ok(None);
    };
    let Some(lookup) = deps.users else {
        return Ok(None);
    };
    let request = UserLookupRequest {
        user_id: Some(&user_id),
        sso_user_id: None,
        user_email: None,
        user_id_upsert: false,
        check_db_only: None,
    };
    let user = match lookup.get_user_object(request).await {
        Ok(user) => user,
        Err(error) => {
            debug!(error = %error, "Unable to get user from db/cache. Setting user_obj to None");
            None
        }
    };
    if let Some(row) = user.as_ref() {
        token
            .extra
            .user_model_max_budget
            .clone_from(&row.model_max_budget.0);
        if scim_inactive(row) {
            return Err(Box::new(errors::other(format!(
                "User={user_id} has been deactivated via SCIM. Keys owned by this user cannot be used."
            ))));
        }
    }
    Ok(user)
}

fn scim_inactive(user: &LiteLLMUserTable) -> bool {
    user.metadata
        .as_ref()
        .and_then(|metadata| metadata.0.get("scim_active"))
        == Some(&JsonData::Bool(false))
}

// _is_model_cost_zero needs a resolved model and the router; a skipped budget still lets expiry run
fn skip_budget_checks(deps: &Dependencies<'_>, model: Option<&RequestedModels>) -> bool {
    if !deps.has_router {
        return false;
    }
    let Some(requested) = model else {
        return false;
    };
    let skip = deps.zero_cost.is_zero(requested);
    if skip {
        info!(model = ?requested, "Skipping all budget checks for zero-cost model");
    }
    skip
}
