use std::collections::BTreeMap;
use std::sync::PoisonError;

use betterlite_config::sections::deployment_construction::RouterConstruction;
use betterlite_config::types::RouterSettings;
use betterlite_models::decisions::Json;
use betterlite_models::model_registration::ModelRegistry;
use betterlite_oracle_helper_api::error::OrHelperError as _;
use betterlite_oracle_helper_api::helper::{Helper, HelperResult};
use betterlite_router::catalog_updates::catalog::DeploymentCatalog;
use betterlite_router::catalog_updates::entries::ModelEntry;
use betterlite_router_ports::proxy_router::parts::RouterParts;
use betterlite_router_ports::proxy_router::router::ProxyRouter;
use indexmap::IndexMap;
use jiff::tz::TimeZoneDatabase;
use serde::Deserialize;
use serde_json::Error as JsonError;
use serde_json::{Map, Value, json};

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Input {
    model_list: Vec<ModelEntry>,
}

// Router.get_model_list in list order: each kept deployment's name and its model_info.id.
fn kept_deployments(catalog: &DeploymentCatalog) -> Vec<Value> {
    catalog
        .models
        .iter()
        .map(|spec| json!([spec.model_name, spec.id()]))
        .collect()
}

// litellm.model_cost under every input deployment's id, with the fields it left null dropped.
fn registered_entries(
    input: &Input,
    registry: &ModelRegistry,
) -> Result<Map<String, Value>, JsonError> {
    let mut registered = Map::new();
    for entry in &input.model_list {
        let Some(Json::Text(identifier)) = entry.model_info.get("id") else {
            continue;
        };
        let Some(Json::Object(fields)) = registry.model_cost.get(identifier) else {
            continue;
        };
        let mut shown = Map::new();
        for (field, value) in fields {
            if matches!(value, Json::Null) {
                continue;
            }
            shown.insert(field.clone(), serde_json::to_value(value)?);
        }
        registered.insert(identifier.clone(), Value::Object(shown));
    }
    Ok(registered)
}

pub(crate) struct Op;

impl Helper for Op {
    type Input = Input;

    fn run(input: &Self::Input) -> HelperResult {
        let router = ProxyRouter::build(RouterParts {
            entries: input.model_list.clone(),
            generated_ids: Vec::new(),
            settings: RouterSettings::default(),
            model_group_alias: IndexMap::new(),
            routing_groups: None,
            search_tools: Vec::new(),
            cache_responses: false,
            environment: BTreeMap::new(),
            construction: RouterConstruction::default(),
            timezones: TimeZoneDatabase::from_env(),
        })
        .or_value_error()?;
        let catalog = router.catalog_snapshot();
        let unresolved: Vec<&str> = catalog
            .provider_unresolved
            .iter()
            .map(|queued| queued.model_name.as_str())
            .collect();
        let registry = router
            .registry
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        Ok(json!({
            "kept": kept_deployments(&catalog),
            "model_names": catalog.model_names.iter().collect::<Vec<&String>>(),
            "unresolved": unresolved,
            "model_cost": registered_entries(input, &registry)?,
        }))
    }
}
