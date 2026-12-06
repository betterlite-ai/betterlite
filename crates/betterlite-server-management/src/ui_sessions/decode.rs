use betterlite_logging::private_json::safe_json::safe_json_loads;

use super::error::UiSessionError;
use crate::proxy_request_contracts::user::ChangePasswordRequest;

// The owned outside-byte boundary: B003's loader bounds the bytes at 1 MiB and the JSON at depth 64,
// the repository fallback this route keeps. Duplicate keys collapse the way Python's json takes the last.
pub fn decode_password_change_request(
    bytes: &[u8],
) -> Result<ChangePasswordRequest, UiSessionError> {
    let value = safe_json_loads(bytes).map_err(UiSessionError::Body)?;
    ChangePasswordRequest::from_value(&value).map_err(UiSessionError::Fields)
}
