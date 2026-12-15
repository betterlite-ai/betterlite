use std::collections::BTreeMap;

use betterlite_config::types::Config;
use betterlite_reporting::safe_proxy_config::{ConfigObject, ConfigValue};
use betterlite_router::search_tool_routing::entry::SearchToolEntry;
use betterlite_secret_managers::secret_lookup::SecretLookup;

use super::RouterBootError;
use super::raw;
use crate::db_object_sync::search_tools::merge::{merge_search_tools, router_entries};
use crate::db_object_sync::search_tools::parse::parse_search_tools;

pub(super) fn entries(
    config: &Config,
    secrets: &SecretLookup,
    environment: &BTreeMap<String, String>,
) -> Result<Vec<SearchToolEntry>, RouterBootError> {
    let mut search_config = ConfigObject::new();
    if let Some(value) = config.document.values.get("search_tools") {
        search_config.insert("search_tools".to_owned(), value.clone());
    }
    if let Some(value) = config.document.values.get("general_settings") {
        let general = match value {
            ConfigValue::Object(settings) => {
                let mut selected = ConfigObject::new();
                if let Some(search_tools) = settings.get("search_tools") {
                    selected.insert("search_tools".to_owned(), search_tools.clone());
                }
                ConfigValue::Object(selected)
            }
            other @ ConfigValue::Null
            | other @ ConfigValue::Bool(_)
            | other @ ConfigValue::Number(_)
            | other @ ConfigValue::Text(_)
            | other @ ConfigValue::List(_) => other.clone(),
        };
        search_config.insert("general_settings".to_owned(), general);
    }
    let values = raw::config_map_to_json_value(&search_config)?;
    let tools = parse_search_tools(&values, secrets, environment)?.unwrap_or_default();
    let merged = merge_search_tools(&tools, &[]);
    Ok(router_entries(merged))
}
