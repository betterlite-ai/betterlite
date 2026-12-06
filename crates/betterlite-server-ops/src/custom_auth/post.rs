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
    // a real read needs B753's database-backed lookup, which no test in this crate builds; the reader it delegates to is tested at its owner
    #[cfg_attr(test, mutants::skip)]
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

// the request pieces the post checks read and may rewrite
struct PostRequest<'request> {
    data: &'request mut JsonObject,
    route: &'request str,
}

// _run_post_custom_auth_checks: the end user, expiry, the optional common checks, then every budget, then the project
pub async fn run_post_custom_checks(
    token: UserAPIKeyAuth,
    request_data: &mut JsonObject,
    route: &str,
    checks: &PostChecks<'_>,
    ports: &PostPorts<'_>,
) -> Result<UserAPIKeyAuth, AuthFailure> {
    let mut request = PostRequest {
        data: request_data,
        route,
    };
    let (prepared, post) = prepare(token, &mut request, checks, ports).await?;
    let (checked, validated, skip, models) =
        apply_budgets(&prepared, post, &mut request, checks, ports).await?;
    finish(&checked, validated, skip, &models, ports).await
}

async fn prepare(
    token: UserAPIKeyAuth,
    request: &mut PostRequest<'_>,
    checks: &PostChecks<'_>,
    ports: &PostPorts<'_>,
) -> Result<(UserAPIKeyAuth, PostToken), AuthFailure> {
    let resolved = if PostToken::new(&token)?.view.end_user_id.is_some() {
        load_end_user(token, request.route, checks, ports).await?
    } else {
        token
    };
    let post = PostToken::new(&resolved)?;
    expiry::check_expiry(
        post.view.token.expires.as_ref(),
        post.view.token.token.as_ref(),
        checks.minimum_custom_key_length,
        checks.now,
    )?;
    if checks.run_common_checks {
        ports
            .access
            .enforce(&resolved, request.data, request.route)
            .await?;
    }
    Ok((resolved, post))
}

async fn apply_budgets(
    token: &UserAPIKeyAuth,
    mut post: PostToken,
    request: &mut PostRequest<'_>,
    checks: &PostChecks<'_>,
    ports: &PostPorts<'_>,
) -> Result<(UserAPIKeyAuth, PostToken, bool, Vec<String>), AuthFailure> {
    let team_id = post.view.token.team_id.clone();
    let (current, mut models) = resolve_models(request, team_id.as_deref(), ports)?;
    let skip = current
        .as_ref()
        .is_some_and(|model| checks.has_router && ports.zero_cost.is_zero(model));
    if key_budget_enforced(skip, &post, &models) {
        check_key_model_budgets(token, &models, request, ports).await?;
        models = resolve_models(request, team_id.as_deref(), ports)?.1;
    }
    let user_budget = ports
        .user_budget
        .read(post.view.token.user_id.as_deref())
        .await;
    post.set_user_model_max_budget(user_budget.as_ref());
    let rebuilt = post.rebuild()?;
    let validated = PostToken::new(&rebuilt)?;
    Ok((rebuilt, validated, skip, models))
}

async fn finish(
    token: &UserAPIKeyAuth,
    mut post: PostToken,
    skip: bool,
    models: &[String],
    ports: &PostPorts<'_>,
) -> Result<UserAPIKeyAuth, AuthFailure> {
    if !skip && !models.is_empty() {
        check_user_model_budget(ports.user_model_budget, token, models)
            .await
            .map_err(|error| limiter_failure(&error))?;
    }
    enforce_end_user_model_budgets(skip, &post, models, ports.end_user_model_budget).await?;
    refresh_project(&mut post, ports.projects).await?;
    post.rebuild()
}

fn resolve_models(
    request: &PostRequest<'_>,
    team_id: Option<&str>,
    ports: &PostPorts<'_>,
) -> Result<(Option<RequestedModels>, Vec<String>), AuthFailure> {
    let current = request_models(ports.models, request.data, request.route, team_id)?;
    let models = model_names(&current);
    Ok((current, models))
}

async fn check_key_model_budgets(
    token: &UserAPIKeyAuth,
    models: &[String],
    request: &mut PostRequest<'_>,
    ports: &PostPorts<'_>,
) -> Result<(), AuthFailure> {
    for model in models {
        ports
            .key_budget
            .check(token, model, request.data, request.route)
            .await?;
    }
    Ok(())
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
        && !post.view.token.model_max_budget.0.is_empty()
        && !current_models.is_empty()
        && post.view.token.token.is_some()
}

async fn enforce_end_user_model_budgets(
    skip: bool,
    post: &PostToken,
    current_models: &[String],
    limiter: &dyn EndUserModelBudgetLimiter,
) -> Result<(), AuthFailure> {
    let (Some(budget), Some(end_user_id)) = (
        post.end_user_model_max_budget(),
        post.view.end_user_id.as_deref(),
    ) else {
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
    let Some(project_id) = post.view.token.project_id.as_deref().map(str::to_owned) else {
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
