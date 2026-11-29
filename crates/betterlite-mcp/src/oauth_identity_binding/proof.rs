use std::fmt::Write as _;

use sha2::{Digest as _, Sha256};
use subtle::ConstantTimeEq as _;

use super::principal::caller_principal;
use super::{ActiveUserEmail, MCPOAuthIdentityBinding, caller_field_name, mode_name};

mod tests;

// LiteLLM's _binding_proof: the lowercase SHA-256 hex of the json.dumps text, byte for byte.
#[must_use]
pub fn binding_proof(
    binding: &MCPOAuthIdentityBinding,
    user_id: &str,
    server_id: &str,
    principal: &str,
) -> String {
    hex::encode(Sha256::digest(
        proof_payload(binding, user_id, server_id, principal).as_bytes(),
    ))
}

// LiteLLM's json.dumps(("oidc-nonce-v1", server_id, user_id, principal, binding), sort_keys=True).
#[must_use]
pub(crate) fn proof_payload(
    binding: &MCPOAuthIdentityBinding,
    user_id: &str,
    server_id: &str,
    principal: &str,
) -> String {
    let mut payload = String::new();
    payload.push('[');
    push_string(&mut payload, "oidc-nonce-v1");
    payload.push_str(", ");
    push_string(&mut payload, server_id);
    payload.push_str(", ");
    push_string(&mut payload, user_id);
    payload.push_str(", ");
    push_string(&mut payload, principal);
    payload.push_str(", ");
    push_binding(&mut payload, binding);
    payload.push(']');
    payload
}

fn push_binding(payload: &mut String, binding: &MCPOAuthIdentityBinding) {
    payload.push_str("{\"audiences\": [");
    for (index, audience) in binding.audiences.iter().enumerate() {
        if index > 0 {
            payload.push_str(", ");
        }
        push_string(payload, audience);
    }
    payload.push_str("], \"caller_field\": ");
    push_string(payload, caller_field_name(binding.caller_field));
    payload.push_str(", \"issuer\": ");
    push_string(payload, &binding.issuer);
    payload.push_str(", \"jwks_url\": ");
    match &binding.jwks_url {
        Some(url) => push_string(payload, url),
        None => payload.push_str("null"),
    }
    payload.push_str(", \"mode\": ");
    push_string(payload, mode_name(binding.mode));
    payload.push_str(", \"principal_claim\": ");
    push_string(payload, &binding.principal_claim);
    payload.push_str(", \"require_email_verified\": ");
    payload.push_str(if binding.require_email_verified {
        "true"
    } else {
        "false"
    });
    payload.push('}');
}

fn push_string(payload: &mut String, value: &str) {
    payload.push('"');
    for character in value.chars() {
        match character {
            '"' => payload.push_str("\\\""),
            '\\' => payload.push_str("\\\\"),
            '\n' => payload.push_str("\\n"),
            '\r' => payload.push_str("\\r"),
            '\t' => payload.push_str("\\t"),
            '\u{8}' => payload.push_str("\\b"),
            '\u{c}' => payload.push_str("\\f"),
            ' '..='~' => payload.push(character),
            _ => push_escaped(payload, character),
        }
    }
    payload.push('"');
}

fn push_escaped(payload: &mut String, character: char) {
    let code = u32::from(character);
    if code <= 0xffff {
        write!(payload, "\\u{code:04x}").unwrap_or(());
        return;
    }
    let adjusted = code - 0x1_0000;
    let high = 0xd800 + (adjusted >> 10);
    let low = 0xdc00 + (adjusted & 0x3ff);
    write!(payload, "\\u{high:04x}\\u{low:04x}").unwrap_or(());
}

// LiteLLM's current_binding_proof: None without a caller principal, otherwise the proof of the loaded one.
pub async fn current_binding_proof<U>(
    users: &U,
    binding: &MCPOAuthIdentityBinding,
    user_id: &str,
    server_id: &str,
) -> Option<String>
where
    U: ActiveUserEmail,
{
    let principal = caller_principal(users, binding, user_id).await?;
    if principal.is_empty() {
        return None;
    }
    Some(binding_proof(binding, user_id, server_id, &principal))
}

// LiteLLM's credential_binding_matches: the stored proof must be the current one, compared in constant time.
pub async fn credential_binding_matches<U>(
    users: &U,
    binding: &MCPOAuthIdentityBinding,
    user_id: &str,
    server_id: &str,
    stored_proof: Option<&str>,
) -> bool
where
    U: ActiveUserEmail,
{
    let Some(stored) = stored_proof.filter(|stored| !stored.is_empty()) else {
        return false;
    };
    let Some(expected) = current_binding_proof(users, binding, user_id, server_id).await else {
        return false;
    };
    bool::from(stored.as_bytes().ct_eq(expected.as_bytes()))
}
