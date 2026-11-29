use betterlite_db::mcp_stored_contracts::JsonValue;
use caseless::default_case_fold_str;

use super::{ActiveUserEmail, JsonFields, MCPOAuthIdentityBinding, Rejection};
use crate::server_record::binding::CallerField;

mod tests;

// LiteLLM's _load_caller_principal: the user id itself for user_id, else the active user's email.
pub async fn caller_principal<U>(
    users: &U,
    binding: &MCPOAuthIdentityBinding,
    user_id: &str,
) -> Option<String>
where
    U: ActiveUserEmail,
{
    match binding.caller_field {
        CallerField::UserId => Some(user_id.to_owned()),
        CallerField::UserEmail => users.active_user_email(user_id).await,
    }
}

// LiteLLM's _principals_match: case-folded and trimmed for emails and user_email callers, exact otherwise.
#[must_use]
pub fn principals_match(upstream: &str, caller: &str, binding: &MCPOAuthIdentityBinding) -> bool {
    if binding.principal_claim == "email" || binding.caller_field == CallerField::UserEmail {
        return default_case_fold_str(upstream.trim()) == default_case_fold_str(caller.trim());
    }
    upstream == caller
}

// LiteLLM's _upstream_principal: a non-empty string claim, and a JSON true email_verified for an email claim.
#[must_use]
pub fn upstream_principal(
    claims: &JsonFields,
    binding: &MCPOAuthIdentityBinding,
) -> Result<String, Rejection> {
    let Some(JsonValue::String(principal)) = claims.get(&binding.principal_claim) else {
        return Err(unusable_claim(binding));
    };
    if principal.is_empty() {
        return Err(unusable_claim(binding));
    }
    if binding.principal_claim == "email"
        && binding.require_email_verified
        && !matches!(claims.get("email_verified"), Some(JsonValue::Bool(true)))
    {
        return Err(Rejection::binding_failed(
            "id_token email is not verified (email_verified is not true)".to_owned(),
        ));
    }
    Ok(principal.clone())
}

fn unusable_claim(binding: &MCPOAuthIdentityBinding) -> Rejection {
    Rejection::binding_failed(format!(
        "id_token has no usable '{}' claim",
        binding.principal_claim
    ))
}
