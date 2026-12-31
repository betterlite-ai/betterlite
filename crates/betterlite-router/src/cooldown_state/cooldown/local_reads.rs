use std::sync::PoisonError;

use crate::cooldown_state::record::{CooldownRecord, KEY_PREFIX, KEY_SUFFIX};
use crate::routing_read_batch::local::LocalEntry;
use crate::routing_value_store::{RouteKey, StoreError};

use super::CooldownCache;

// the memory tier's live entry per model and key, pruning the missing and expired ones as a read does
pub(super) fn entries(
    cache: &CooldownCache,
    model_ids: &[String],
) -> Result<Vec<Option<LocalEntry<CooldownRecord>>>, StoreError> {
    let now = (cache.clock)();
    let tier = &cache.tier;
    let mut state = tier.state.lock().unwrap_or_else(PoisonError::into_inner);
    let mut entries = Vec::with_capacity(model_ids.len());
    for model_id in model_ids {
        let key = RouteKey::parse(&format!("{KEY_PREFIX}{model_id}{KEY_SUFFIX}"))?;
        let kept = state
            .entries
            .get(&key)
            .filter(|entry| now <= entry.expires_at)
            .map(|entry| LocalEntry {
                value: entry.value.clone(),
                expires_at: entry.expires_at,
            });
        if kept.is_none() {
            state.entries.remove(&key);
        }
        entries.push(kept);
    }
    drop(state);
    Ok(entries)
}
