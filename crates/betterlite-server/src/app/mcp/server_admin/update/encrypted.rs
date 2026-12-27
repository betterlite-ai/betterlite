mod tests;

use base64::encoded_len;
use betterlite_db::mcp_server_encoding::env_vars::is_global_env_var_scope;
use betterlite_mcp::server_payload::request::UpdateMCPServerRequest;
use betterlite_secrets::secret_codec::{Algorithm, MAX_ENCODED_BYTES};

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
    let exceeds_limit = |size: usize, wrapper: usize| {
        encoded_len(size.saturating_add(overhead), true)
            .is_none_or(|length| length.saturating_add(wrapper) > MAX_ENCODED_BYTES)
    };
    for (field, map) in [
        ("static_headers", payload.static_headers.as_ref()),
        ("env", Some(&payload.env)),
    ] {
        let Some(values) = map else {
            continue;
        };
        let bytes = serde_json::to_vec(values).map_err(UpdateError::Encoding)?;
        // The column stores a JSON string and decode_secret_map reads its quoted JSON representation.
        if exceeds_limit(bytes.len(), prefix.saturating_add(6)) {
            return Ok(Some(field));
        }
    }
    for entry in payload.env_vars.iter().flatten() {
        if is_global_env_var_scope(entry.scope.flatten())
            && let Some(Some(text)) = &entry.value
            && exceeds_limit(text.len(), 0)
        {
            return Ok(Some("env_vars"));
        }
    }
    Ok(None)
}
