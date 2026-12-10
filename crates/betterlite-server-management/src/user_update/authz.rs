use betterlite_auth::user_roles::UserRole;
use betterlite_db::identity_rows::user::LiteLLMUserTable;

use crate::key_create_caller::CreateCaller;
use crate::key_delegation::caller::Caller;
use crate::key_delegation::permissions::check_permissions_access;
use crate::key_delegation::request::Sent;
use crate::key_patch_fields::Row;
use crate::proxy_request_contracts::user::UpdateUserRequest;
use crate::user_update::error::UserUpdateError;
use crate::user_update::params::sent_field;

// The self-write fields no non-admin may touch, in the order the source checks them.
pub const PROTECTED_SELF_FIELDS: [&str; 5] = [
    "max_budget",
    "model_max_budget",
    "soft_budget",
    "spend",
    "object_permission",
];

// _check_permissions_caller_permission: sending `permissions` at all needs PROXY_ADMIN.
pub fn check_caller_permissions(
    request: &UpdateUserRequest,
    caller: &CreateCaller,
) -> Result<(), UserUpdateError> {
    let permissions = Sent {
        supplied: request.fields.base.permissions.is_some(),
        value: request.fields.base.permissions.clone().flatten(),
    };
    let delegation = Caller {
        role: caller.user_role,
        is_session_token: caller.is_session_token,
        is_ui_session_team_key: false,
    };
    check_permissions_access(&permissions, delegation)
        .map_err(|error| UserUpdateError::http_error(403, &error.to_string()))
}

// _check_user_update_authz: role changes, other-user edits and silent creation are proxy-admin only.
pub fn check_target_authz(
    request: &UpdateUserRequest,
    caller: &CreateCaller,
    existing: Option<&LiteLLMUserTable>,
) -> Result<(), UserUpdateError> {
    if request.fields.user_role.is_some() && !caller.is_proxy_admin() {
        return Err(UserUpdateError::http(
            403,
            "Only proxy admins can modify user roles.",
        ));
    }
    let Some(existing) = existing else {
        if !caller.is_proxy_admin() {
            return Err(UserUpdateError::http_error(
                404,
                "User not found. Only PROXY_ADMIN can create users via /user/update; use /user/new instead.",
            ));
        }
        return Ok(());
    };
    if can_user_call_user_update(caller, &existing.user_id) {
        return Ok(());
    }
    Err(UserUpdateError::http_error(
        403,
        "User does not have permission to update this user. Only PROXY_ADMIN can update other users.",
    ))
}

// can_user_call_user_update: the exact proxy admin role or the exact self id.
#[must_use]
pub fn can_user_call_user_update(caller: &CreateCaller, user_id: &str) -> bool {
    caller.is_proxy_admin() || caller.user_id.as_deref() == Some(user_id)
}

// The GHSA-wvg4-6222-3q4r guard: a non-admin self-write may not name any protected field, even as a no-op.
pub fn check_self_protected_fields(
    request: &UpdateUserRequest,
    caller: &CreateCaller,
    existing: Option<&LiteLLMUserTable>,
    values: &Row,
) -> Result<(), UserUpdateError> {
    let target = request
        .user_id
        .as_deref()
        .filter(|user_id| !user_id.is_empty())
        .or_else(|| existing.map(|user| user.user_id.as_str()));
    let is_self = target.is_some() && caller.user_id.as_deref() == target;
    if !is_self || caller.user_role == Some(UserRole::ProxyAdmin) {
        return Ok(());
    }
    // object_permission: {} is dropped from the patch, so presence in the request is what refuses the clear
    for field in PROTECTED_SELF_FIELDS {
        if values.contains_key(field) || sent_field(request, field) {
            return Err(UserUpdateError::http_error(
                403,
                &format!(
                    "Non-admin users cannot modify '{field}' on their own record. Contact your proxy admin."
                ),
            ));
        }
    }
    Ok(())
}
