use std::collections::BTreeMap;

use betterlite_config::sections::deployment_construction::RouterConstruction;
use betterlite_config::types::Config;
use betterlite_models::decisions::Json;
use betterlite_reporting::safe_proxy_config::ConfigValue;
use betterlite_router::catalog_updates::catalog::DeploymentCatalog;
use betterlite_router::deployment_identity::stable_id::generate_model_id;
use betterlite_router_ports::proxy_router::parts::RouterParts;
use betterlite_secret_managers::secret_lookup::text_to_bool;

// The executor needs a key before the process router is installed. Its environment already contains YAML exports.
pub(crate) fn file_id(
    config: &Config,
    index: usize,
    env: &BTreeMap<String, String>,
) -> Option<String> {
    let ConfigValue::List(entries) = config.document.values.get("model_list")? else {
        return None;
    };
    let ConfigValue::Object(entry) = entries.get(index)? else {
        return None;
    };
    let Json::Object(params) = resolved(entry.get("litellm_params")?, env, true) else {
        return None;
    };
    Some(generate_model_id(
        &config.model_list.get(index)?.model_name,
        &params,
    ))
}

fn resolved(value: &ConfigValue, env: &BTreeMap<String, String>, mapping: bool) -> Json {
    match value {
        ConfigValue::Null => Json::Null,
        ConfigValue::Bool(flag) => Json::Bool(*flag),
        ConfigValue::Number(number) => Json::Number(number.clone()),
        ConfigValue::Text(text) => {
            let Some(name) = text.strip_prefix("os.environ/").filter(|_| mapping) else {
                return Json::Text(text.clone());
            };
            let Some(raw) = env.get(name) else {
                return Json::Null;
            };
            text_to_bool(raw).map_or_else(|| Json::Text(raw.clone()), Json::Bool)
        }
        ConfigValue::Object(fields) => Json::Object(
            fields
                .iter()
                .map(|(key, item)| (key.clone(), resolved(item, env, mapping)))
                .collect(),
        ),
        // Only objects directly in a list have their references resolved by router_boot.
        ConfigValue::List(items) => Json::List(
            items
                .iter()
                .map(|item| resolved(item, env, mapping && matches!(item, ConfigValue::Object(_))))
                .collect(),
        ),
    }
}

// RouterHandle::install_from_config builds from the typed entries in RouterParts order. A mock or Bedrock row also has its provider's own executor key.
pub(crate) fn startup_ids(
    config: &Config,
    env: &BTreeMap<String, String>,
) -> BTreeMap<String, usize> {
    let parts = RouterParts::from_config(config, false, RouterConstruction::default());
    let mut ids = BTreeMap::new();
    for (index, entry) in parts.entries.iter().enumerate() {
        if entry.model_info.contains_key("id") {
            continue;
        }
        ids.insert(
            generate_model_id(&entry.model_name, &entry.litellm_params),
            index,
        );
        if let Some(key) = file_id(config, index, env) {
            ids.insert(key, index);
        }
    }
    ids
}

// router_boot hashes before exporting YAML variables. User admission restores section values before hashing.
// In both cases the installed catalog holds the authoritative IDs, in the order of the admitted startup rows.
pub(super) fn catalog_ids(config: &Config, catalog: &DeploymentCatalog) -> BTreeMap<String, usize> {
    let mut ids = BTreeMap::new();
    for (index, (spec, row)) in catalog.models.iter().zip(&config.model_list).enumerate() {
        if matches!(spec.model_info.get("db_model"), Some(Json::Bool(true))) {
            continue;
        }
        let Some(Json::Text(model)) = spec.litellm_params.get("model") else {
            continue;
        };
        if spec.model_name == row.model_name
            && row.litellm_params.model.as_ref() == Some(model)
            && let Some(id) = spec.id()
        {
            ids.insert(id.to_owned(), index);
        }
    }
    ids
}
