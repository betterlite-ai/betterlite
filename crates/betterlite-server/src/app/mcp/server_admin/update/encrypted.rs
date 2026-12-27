mod tests;

use base64::encoded_len;
use betterlite_db::mcp_server_encoding::env_vars::is_global_env_var_scope;
use betterlite_db::mcp_stored_contracts::{MAX_STORED_BYTES, MCPCredentials};
use betterlite_mcp::server_payload::request::UpdateMCPServerRequest;
use betterlite_secrets::secret_codec::{Algorithm, MAX_ENCODED_BYTES};
use secrecy::{ExposeSecret as _, SecretString};

use super::UpdateError;

pub(super) fn oversized(
    payload: &UpdateMCPServerRequest,
    algorithm: Algorithm,
) -> Result<Option<&'static str>, UpdateError> {
    // The base64 decoder sees the nonce and authentication tag, after removing any version prefix.
    let (overhead, prefix) = match algorithm {
        Algorithm::XSalsa20Poly1305 => (40_usize, 0_usize),
        Algorithm::Aes256Gcm => (28_usize, "v2:gcm:".len()),
    };
    let encoded =
        |size: usize| encoded_len(size.saturating_add(overhead), true).unwrap_or(usize::MAX);
    let ciphertext = |size| encoded(size).saturating_add(prefix);
    if let Some(credentials) = &payload.credentials
        && credential_bytes(credentials, ciphertext)? > MAX_STORED_BYTES
    {
        return Ok(Some("credentials"));
    }
    for (field, map) in [
        ("static_headers", payload.static_headers.as_ref()),
        ("env", Some(&payload.env)),
    ] {
        let Some(values) = map else {
            continue;
        };
        let bytes = serde_json::to_vec(values).map_err(UpdateError::Encoding)?;
        // The column stores a JSON string and decode_secret_map reads its quoted JSON representation.
        if ciphertext(bytes.len()).saturating_add(6) > MAX_ENCODED_BYTES {
            return Ok(Some(field));
        }
    }
    for entry in payload.env_vars.iter().flatten() {
        if is_global_env_var_scope(entry.scope.flatten())
            && let Some(Some(text)) = &entry.value
            && encoded(text.len()) > MAX_ENCODED_BYTES
        {
            return Ok(Some("env_vars"));
        }
    }
    Ok(None)
}

fn credential_bytes<F>(credentials: &MCPCredentials, encrypted: F) -> Result<usize, UpdateError>
where
    F: Fn(usize) -> usize,
{
    let mut blob = credentials.clone();
    // The encoder moves these values to their own columns before merging credentials.
    blob.token_exchange_endpoint = None;
    blob.audience = None;
    blob.subject_token_type = None;
    blob.token_exchange_profile = None;
    let mut bytes = 0_usize;
    if let Some(Some(id)) = &mut blob.client_id {
        bytes = encrypted(id.len());
        id.clear();
    }
    let secrets = [
        &mut blob.auth_value,
        &mut blob.client_secret,
        &mut blob.client_private_key,
        &mut blob.aws_access_key_id,
        &mut blob.aws_secret_access_key,
        &mut blob.aws_session_token,
    ];
    for secret in secrets.into_iter().flatten().flatten() {
        bytes = bytes.saturating_add(encrypted(secret.0.expose_secret().len()));
        secret.0 = SecretString::default();
    }
    // Empty strings retain the JSON quotes without counting escapes from the plaintext.
    let wrapper = serde_json::to_vec(&blob).map_err(UpdateError::Encoding)?;
    Ok(bytes.saturating_add(wrapper.len()))
}
