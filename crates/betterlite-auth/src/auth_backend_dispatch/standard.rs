use betterlite_db::identity_rows::user::LiteLLMUserTable;

use crate::auth_errors::conversion::AuthFailure;
use crate::central_auth_checks::stamps::copy_project;
use crate::resolved_key::auth::UserAPIKeyAuth;
use crate::subject_state::user_scim_deactivated;

use super::dispatch::JwtDispatch;
use super::errors;
use super::ports::{
    AuthenticatedKey, BACKEND_MISSING, BUDGETS_MISSING, MAPPING_MISSING, MODELS_MISSING,
    ModelFacts, ModelRequest, PROJECTS_MISSING, PendingAutoRegister, Ports, RegistrationIdentity,
    RequestContext,
};
use super::settings::DispatchSettings;

pub const ADMIN_SENTINEL: &str = "__JWT_PROXY_ADMIN__";

// JWTAuthManager.auth_builder's result, then the sentinel, the deferred registration and the user-model budget sequence.
pub async fn authorize(
    jwt: JwtDispatch<'_>,
    pending: Option<&PendingAutoRegister>,
    ports: &Ports,
    settings: &DispatchSettings,
) -> Result<UserAPIKeyAuth, Box<AuthFailure>> {
    let Some(backend) = ports.backend.as_deref() else {
        return Err(errors::missing(BACKEND_MISSING));
    };
    let authenticated = backend
        .jwt(jwt.token, jwt.request)
        .await
        .map_err(errors::denied)?;
    let AuthenticatedKey {
        mut token,
        user_object,
        is_proxy_admin,
    } = authenticated;
    ensure_not_scim_deactivated(&token, user_object.as_ref())?;
    if is_proxy_admin {
        if let Some(record) = pending {
            remember_proxy_admin(ports, record, settings.mapping_ttl).await?;
        }
        return Ok(token);
    }
    apply_registration(
        jwt.database,
        pending,
        ports,
        &mut token,
        user_object.as_ref(),
    )
    .await?;
    enforce_budgets(ports, &jwt.request, &mut token).await?;
    Ok(token)
}

// The user row the backend's auth_builder validated can be SCIM-deactivated, which refuses the key.
fn ensure_not_scim_deactivated(
    token: &UserAPIKeyAuth,
    user_object: Option<&LiteLLMUserTable>,
) -> Result<(), Box<AuthFailure>> {
    let Some(user) = user_object else {
        return Ok(());
    };
    if !user_scim_deactivated(user) {
        return Ok(());
    }
    let user_id = token.view.token.user_id.as_deref().unwrap_or_default();
    Err(Box::new(AuthFailure::Http {
        detail: format!(
            "User={user_id} has been deactivated via SCIM. Keys owned by this user cannot be used."
        ),
        param: None,
        status_code: 401,
        invalid_virtual_key: false,
    }))
}

// A pending AUTO_REGISTER replaces the token with the key created from the identity auth_builder validated.
async fn apply_registration(
    database: bool,
    pending: Option<&PendingAutoRegister>,
    ports: &Ports,
    token: &mut UserAPIKeyAuth,
    user_object: Option<&LiteLLMUserTable>,
) -> Result<(), Box<AuthFailure>> {
    let Some(record) = pending else {
        return Ok(());
    };
    if !database {
        return Ok(());
    }
    let jwt_claims = token.extra.jwt_claims.clone();
    let user_email = token.extra.user_email.clone();
    let Some(mut registered) = register_after_policy(ports, record, token).await? else {
        return Ok(());
    };
    registered.extra.jwt_claims = jwt_claims;
    registered.extra.user_email = user_email;
    registered.extra.user_model_max_budget =
        user_object.and_then(|user| user.model_max_budget.0.clone());
    *token = registered;
    Ok(())
}

// The zero-cost skip, the project copy and the per-model budget check, in auth_builder's order.
async fn enforce_budgets(
    ports: &Ports,
    request: &RequestContext<'_>,
    token: &mut UserAPIKeyAuth,
) -> Result<(), Box<AuthFailure>> {
    let facts = resolve_model(ports, request, token.view.token.team_id.as_deref()).await?;
    if facts.zero_cost {
        tracing::info!(
            "Skipping all budget checks for zero-cost model: {}",
            facts.label
        );
    }
    if let Some(project_id) = token.view.token.project_id.clone() {
        let Some(projects) = ports.projects.as_deref() else {
            return Err(errors::missing(PROJECTS_MISSING));
        };
        let project = projects.find(&project_id).await?;
        copy_project(token, project.as_ref());
    }
    if !facts.zero_cost {
        let Some(budgets) = ports.budgets.as_deref() else {
            return Err(errors::missing(BUDGETS_MISSING));
        };
        budgets.check(token, &facts.budget_names).await?;
    }
    Ok(())
}

async fn remember_proxy_admin(
    ports: &Ports,
    pending: &PendingAutoRegister,
    ttl: f64,
) -> Result<(), Box<AuthFailure>> {
    let Some(mapping) = ports.mapping.as_deref() else {
        return Err(errors::missing(MAPPING_MISSING));
    };
    mapping
        .remember_proxy_admin(&pending.cache_key, ADMIN_SENTINEL, ttl)
        .await
        .map_err(errors::denied)
}

async fn register_after_policy(
    ports: &Ports,
    pending: &PendingAutoRegister,
    token: &UserAPIKeyAuth,
) -> Result<Option<UserAPIKeyAuth>, Box<AuthFailure>> {
    let Some(mapping) = ports.mapping.as_deref() else {
        return Err(errors::missing(MAPPING_MISSING));
    };
    let identity = RegistrationIdentity {
        team_id: token.view.token.team_id.as_deref(),
        user_id: token.view.token.user_id.as_deref(),
        org_id: token.view.token.org_id.as_deref(),
        end_user_id: token.view.end_user_id.as_deref(),
        agent_id: token.view.token.agent_id.as_deref(),
    };
    mapping
        .register_after_policy(pending, identity)
        .await
        .map_err(errors::denied)
}

async fn resolve_model(
    ports: &Ports,
    request: &RequestContext<'_>,
    team_id: Option<&str>,
) -> Result<ModelFacts, Box<AuthFailure>> {
    let Some(models) = ports.models.as_deref() else {
        return Err(errors::missing(MODELS_MISSING));
    };
    let model = ModelRequest { request, team_id };
    models.resolve(model).await.map_err(Box::new)
}
