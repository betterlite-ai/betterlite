use betterlite_auth::auth_identity::records::Principal;
use betterlite_auth::auth_identity::roles::Role;
use betterlite_auth::vector_index_admin::auth_is_proxy_admin;
use betterlite_server_base::management_guards::caller::caller_has_admin_view;

use super::error::AccessGroupReadError;

// LiteLLM's _require_proxy_admin: only the key's proxy_admin role writes access groups
pub fn require_proxy_admin(principal: &Principal) -> Result<(), AccessGroupReadError> {
    let allowed = principal
        .source_key
        .0
        .as_ref()
        .is_some_and(auth_is_proxy_admin)
        || principal.roles.contains(&Role::PlatformAdmin);
    if allowed {
        return Ok(());
    }
    Err(AccessGroupReadError::NotAllowed)
}

// LiteLLM's _require_admin_view via B2314's user_api_key_has_admin_view
pub fn require_admin_view(principal: &Principal) -> Result<(), AccessGroupReadError> {
    if caller_has_admin_view(principal) {
        return Ok(());
    }
    Err(AccessGroupReadError::NotAllowed)
}
