use betterlite_auth::resolved_key::auth::UserAPIKeyAuth;
use betterlite_error::proxy_enums::special_proxy_strings::LITELLM_PROXY_ADMIN_NAME;

use betterlite_server_base::audit_events::identity::get_audit_log_changed_by;
use betterlite_server_management::key_create_caller::CreateCaller;

use super::error::RouteError;

// LiteLLM's touched_by for POST and PUT /toolset: the changed-by header when the key allows it, else the user_id, else the admin name
pub(crate) fn touched_by(
    litellm_changed_by: Option<&str>,
    auth: &UserAPIKeyAuth,
) -> Result<String, RouteError> {
    let caller = CreateCaller::from_auth(auth).map_err(RouteError::Caller)?;
    let changed_by = get_audit_log_changed_by(
        litellm_changed_by,
        &caller.identity(),
        Some(LITELLM_PROXY_ADMIN_NAME),
    );
    Ok(changed_by.unwrap_or_else(|| LITELLM_PROXY_ADMIN_NAME.to_owned()))
}
