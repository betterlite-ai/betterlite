use std::collections::BTreeMap;
use std::io::{self, Write};

use betterlite_db::mcp_stored_contracts::JsonValue;
use serde::Serialize as _;
use serde_json::Serializer;
use serde_json::ser::Formatter;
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
    let payload = (
        "oidc-nonce-v1",
        server_id,
        user_id,
        principal,
        binding_fields(binding),
    );
    let mut bytes = Vec::new();
    let mut serializer = Serializer::with_formatter(&mut bytes, ProofFormatter);
    // the payload is strings, a bool and a map of them, which serialize without failing
    drop(payload.serialize(&mut serializer));
    bytes.into_iter().map(char::from).collect()
}

// LiteLLM's binding.model_dump(mode="json"): all seven binding fields, with jwks_url null when it is not set.
fn binding_fields(binding: &MCPOAuthIdentityBinding) -> BTreeMap<&'static str, JsonValue> {
    let audiences = binding
        .audiences
        .iter()
        .cloned()
        .map(JsonValue::String)
        .collect::<Vec<_>>();
    let jwks_url = binding
        .jwks_url
        .as_ref()
        .map_or(JsonValue::Null, |url| JsonValue::String(url.clone()));
    BTreeMap::from([
        ("audiences", JsonValue::Array(audiences)),
        (
            "caller_field",
            JsonValue::String(caller_field_name(binding.caller_field).to_owned()),
        ),
        ("issuer", JsonValue::String(binding.issuer.clone())),
        ("jwks_url", jwks_url),
        (
            "mode",
            JsonValue::String(mode_name(binding.mode).to_owned()),
        ),
        (
            "principal_claim",
            JsonValue::String(binding.principal_claim.clone()),
        ),
        (
            "require_email_verified",
            JsonValue::Bool(binding.require_email_verified),
        ),
    ])
}

// LiteLLM hashes json.dumps output: ", " and ": " separators and every character outside printable ASCII escaped
struct ProofFormatter;

impl Formatter for ProofFormatter {
    fn begin_array_value<W>(&mut self, writer: &mut W, first: bool) -> io::Result<()>
    where
        W: ?Sized + Write,
    {
        if first {
            Ok(())
        } else {
            writer.write_all(b", ")
        }
    }

    fn begin_object_key<W>(&mut self, writer: &mut W, first: bool) -> io::Result<()>
    where
        W: ?Sized + Write,
    {
        self.begin_array_value(writer, first)
    }

    fn begin_object_value<W>(&mut self, writer: &mut W) -> io::Result<()>
    where
        W: ?Sized + Write,
    {
        writer.write_all(b": ")
    }

    fn write_string_fragment<W>(&mut self, writer: &mut W, fragment: &str) -> io::Result<()>
    where
        W: ?Sized + Write,
    {
        let mut units = [0_u16; 2];
        for character in fragment.chars() {
            match character {
                ' '..='~' => write!(writer, "{character}")?,
                _ => character
                    .encode_utf16(&mut units)
                    .iter()
                    .try_for_each(|unit| write!(writer, "\\u{unit:04x}"))?,
            }
        }
        Ok(())
    }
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
