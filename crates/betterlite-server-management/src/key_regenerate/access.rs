use std::collections::BTreeMap;

use betterlite_auth::auth_identity::records::Principal;
use betterlite_auth::auth_team_lookup::lookup::{TeamLookup, TeamRequest, TeamSource};
use betterlite_auth::auth_team_lookup::team::get_team_object;
use betterlite_auth::management_routes::key_routes::KeyManagementRoute;
use betterlite_db::budget_permission_rows::JsonData;
use betterlite_db::identity_rows::key::LiteLLMVerificationToken;
use betterlite_server_base::key_fields::decode::to_object;
use betterlite_server_base::key_fields::regenerate::RegenerateKeyRequest;
use betterlite_server_base::management_admins::scope::{AdminCaller, is_team_admin};
use betterlite_server_base::management_guards::caller::{
    check_guardrail_opt_out, check_passthrough_routes,
};
use betterlite_server_base::team_access::key_team::can_execute_key_route;

use crate::key_create_caller::CreateCaller;
use crate::key_delegation::permissions::check_permissions_access;
use crate::key_delegation::request::{KeyDelegationRequest, Sent};
use crate::key_delegation::routes::check_routes_permission;
use crate::key_delete::caller::DeleteCaller;
use crate::key_management::error::CaughtFailure;
use crate::key_policy_fields::key_type::handle_key_type;

use super::error::{NOT_AUTHORIZED, http_error, team_access_failure, team_failure};

// the route's parameter, passthrough and permission checks in order, then the key_type preset recheck
pub(super) fn route_guards(
    data: &RegenerateKeyRequest,
    caller: &CreateCaller,
    principal: &Principal,
) -> Result<(), CaughtFailure> {
    let delegation = KeyDelegationRequest::from(&data.base);
    let delegation_caller = caller.delegation_caller(caller.is_ui_session_token());
    check_routes_permission(&delegation.allowed_routes, false, delegation_caller)
        .map_err(CaughtFailure::from)?;
    passthrough_guard(data, principal)?;
    check_permissions_access(&delegation.permissions, delegation_caller)
        .map_err(CaughtFailure::from)?;
    preset_routes_guard(data, caller)
}

fn passthrough_guard(
    data: &RegenerateKeyRequest,
    principal: &Principal,
) -> Result<(), CaughtFailure> {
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
    .map_err(CaughtFailure::from)
}

fn preset_routes_guard(
    data: &RegenerateKeyRequest,
    caller: &CreateCaller,
) -> Result<(), CaughtFailure> {
    // handle_key_type is a side-effect-free preset lookup here; the derived routes stay out of the body
    let preset = handle_key_type(data.generate.key_type.flatten(), BTreeMap::new());
    let preset_routes = match preset.get("allowed_routes") {
        Some(JsonData::Array(route_list)) => Some(route_list.clone()),
        Some(route) => Some(vec![route.clone()]),
        None => None,
    };
    check_routes_permission(
        &Sent {
            supplied: false,
            value: preset_routes,
        },
        true,
        caller.delegation_caller(caller.is_ui_session_token()),
    )
    .map_err(CaughtFailure::from)
}

// _check_regenerate_guardrail_opt_out: no body is a no-op, and the stored metadata may carry the exemption
pub(super) fn guardrail_opt_out(
    data: Option<&RegenerateKeyRequest>,
    principal: &Principal,
    row: &LiteLLMVerificationToken,
) -> Result<(), CaughtFailure> {
    let Some(body) = data else {
        return Ok(());
    };
    let metadata = body
        .base
        .base
        .metadata
        .as_ref()
        .and_then(Option::as_ref)
        .map(|payload| JsonData::Object(payload.0.clone()));
    let existing = JsonData::Object(row.metadata.0.clone());
    check_guardrail_opt_out(
        principal,
        body.base.key_fields.disable_global_guardrails.flatten(),
        metadata.as_ref(),
        Some(&existing),
        "key",
    )
    .map_err(CaughtFailure::from)
}

// B800's KEY_REGENERATE team-member permission, then can_modify_verification_token's ownership check.
pub(super) async fn authorize(
    row: &LiteLLMVerificationToken,
    caller: &CreateCaller,
    teams: &TeamLookup,
) -> Result<(), CaughtFailure> {
    let team_caller = caller.team_caller();
    can_execute_key_route(
        &team_caller,
        KeyManagementRoute::KeyRegenerate,
        row.team_id.as_deref(),
        teams,
    )
    .await
    .map_err(|error| team_access_failure(&error))?;
    if can_modify(row, caller, teams).await? {
        return Ok(());
    }
    Err(http_error(403, NOT_AUTHORIZED.to_owned()))
}

async fn can_modify(
    row: &LiteLLMVerificationToken,
    caller: &CreateCaller,
    teams: &TeamLookup,
) -> Result<bool, CaughtFailure> {
    if caller.is_proxy_admin() || is_internal_job(caller) {
        return Ok(true);
    }
    if let Some(team_id) = row.team_id.as_deref() {
        let request = TeamRequest {
            team_id,
            source: TeamSource::Writer,
            team_id_upsert: false,
        };
        let team = get_team_object(teams, request)
            .await
            .map_err(|error| team_failure(&error))?;
        let admin = AdminCaller {
            user_id: caller.user_id.as_deref(),
            proxy_admin: false,
        };
        if is_team_admin(&admin, &team.team) {
            return Ok(true);
        }
    }
    Ok(owner_matches(row, caller))
}

fn owner_matches(row: &LiteLLMVerificationToken, caller: &CreateCaller) -> bool {
    match (row.user_id.as_deref(), caller.user_id.as_deref()) {
        (Some(owner), Some(user)) => owner == user,
        (Some(_), None) | (None, _) => false,
    }
}

fn is_internal_job(caller: &CreateCaller) -> bool {
    DeleteCaller {
        user_id: None,
        user_role: None,
        token: None,
        api_key: caller.api_key.clone(),
        metadata: None,
        team_metadata: None,
    }
    .is_internal_job()
}

// _object_permission_to_dict: exclude_unset, so only the fields the caller sent
pub(super) fn object_permission(
    data: &RegenerateKeyRequest,
) -> Result<Option<JsonData>, CaughtFailure> {
    let Some(permission) = data
        .base
        .base
        .object_permission
        .as_ref()
        .and_then(Option::as_ref)
    else {
        return Ok(None);
    };
    let fields = to_object(permission).map_err(CaughtFailure::from)?;
    Ok(Some(JsonData::Object(fields)))
}
