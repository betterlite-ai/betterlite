pub(super) mod catalog;

use std::collections::BTreeMap;

use betterlite_config::types::Config;
use betterlite_router::deployment_identity::stable_id::generated_ids;

// Timeout settings follow file positions, even when the router filters the catalog.
pub(super) fn startup_ids(config: &Config) -> BTreeMap<String, usize> {
    config
        .model_list
        .iter()
        .zip(generated_ids(config))
        .enumerate()
        .filter_map(|(index, (row, generated))| {
            let id = row.model_info.id.as_ref().or(generated.as_ref())?;
            Some((id.clone(), index))
        })
        .collect()
}
