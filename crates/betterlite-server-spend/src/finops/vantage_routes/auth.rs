use betterlite_auth::auth_identity::roles::Role;
use betterlite_server_base::auth_context::AuthContext;

use super::error::VantageRoutesError;

// LiteLLM's _user_has_admin_view: Proxy Admin and Admin Viewer both read.
const ADMIN_VIEW_ROLES: &[Role] = &[Role::PlatformAdmin, Role::PlatformViewer];
// The write routes compare user_role with PROXY_ADMIN alone.
const PROXY_ADMIN_ROLES: &[Role] = &[Role::PlatformAdmin];

pub(super) fn require_admin_view(context: &AuthContext) -> Result<(), VantageRoutesError> {
    allow(context, ADMIN_VIEW_ROLES)
}

pub(super) fn require_proxy_admin(context: &AuthContext) -> Result<(), VantageRoutesError> {
    allow(context, PROXY_ADMIN_ROLES)
}

fn allow(context: &AuthContext, roles: &[Role]) -> Result<(), VantageRoutesError> {
    let allowed = roles
        .iter()
        .any(|role| context.principal.roles.contains(role));
    if allowed {
        Ok(())
    } else {
        Err(VantageRoutesError::Forbidden)
    }
}
