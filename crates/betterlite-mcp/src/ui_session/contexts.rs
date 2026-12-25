use betterlite_auth::admitted_key::key_identity;
use betterlite_auth::resolved_key::auth::UserAPIKeyAuth;
use betterlite_auth::ui_session_identity::is_ui_session_credential;
mod tests;

#[must_use]
pub fn is_keyless_mcp_subject(auth: &UserAPIKeyAuth) -> bool {
    if is_ui_session_credential(auth) {
        return true;
    }
    key_identity(auth).mcp_admitted_user_subject
}
