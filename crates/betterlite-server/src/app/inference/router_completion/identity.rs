pub(super) mod catalog;

use std::collections::BTreeMap;

use betterlite_config::types::Config;
use betterlite_models::decisions::Json;
use betterlite_models::model_registration::JsonObject;
use betterlite_openai::chat::deployment::ChatDeployment;
use betterlite_router::deployment_identity::stable_id::generated_ids;
use betterlite_router::fallback_attempts::metadata::router_metadata_key;
use betterlite_router::model_catalog_lookup::fields::text;

#[derive(Clone, Copy)]
pub(super) struct StartupRow {
    pub(super) index: usize,
    db_model: bool,
}

// The router stamps the original deployment group even when a wildcard changes the requested model.
pub(super) fn selected_startup<'rows>(
    rows: &'rows [ChatDeployment],
    id: &str,
    request: &JsonObject,
) -> Option<&'rows ChatDeployment> {
    let channel = router_metadata_key(text(request, "original_function"));
    let group = match request.get(channel) {
        Some(Json::Object(metadata)) => text(metadata, "deployment_model_name"),
        None
        | Some(Json::Null | Json::Bool(_) | Json::Number(_) | Json::Text(_) | Json::List(_)) => {
            None
        }
    };
    let mut matching = rows
        .iter()
        .filter(|row| row.model_id == id && group.is_none_or(|name| row.model_group == name));
    let found = matching.next()?;
    // An ambiguous ID must resolve from the selected parameters, never an arbitrary first match.
    matching.next().is_none().then_some(found)
}

// Timeout settings follow file positions, even when the router filters the catalog.
pub(super) fn startup_ids(config: &Config) -> BTreeMap<String, StartupRow> {
    let declarations = &config.sections.deployment_construction.deployments;
    config
        .model_list
        .iter()
        .zip(generated_ids(config).iter())
        .enumerate()
        .filter_map(|(index, (row, generated))| {
            let id = row.model_info.id.as_ref().or(generated.as_ref())?;
            let db_model = declarations
                .get(index)
                .is_some_and(|entry| entry.db_model == Some(true));
            Some((id.clone(), StartupRow { index, db_model }))
        })
        .collect()
}

// A live database row can replace a file row, but a file row can itself declare db_model.
pub(super) fn startup_row<'info>(
    startup: &BTreeMap<String, StartupRow>,
    info: &'info JsonObject,
) -> Option<(&'info str, StartupRow)> {
    let Json::Text(id) = info.get("id")? else {
        return None;
    };
    let row = *startup.get(id)?;
    if matches!(info.get("db_model"), Some(Json::Bool(true))) && !row.db_model {
        return None;
    }
    Some((id, row))
}
