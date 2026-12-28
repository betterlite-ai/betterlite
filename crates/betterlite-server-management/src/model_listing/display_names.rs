mod tests;

use std::collections::BTreeMap;

use betterlite_models::decisions::Json;
use betterlite_models::model_registration::JsonObject;

#[must_use]
pub fn configured_display_names(
    entries: &[(String, String)],
    first_deployment_model_info: &BTreeMap<String, JsonObject>,
) -> BTreeMap<String, String> {
    entries
        .iter()
        .filter_map(|(response_id, lookup_id)| {
            let info = first_deployment_model_info.get(lookup_id)?;
            let Some(Json::Text(name)) = info.get("display_name") else {
                return None;
            };
            (!name.trim().is_empty()).then_some((response_id.clone(), name.clone()))
        })
        .collect()
}
