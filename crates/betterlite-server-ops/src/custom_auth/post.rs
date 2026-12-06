use async_trait::async_trait;
use betterlite_auth::auth_context_sources::budgets::model_names_for_budget_checks;
use betterlite_auth::auth_errors::conversion::{AuthFailure, budget_details_exception};
use betterlite_auth::auth_key_validation::ports::{
    EndUserModelBudgetLimiter, KeyAccessEnforcer, KeyBudgetFallback, ProjectSource, RequestModels,
    ZeroCostProbe,
};
use betterlite_auth::auth_model_budgets::checks::{
    ModelMaxBudget, check_user_model_budget, read_user_model_max_budget,
};
use betterlite_auth::auth_model_budgets::limits::UserModelBudgetLimiter;
use betterlite_auth::auth_request_models::RequestedModels;
use betterlite_auth::auth_user_lookup::lookup::UserLookup;
use betterlite_auth::key_context::end_user::{
    EndUserEnrichment, EndUserSource, lookup_end_user_and_budget,
};
use betterlite_auth::resolved_key::auth::UserAPIKeyAuth;
use betterlite_db::identity_rows::end_user::LiteLLMEndUserTable;
use betterlite_error::error::{ErrorClass, class_message};
use betterlite_models::model_registration::JsonObject;
use chrono::{DateTime, FixedOffset};

use super::expiry;
use super::token::PostToken;

// _check_end_user_budget, behind B739's port so the spend services stay with their owners
#[async_trait]
pub trait EndUserBudgetCheck: Send + Sync {
    async fn check(&self, end_user: &LiteLLMEndUserTable, route: &str) -> Result<(), AuthFailure>;
}

// _read_user_model_max_budget, behind a port so tests need no user store
#[async_trait]
pub trait UserModelBudgetLookup: Send + Sync {
    async fn read(&self, user_id: Option<&str>) -> Option<ModelMaxBudget>;
}

// B753's reader is the production answer for that port
pub struct B753UserBudget<'lookup>(pub &'lookup UserLookup);

#[async_trait]
impl UserModelBudgetLookup for B753UserBudget<'_> {
    async fn read(&self, user_id: Option<&str>) -> Option<ModelMaxBudget> {
        read_user_model_max_budget(Some(self.0), user_id).await
    }
}

pub struct PostChecks<'settings> {
    pub run_common_checks: bool,
    pub has_router: bool,
    pub minimum_custom_key_length: i64,
    pub max_end_user_budget_id: Option<&'settings str>,
    pub now: DateTime<FixedOffset>,
}

// the collaborators the post-check sequence reads; the state slot supplies them once their owners install them
pub struct PostPorts<'ports> {
    pub end_users: &'ports dyn EndUserSource,
    pub end_user_budget: &'ports dyn EndUserBudgetCheck,
    pub access: &'ports dyn KeyAccessEnforcer,
    pub models: &'ports dyn RequestModels,
    pub zero_cost: &'ports dyn ZeroCostProbe,
    pub key_budget: &'ports dyn KeyBudgetFallback,
    pub user_budget: &'ports dyn UserModelBudgetLookup,
    pub user_model_budget: &'ports dyn UserModelBudgetLimiter,
    pub end_user_model_budget: &'ports dyn EndUserModelBudgetLimiter,
    pub projects: &'ports dyn ProjectSource,
}

// _run_post_custom_auth_checks: the end user, expiry, the optional common checks, then every budget, then the project
pub async fn run_post_custom_checks(
    mut token: UserAPIKeyAuth,
    request_data: &mut JsonObject,
    route: &str,
    checks: &PostChecks<'_>,
    ports: &PostPorts<'_>,
) -> Result<UserAPIKeyAuth, AuthFailure> {
    if PostToken::new(&token)?.end_user_id().is_some() {
        token = load_end_user(token, route, checks, ports).await?;
    }
    let mut post = PostToken::new(&token)?;
    expiry::check_expiry(
        post.expires(),
        post.token(),
        checks.minimum_custom_key_length,
        checks.now,
    )?;
    if checks.run_common_checks {
        ports.access.enforce(&token, request_data, route).await?;
    }
    let team_id = post.view().token.team_id.clone();
    let mut current = request_models(ports.models, request_data, route, team_id.as_deref())?;
    let mut current_models = model_names(&current);
    let skip = current
        .as_ref()
        .is_some_and(|model| checks.has_router && ports.zero_cost.is_zero(model));
    if key_budget_enforced(skip, &post, &current_models) {
        for model in &current_models {
            ports
                .key_budget
                .check(&token, model, request_data, route)
                .await?;
        }
        current = request_models(ports.models, request_data, route, team_id.as_deref())?;
        current_models = model_names(&current);
    }
    let user_budget = ports.user_budget.read(post.user_id()).await;
    post.set_user_model_max_budget(user_budget.as_ref());
    token = post.rebuild()?;
    post = PostToken::new(&token)?;
    if !skip && !current_models.is_empty() {
        check_user_model_budget(ports.user_model_budget, &token, &current_models)
            .await
            .map_err(|error| limiter_failure(&error))?;
    }
    enforce_end_user_model_budgets(skip, &post, &current_models, ports.end_user_model_budget)
        .await?;
    refresh_project(&mut post, ports.projects).await?;
    post.rebuild()
}

async fn load_end_user(
    mut token: UserAPIKeyAuth,
    route: &str,
    checks: &PostChecks<'_>,
    ports: &PostPorts<'_>,
) -> Result<UserAPIKeyAuth, AuthFailure> {
    let found = lookup_end_user_and_budget(EndUserEnrichment {
        token: &mut token,
        source: ports.end_users,
        max_end_user_budget_id: checks.max_end_user_budget_id,
    })
    .await
    .map_err(|error| AuthFailure::Proxy {
        exception: budget_details_exception(&error.details),
        invalid_virtual_key: false,
    })?;
    if let Some(end_user) = found
        && !checks.run_common_checks
    {
        ports.end_user_budget.check(&end_user, route).await?;
    }
    Ok(token)
}

fn request_models(
    models: &dyn RequestModels,
    request_data: &JsonObject,
    route: &str,
    team_id: Option<&str>,
) -> Result<Option<RequestedModels>, AuthFailure> {
    models
        .model(request_data, route, team_id)
        .map_err(|failure| *failure)
}

fn model_names(current: &Option<RequestedModels>) -> Vec<String> {
    current
        .as_ref()
        .map_or_else(Vec::new, model_names_for_budget_checks)
}

// unlike the ordinary key path there is no database prerequisite: a nonempty map and a nonnull token suffice
fn key_budget_enforced(skip: bool, post: &PostToken, current_models: &[String]) -> bool {
    !skip
        && !post.key_model_max_budget().is_empty()
        && !current_models.is_empty()
        && post.token().is_some()
}

async fn enforce_end_user_model_budgets(
    skip: bool,
    post: &PostToken,
    current_models: &[String],
    limiter: &dyn EndUserModelBudgetLimiter,
) -> Result<(), AuthFailure> {
    let (Some(budget), Some(end_user_id)) = (post.end_user_model_max_budget(), post.end_user_id())
    else {
        return Ok(());
    };
    if skip || budget.is_empty() || current_models.is_empty() {
        return Ok(());
    }
    for model in current_models {
        limiter
            .is_end_user_within_model_budget(end_user_id, budget, model)
            .await
            .map_err(|error| limiter_failure(&error))?;
    }
    Ok(())
}

// team / user / end-user objects come from the centralized gate later; only the project mutates the token here
async fn refresh_project(
    post: &mut PostToken,
    projects: &dyn ProjectSource,
) -> Result<(), AuthFailure> {
    let Some(project_id) = post.project_id().map(str::to_owned) else {
        return Ok(());
    };
    let Some(snapshot) = projects.get(&project_id).await? else {
        return Ok(());
    };
    post.set_project(snapshot.metadata.as_ref(), snapshot.alias.as_deref());
    Ok(())
}

// _handle_authentication_error hands a budget rejection its own type and every other exception a 401
fn limiter_failure(error: &ErrorClass) -> AuthFailure {
    let ErrorClass::BudgetExceeded(details) = error else {
        return AuthFailure::Other {
            message: class_message(error),
            param: None,
        };
    };
    AuthFailure::BudgetExceeded {
        message: class_message(error),
        status_code: Some(details.status_code),
        llm_provider: details.provider.clone(),
    }
}
