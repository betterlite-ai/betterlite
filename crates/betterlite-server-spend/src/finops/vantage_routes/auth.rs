use betterlite_auth::auth_identity::roles::Role;
use betterlite_server_base::auth_context::AuthContext;
use betterlite_server_base::management_guards::caller::caller_has_admin_view;

use super::error::VantageRoutesError;

// LiteLLM's _user_has_admin_view: Proxy Admin and Admin Viewer both read.
pub(super) fn require_admin_view(context: &AuthContext) -> Result<(), VantageRoutesError> {
    if caller_has_admin_view(&context.principal) {
        return Ok(());
    }
    Err(VantageRoutesError::Forbidden)
}

// The write routes compare user_role with PROXY_ADMIN alone.
pub(super) fn require_proxy_admin(context: &AuthContext) -> Result<(), VantageRoutesError> {
    if context.principal.roles.contains(&Role::PlatformAdmin) {
        return Ok(());
    }
    Err(VantageRoutesError::Forbidden)
}
