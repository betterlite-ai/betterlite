use betterlite_auth::resolved_key::auth::UserAPIKeyAuth;
use betterlite_auth::user_roles::UserRole;
use serde::Deserialize;

use crate::member_identity::error::MemberIdentityError;

// The caller fields the member checks read: LiteLLM's user_api_key_dict.user_id and user_role.
#[derive(Clone, Debug, Default, Deserialize)]
pub(crate) struct CallerFields {
    #[serde(default)]
    pub(crate) user_id: Option<String>,
    #[serde(default)]
    pub(crate) user_role: Option<UserRole>,
}

pub(crate) fn caller_fields(auth: &UserAPIKeyAuth) -> Result<CallerFields, MemberIdentityError> {
    serde_json::to_value(auth)
        .and_then(serde_json::from_value)
        .map_err(MemberIdentityError::Caller)
}
