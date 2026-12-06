use betterlite_auth::auth_identity::records::Principal;
use betterlite_auth::management_routes::key_routes::KeyManagementRoute;
use betterlite_auth::user_roles::UserRole;
use betterlite_config::sections::key_access::KeyGeneration;
use betterlite_config::sections::org_admin_keys::Settings as OrgAdminKeySettings;
use betterlite_db::budget_permission_rows::JsonData;
use betterlite_db::team_rows::archived::LiteLLMTeamTableCachedObj;
use betterlite_error::proxy_exception::ProxyException;
use betterlite_server_base::key_fields::request::GenerateKeyRequest;
use betterlite_server_base::key_fields::response::GenerateKeyResponse;
use betterlite_server_base::key_fields::values::Amount as KeyAmount;
use betterlite_server_base::management_guards::amounts::Amount as GuardAmount;
use betterlite_server_base::management_guards::caller::check_passthrough_routes;
use betterlite_server_base::management_guards::error::ManagementGuardError;

use crate::key_access::generation::key_generation_check;
use crate::key_access::service_account::{TeamDirectory, validate_service_account_team};
use crate::key_delegation::request::KeyDelegationRequest;
use crate::key_delegation::routes::check_routes_permission;
use crate::key_patch_fields::soft_budget::{MAX_BUDGET, SOFT_BUDGET, validate_budget};
use crate::org_admin_keys::check_org_admin_key_generation;
use crate::python_hooks::slots::LoadedHook;

use super::caller::KeyCaller;
use super::effects::KeyManagementEffects;
use super::error::{CaughtFailure, DetailValue};
use super::hooks::enforce_key_generate_hook;

mod service;

pub const DATABASE_MESSAGE: &str = "DB not connected. This endpoint needs a database; set DATABASE_URL to a PostgreSQL connection string (postgresql://...) to enable it. See https://docs.litellm.ai/docs/proxy/virtual_keys";

// The settings both routes read: B10015's org-admin switch, B771's key generation policy and B1224's custom hook.
#[derive(Clone)]
pub struct KeyManagementSettings<'hook> {
    pub org_admin: OrgAdminKeySettings,
    pub key_generation: KeyGeneration,
    pub hook: Option<&'hook LoadedHook>,
}

// What a flow reads besides the effects and the request: the caller, the principal, the settings and the changed-by value.
pub struct RouteCall<'call, 'hook> {
    pub caller: &'call KeyCaller,
    pub principal: &'call Principal,
    pub settings: KeyManagementSettings<'hook>,
    pub changed_by: Option<&'call str>,
}

// generate_key_fn: every failure is caught and handed to B2400, so the caller only ever sees a ProxyException.
pub async fn generate_key<E>(
    effects: &E,
    data: &mut GenerateKeyRequest,
    call: &RouteCall<'_, '_>,
) -> Result<GenerateKeyResponse, ProxyException>
where
    E: KeyManagementEffects + ?Sized,
{
    match run_normal(effects, data, call).await {
        Ok(response) => Ok(response),
        Err(failure) => {
            tracing::error!(
                "litellm.proxy.proxy_server.generate_key_fn(): Exception occurred - {}",
                failure.message()
            );
            Err(effects.handle_exception(failure))
        }
    }
}

async fn run_normal<E>(
    effects: &E,
    data: &mut GenerateKeyRequest,
    call: &RouteCall<'_, '_>,
) -> Result<GenerateKeyResponse, CaughtFailure>
where
    E: KeyManagementEffects + ?Sized,
{
    require_database(effects)?;
    tracing::debug!("entered /key/generate");
    check_org_admin(call.caller, &call.settings)?;
    validate_normal_budgets(&*data)?;
    enforce_key_generate_hook(call.settings.hook, &*data).await?;
    route_checks(&*data, call.caller, call.principal)?;
    assign_owner(data, call.caller);
    let team = lookup_team_normal(effects, &*data, call.caller).await?;
    policy_check(
        call.caller,
        team.as_ref(),
        &*data,
        KeyManagementRoute::KeyGenerate,
        &call.settings,
    )?;
    let project_id = data
        .base
        .base
        .project_id
        .as_ref()
        .and_then(Option::as_deref);
    effects
        .key_limits(team.as_ref(), project_id, &*data)
        .await?;
    effects
        .generate(&*data, team.as_ref(), call.changed_by)
        .await
}

// generate_service_account_key_fn: no local catch, so an HTTPException keeps its FastAPI shape and only B2400's callers map the rest.
pub async fn generate_service_account_key<E>(
    effects: &E,
    teams: Option<&dyn TeamDirectory>,
    data: &mut GenerateKeyRequest,
    call: &RouteCall<'_, '_>,
) -> Result<GenerateKeyResponse, CaughtFailure>
where
    E: KeyManagementEffects + ?Sized,
{
    require_database(effects)?;
    check_org_admin(call.caller, &call.settings)?;
    route_checks(&*data, call.caller, call.principal)?;
    validate_service_account_team(
        data.base.base.team_id.as_ref().and_then(Option::as_deref),
        teams,
    )
    .await?;
    service::stamp_service_account_id(data);
    tracing::debug!("entered /key/generate");
    enforce_key_generate_hook(call.settings.hook, &*data).await?;
    let team = service::lookup_team(effects, &*data, call.caller).await;
    effects.key_limits(team.as_ref(), None, &*data).await?;
    policy_check(
        call.caller,
        team.as_ref(),
        &*data,
        KeyManagementRoute::KeyGenerateServiceAccount,
        &call.settings,
    )?;
    data.base.base.user_id = Some(None);
    effects
        .generate(&*data, team.as_ref(), call.changed_by)
        .await
}

fn check_org_admin(
    caller: &KeyCaller,
    settings: &KeyManagementSettings<'_>,
) -> Result<(), CaughtFailure> {
    match caller.user_role {
        Some(role) => {
            check_org_admin_key_generation(role, &settings.org_admin).map_err(CaughtFailure::from)
        }
        None => Ok(()),
    }
}

fn require_database<E>(effects: &E) -> Result<(), CaughtFailure>
where
    E: KeyManagementEffects + ?Sized,
{
    if effects.has_database() {
        return Ok(());
    }
    Err(CaughtFailure::Http {
        status: 500,
        detail: DetailValue::Error(DATABASE_MESSAGE.to_owned()),
    })
}

// B892's allowed-routes check runs on the real field-presence bit, then B861's pass-through check.
fn route_checks(
    data: &GenerateKeyRequest,
    caller: &KeyCaller,
    principal: &Principal,
) -> Result<(), CaughtFailure> {
    let delegation = KeyDelegationRequest::from(&data.base);
    check_routes_permission(
        &delegation.allowed_routes,
        false,
        caller.delegation_caller(),
    )?;
    check_passthrough(data, principal)?;
    Ok(())
}

// B771's key_generation_check, with the team row and route each generate fn passes.
fn policy_check(
    caller: &KeyCaller,
    team: Option<&LiteLLMTeamTableCachedObj>,
    data: &GenerateKeyRequest,
    route: KeyManagementRoute,
    settings: &KeyManagementSettings<'_>,
) -> Result<(), CaughtFailure> {
    key_generation_check(
        &caller.team_caller(),
        team.map(|team| &team.team.fields.base),
        data,
        route,
        &settings.key_generation,
    )
    .map_err(CaughtFailure::from)
}

// The route checks max_budget before soft_budget, and only the normal route runs them.
fn validate_normal_budgets(data: &GenerateKeyRequest) -> Result<(), CaughtFailure> {
    validate_budget(MAX_BUDGET, guard_amount(data.base.base.max_budget.as_ref()))?;
    validate_budget(
        SOFT_BUDGET,
        guard_amount(data.generate.soft_budget.as_ref()),
    )?;
    Ok(())
}

pub(crate) fn guard_amount(field: Option<&Option<KeyAmount>>) -> Option<GuardAmount> {
    field
        .and_then(Option::as_ref)
        .map(|amount| GuardAmount::Finite(amount.0))
}

fn check_passthrough(
    data: &GenerateKeyRequest,
    principal: &Principal,
) -> Result<(), ManagementGuardError> {
    let routes = data
        .base
        .key_fields
        .allowed_passthrough_routes
        .as_ref()
        .and_then(Option::as_ref);
    let metadata = data
        .base
        .base
        .metadata
        .as_ref()
        .and_then(Option::as_ref)
        .map(|payload| JsonData::Object(payload.0.clone()));
    check_passthrough_routes(
        principal,
        routes.map(Vec::as_slice),
        metadata.as_ref(),
        "key",
    )
}

// LIT-1884: a non-admin caller that sent no user_id owns the key it creates, even when it has no user_id itself.
fn assign_owner(data: &mut GenerateKeyRequest, caller: &KeyCaller) {
    let owned = matches!(caller.user_role, Some(UserRole::ProxyAdmin))
        || data
            .base
            .base
            .user_id
            .as_ref()
            .and_then(Option::as_deref)
            .is_some();
    if owned {
        return;
    }
    data.base.base.user_id = Some(caller.user_id.clone());
    tracing::warn!(
        "key/generate: auto-assigning user_id={:?} for non-admin caller",
        caller.user_id
    );
}

async fn lookup_team_normal<E>(
    effects: &E,
    data: &GenerateKeyRequest,
    caller: &KeyCaller,
) -> Result<Option<LiteLLMTeamTableCachedObj>, CaughtFailure>
where
    E: KeyManagementEffects + ?Sized,
{
    let Some(team_id) = data.base.base.team_id.as_ref().and_then(Option::as_deref) else {
        return Ok(None);
    };
    match effects
        .lookup_team(team_id, caller.parent_otel_span.as_ref())
        .await
    {
        Ok(team) => Ok(Some(team)),
        Err(error) => {
            tracing::debug!("Error getting team object in `/key/generate`: {error}");
            if matches!(caller.user_role, Some(UserRole::ProxyAdmin)) {
                return Ok(None);
            }
            Err(CaughtFailure::Http {
                status: 400,
                detail: DetailValue::Text(format!(
                    "Team not found for team_id={team_id}. Non-admin users cannot create keys for non-existent teams."
                )),
            })
        }
    }
}
