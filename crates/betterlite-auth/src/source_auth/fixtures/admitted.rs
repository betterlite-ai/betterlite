use crate::resolved_key::auth::{AuthError, AuthInput, UserAPIKeyAuth};
use betterlite_db::budget_permission_rows::JsonData;
use std::collections::BTreeMap;

// Only test and oracle targets enable this feature; it constructs a subject instead of mutating a live credential.
pub fn admitted_subject(
    fields: BTreeMap<String, JsonData>,
    toolset: Option<String>,
    fresh: bool,
) -> Result<UserAPIKeyAuth, AuthError> {
    let mut subject = UserAPIKeyAuth::construct(AuthInput::Dict(fields))?;
    subject.extra.mcp_toolset_id = toolset;
    subject.extra.requires_fresh_policy = fresh;
    subject.extra.mcp_access.mcp_admitted_user_subject = true;
    Ok(subject)
}
