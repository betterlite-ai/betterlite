use axum::extract::Extension;
use betterlite_auth::auth_identity::records::Principal;
use betterlite_server_base::auth_context::AuthContext;
use betterlite_server_base::caller_identity::{PROXY_ADMIN_ROLE, caller_identity};
use betterlite_server_base::management_guards::caller::caller_has_admin_view;

use super::error::CloudZeroRoutesError;

pub(crate) fn caller_principal(
    caller: Option<Extension<AuthContext>>,
) -> Result<Principal, CloudZeroRoutesError> {
    caller
        .map(|extension| extension.0.principal)
        .ok_or(CloudZeroRoutesError::Unauthenticated)
}

// user_api_key_dict.user_role != LitellmUserRoles.PROXY_ADMIN
pub(crate) fn require_proxy_admin(principal: &Principal) -> Result<(), CloudZeroRoutesError> {
    let role = caller_identity(principal)
        .ok()
        .and_then(|identity| identity.user_role);
    if role.as_deref() == Some(PROXY_ADMIN_ROLE) {
        return Ok(());
    }
    Err(CloudZeroRoutesError::Forbidden)
}

// _user_has_admin_view: Proxy Admin and Admin Viewer read the settings.
pub(crate) fn require_admin_view(principal: &Principal) -> Result<(), CloudZeroRoutesError> {
    if caller_has_admin_view(principal) {
        return Ok(());
    }
    Err(CloudZeroRoutesError::Forbidden)
}
