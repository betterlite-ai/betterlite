use betterlite_models::fetch_policy::integrity::RESERVED_TOP_LEVEL_KEYS;
use indexmap::IndexMap;
use serde_json::value::RawValue;
pub(crate) fn count_entries(entries: &IndexMap<String, Box<RawValue>>) -> usize {
    entries
        .keys()
        .filter(|key| !RESERVED_TOP_LEVEL_KEYS.contains(&key.as_str()))
        .count()
}
