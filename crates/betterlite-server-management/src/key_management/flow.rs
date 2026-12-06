use betterlite_auth::auth_identity::records::Principal;
use betterlite_auth::management_routes::key_routes::KeyManagementRoute;
use betterlite_config::sections::key_access::KeyGeneration;
use betterlite_config::sections::org_admin_keys::Settings as OrgAdminKeySettings;
use betterlite_db::budget_permission_rows::JsonData;
use betterlite_db::identity_rows::Payload;
use betterlite_db::team_rows::archived::LiteLLMTeamTableCachedObj;
use betterlite_db::team_rows::team::TeamBase;
use betterlite_error::proxy_exception::ProxyException;
use betterlite_server_base::key_fields::request::GenerateKeyRequest;
use betterlite_server_base::key_fields::response::GenerateKeyResponse;
use betterlite_server_base::key_fields::values::Amount as KeyAmount;
use betterlite_server_base::management_guards::amounts::Amount as GuardAmount;
use betterlite_server_base::management_guards::caller::check_passthrough_routes;

use crate::key_access::generation::key_generation_check;
use crate::key_access::service_account::{TeamDirectory, validate_service_account_team};
use crate::key_delegation::error::DelegationError;
use crate::key_delegation::request::KeyDelegationRequest;
use crate::key_delegation::routes::check_routes_permission;
use crate::key_patch_fields::soft_budget::{MAX_BUDGET, SOFT_BUDGET, validate_budget};
use crate::org_admin_keys::check_org_admin_key_generation;
use crate::python_hooks::slots::LoadedHook;
use betterlite_server_base::management_guards::error::ManagementGuardError;

use super::caller::KeyCaller;
use super::effects::KeyManagementEffects;
use super::error::{CaughtFailure, DetailValue};
use super::hooks::enforce_key_generate_hook;

pub const DATABASE_MESSAGE: &str = "DB not connected. This endpoint needs a database; set DATABASE_URL to a PostgreSQL connection string (postgresql://...) to enable it. See https://docs.litellm.ai/docs/proxy/virtual_keys";

// The settings both routes read: B10015's org-admin switch, B771's key generation policy and B1224's custom hook.
pub struct KeyManagementSettings<'settings> {
    pub org_admin: &'settings OrgAdminKeySettings,
    pub key_generation: &'settings KeyGeneration,
    pub hook: Option<&'settings LoadedHook>,
}

// generate_key_fn: every failure is caught and handed to B2400, so the caller only ever sees a ProxyException.
pub async fn generate_key<E>(
    effects: &E,
    data: &mut GenerateKeyRequest,
    caller: &KeyCaller,
    principal: &Principal,
    settings: &KeyManagementSettings<'_>,
    changed_by: Option<&str>,
) -> Result<GenerateKeyResponse, ProxyException>
where
    E: KeyManagementEffects + ?Sized,
{
    match run_normal(effects, data, caller, principal, settings, changed_by).await {
        Ok(response) => Ok(response),
        Err(failure) => {
            tracing::error!(
                "litellm.proxy.proxy_server.generate_key_fn(): Exception occured - {}",
                failure.message()
            );
            Err(effects.handle_exception(failure))
        }
    }
}

async fn run_normal<E>(
    effects: &E,
    data: &mut GenerateKeyRequest,
    caller: &KeyCaller,
    principal: &Principal,
    settings: &KeyManagementSettings<'_>,
    changed_by: Option<&str>,
) -> Result<GenerateKeyResponse, CaughtFailure>
where
    E: KeyManagementEffects + ?Sized,
{
    if !effects.has_database() {
        return Err(database_failure());
    }
    tracing::debug!("entered /key/generate");
    check_org_admin(caller, settings)?;
    validate_normal_budgets(data)?;
    enforce_key_generate_hook(settings.hook, data).await?;
    check_allowed_routes(data, caller)?;
    check_passthrough(data, principal)?;
    assign_owner(data, caller);
    let team = lookup_team_normal(effects, data, caller).await?;
    key_generation_check(
        &caller.team_caller(),
        team.as_ref().map(team_base),
        data,
        KeyManagementRoute::KeyGenerate,
        settings.key_generation,
    )?;
    if let Some(found) = &team {
        effects.team_limits(found, data).await?;
    }
    if let Some(project_id) = present_string(data.base.base.project_id.as_ref()) {
        effects.project_limits(project_id, data).await?;
    }
    effects.generate(data, team.as_ref(), changed_by).await
}

// generate_service_account_key_fn: no local catch, so an HTTPException keeps its FastAPI shape and only B2400's callers map the rest.
pub async fn generate_service_account_key<E>(
    effects: &E,
    teams: Option<&dyn TeamDirectory>,
    data: &mut GenerateKeyRequest,
    caller: &KeyCaller,
    principal: &Principal,
    settings: &KeyManagementSettings<'_>,
    changed_by: Option<&str>,
) -> Result<GenerateKeyResponse, CaughtFailure>
where
    E: KeyManagementEffects + ?Sized,
{
    if !effects.has_database() {
        return Err(database_failure());
    }
    check_org_admin(caller, settings)?;
    check_allowed_routes(data, caller)?;
    check_passthrough(data, principal)?;
    validate_service_account_team(team_id(data), teams).await?;
    stamp_service_account_id(data);
    tracing::debug!("entered /key/generate");
    enforce_key_generate_hook(settings.hook, data).await?;
    let team = lookup_team_service(effects, data, caller).await;
    if let Some(found) = &team {
        effects.team_limits(found, data).await?;
    }
    key_generation_check(
        &caller.team_caller(),
        team.as_ref().map(team_base),
        data,
        KeyManagementRoute::KeyGenerateServiceAccount,
        settings.key_generation,
    )?;
    data.base.base.user_id = Some(None);
    effects.generate(data, team.as_ref(), changed_by).await
}

fn database_failure() -> CaughtFailure {
    CaughtFailure::http(500, DetailValue::Error(DATABASE_MESSAGE.to_owned()))
}

fn check_org_admin(
    caller: &KeyCaller,
    settings: &KeyManagementSettings<'_>,
) -> Result<(), CaughtFailure> {
    match caller.user_role {
        Some(role) => {
            check_org_admin_key_generation(role, settings.org_admin).map_err(CaughtFailure::from)
        }
        None => Ok(()),
    }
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

// _check_allowed_routes_caller_permission with allow_safe_presets=False: only presence plus a nonempty value is guarded.
fn check_allowed_routes(
    data: &GenerateKeyRequest,
    caller: &KeyCaller,
) -> Result<(), DelegationError> {
    let request = KeyDelegationRequest::from(&data.base);
    check_routes_permission(&request.allowed_routes, false, caller.delegation_caller())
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
    if caller.is_proxy_admin() || present_string(data.base.base.user_id.as_ref()).is_some() {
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
    let Some(team_id) = team_id(data) else {
        return Ok(None);
    };
    match effects
        .lookup_team(team_id, caller.parent_otel_span.as_ref())
        .await
    {
        Ok(team) => Ok(Some(team)),
        Err(error) => {
            tracing::debug!("Error getting team object in `/key/generate`: {error}");
            if caller.is_proxy_admin() {
                return Ok(None);
            }
            Err(CaughtFailure::text(
                400,
                format!(
                    "Team not found for team_id={team_id}. Non-admin users cannot create keys for non-existent teams."
                ),
            ))
        }
    }
}

// A service account create never fails on its team read, so a non-admin caller with an unknown team continues with team=None.
async fn lookup_team_service<E>(
    effects: &E,
    data: &GenerateKeyRequest,
    caller: &KeyCaller,
) -> Option<LiteLLMTeamTableCachedObj>
where
    E: KeyManagementEffects + ?Sized,
{
    let team_id = team_id(data)?;
    match effects
        .lookup_team(team_id, caller.parent_otel_span.as_ref())
        .await
    {
        Ok(team) => Some(team),
        Err(error) => {
            tracing::debug!("Error getting team object in `/key/generate`: {error}");
            None
        }
    }
}

// The stamp runs only when metadata or its service_account_id is null, and keeps any non-null id as it was.
fn stamp_service_account_id(data: &mut GenerateKeyRequest) {
    let existing = data
        .base
        .base
        .metadata
        .as_ref()
        .and_then(Option::as_ref)
        .map(|payload| payload.0.clone())
        .unwrap_or_default();
    let stamped = existing
        .get("service_account_id")
        .is_some_and(|value| !matches!(value, JsonData::Null));
    if stamped {
        return;
    }
    let alias = data
        .base
        .base
        .key_alias
        .as_ref()
        .and_then(Option::as_ref)
        .filter(|alias| !alias.is_empty());
    let service_account_id = alias
        .cloned()
        .unwrap_or_else(|| uuid::Uuid::new_v4().to_string());
    let mut metadata = existing;
    metadata.insert(
        "service_account_id".to_owned(),
        JsonData::String(service_account_id),
    );
    data.base.base.metadata = Some(Some(Payload(metadata)));
}

fn team_id(data: &GenerateKeyRequest) -> Option<&str> {
    data.base.base.team_id.as_ref().and_then(Option::as_deref)
}

fn present_string(field: Option<&Option<String>>) -> Option<&str> {
    field.and_then(Option::as_deref)
}

fn team_base(team: &LiteLLMTeamTableCachedObj) -> &TeamBase<String> {
    &team.team.fields.base
}
