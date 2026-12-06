pub mod definitions;
pub mod labels;
pub mod preview;
pub mod request;

mod tests;

use betterlite_db::budget_permission_rows::JsonData;
use betterlite_logging::private_json::safe_json::safe_json_loads;
use betterlite_server_base::key_fields::decode::TypedValue;
use betterlite_server_base::key_fields::error::DecodeError;

// The outside-byte boundary for the tier_labels query JSON: B002's loader bounds the bytes at 1 MiB and the
// JSON at 64 levels before any typed policy runs.
pub fn decode_prompt_preview(bytes: &[u8]) -> Result<TypedValue, DecodeError> {
    let loaded = safe_json_loads(bytes)?;
    let json = serde_json::from_value::<JsonData>(loaded).map_err(DecodeError::Document)?;
    Ok(TypedValue { json })
}
