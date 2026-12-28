pub(super) mod catalog;

use std::collections::BTreeMap;

use betterlite_config::types::Config;
use betterlite_router::deployment_identity::stable_id::generated_ids;

// Explicit IDs take precedence over generated IDs, even when the generated row comes first.
pub(crate) fn startup_ids(config: &Config) -> BTreeMap<String, usize> {
    let generated = generated_ids(config);
    let mut ids = BTreeMap::new();
    for (index, row) in config.model_list.iter().enumerate() {
        if let Some(id) = &row.model_info.id {
            ids.insert(id.clone(), index);
            continue;
        }
        if let Some(Some(id)) = generated.get(index) {
            ids.entry(id.clone()).or_insert(index);
        }
    }
    ids
}
