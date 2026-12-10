use betterlite_db::budget_permission_rows::JsonData;
use betterlite_db::identity_rows::Payload;

use self::error::ScimKeyBlockError;
use self::ports::{ScimKeyEviction, ScimKeyRows};

pub mod error;
pub mod ports;
pub mod postgres;

mod tests;

pub const SCIM_BLOCKED_METADATA_KEY: &str = "scim_blocked";

// _key_was_scim_blocked: only the JSON boolean true carries the marker, never a truthy string or number.
#[must_use]
pub fn key_was_scim_blocked(metadata: Option<&Payload>) -> bool {
    metadata.is_some_and(|payload| {
        payload.0.get(SCIM_BLOCKED_METADATA_KEY) == Some(&JsonData::Bool(true))
    })
}

// _set_user_keys_blocked: every candidate row is updated before any key is evicted, so a failed update leaves the rows before it changed and still cached.
pub async fn set_user_keys_blocked(
    rows: &dyn ScimKeyRows,
    eviction: &dyn ScimKeyEviction,
    user_id: &str,
    blocked: bool,
) -> Result<usize, ScimKeyBlockError> {
    let candidates = rows
        .candidate_keys(user_id, blocked)
        .await
        .map_err(ScimKeyBlockError::Read)?;
    let mut affected = Vec::with_capacity(candidates.len());
    for key in candidates {
        if !blocked && !key_was_scim_blocked(Some(&key.metadata)) {
            continue;
        }
        let token = key.token.ok_or(ScimKeyBlockError::MissingToken)?;
        affected.push((token, key.metadata));
    }
    if affected.is_empty() {
        return Ok(0);
    }
    for (token, metadata) in &mut affected {
        if blocked {
            metadata.0.insert(
                String::from(SCIM_BLOCKED_METADATA_KEY),
                JsonData::Bool(true),
            );
        } else {
            metadata.0.remove(SCIM_BLOCKED_METADATA_KEY);
        }
        rows.write_block(token, blocked, metadata)
            .await
            .map_err(ScimKeyBlockError::Write)?;
    }
    for (token, _metadata) in &affected {
        eviction.evict_key_object(token).await;
    }
    tracing::info!(
        "SCIM: {} {} virtual key(s) for user_id={}",
        if blocked { "blocked" } else { "unblocked" },
        affected.len(),
        user_id
    );
    Ok(affected.len())
}
