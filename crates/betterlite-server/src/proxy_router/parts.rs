use betterlite_config::sections::deployment_catalog::GroupAlias;
use betterlite_config::sections::routing_groups::RoutingGroupsSettings;
use betterlite_config::types::{Config, ModelDeployment, RouterSettings};
use betterlite_models::decisions::Json;
use betterlite_models::model_registration::JsonObject;
use betterlite_router::catalog_updates::entries::ModelEntry;
use betterlite_router::search_tool_routing::entry::SearchToolEntry;
use indexmap::IndexMap;
use secrecy::ExposeSecret as _;
use serde_json::Number;

// Everything the proxy hands Router(...): the deployments, the router settings, the alias map, the routing groups, the search tools and the cache flag.
#[derive(Debug)]
pub struct RouterParts {
    pub deployments: Vec<ModelDeployment>,
    pub settings: RouterSettings,
    pub model_group_alias: IndexMap<String, GroupAlias>,
    pub routing_groups: Option<Box<RoutingGroupsSettings>>,
    pub search_tools: Vec<SearchToolEntry>,
    pub cache_responses: bool,
}

impl RouterParts {
    // load_config's own values: cache_responses comes from whether a response cache exists, not from router_settings.
    #[must_use]
    pub fn from_config(config: &Config, cache_enabled: bool) -> Self {
        Self {
            deployments: config.model_list.clone(),
            settings: config.router_settings.as_ref().clone(),
            model_group_alias: config.sections.deployment_catalog.model_group_alias.clone(),
            routing_groups: config.sections.routing_groups.clone(),
            search_tools: Vec::new(),
            cache_responses: cache_enabled,
        }
    }
}

// One config deployment as the model_list entry Router.set_model_list reads.
pub(crate) fn model_entry(deployment: &ModelDeployment) -> ModelEntry {
    let raw = &deployment.litellm_params;
    let mut params = JsonObject::new();
    if let Some(model) = &raw.model {
        params.insert("model".to_owned(), Json::Text(model.clone()));
    }
    if let Some(flag) = raw.ssl_verify {
        params.insert("ssl_verify".to_owned(), Json::Bool(flag));
    }
    if let Some(base) = &raw.api_base {
        params.insert("api_base".to_owned(), Json::Text(base.clone()));
    }
    if let Some(key) = &raw.api_key {
        params.insert(
            "api_key".to_owned(),
            Json::Text(key.expose_secret().to_owned()),
        );
    }
    if let Some(version) = &raw.api_version {
        params.insert("api_version".to_owned(), Json::Text(version.clone()));
    }
    for (name, seconds) in [
        ("timeout", raw.timeout),
        ("stream_timeout", raw.stream_timeout),
    ] {
        if let Some(number) = seconds.and_then(Number::from_f64) {
            params.insert(name.to_owned(), Json::Number(number));
        }
    }
    for (name, count) in [
        ("max_retries", raw.max_retries),
        ("rpm", raw.rpm),
        ("tpm", raw.tpm),
        ("weight", raw.weight),
    ] {
        if let Some(value) = count {
            params.insert(name.to_owned(), Json::Number(Number::from(value)));
        }
    }
    let mut info = JsonObject::new();
    if let Some(id) = &deployment.model_info.id {
        info.insert("id".to_owned(), Json::Text(id.clone()));
    }
    ModelEntry {
        model_name: deployment.model_name.clone(),
        litellm_params: params,
        model_info: info,
        extra: JsonObject::new(),
    }
}
