use std::collections::BTreeMap;
use std::fmt;

use betterlite_config::ptu_pricing::load_ptu_cost_flag;
use betterlite_config::sections::deployment_catalog::GroupAlias;
use betterlite_config::sections::deployment_construction::{
    Deployment, LITELLM_ENVIRONMENT_ENV_VAR, RouterConstruction,
};
use betterlite_config::sections::routing_groups::RoutingGroupsSettings;
use betterlite_config::types::{Config, LiteLlmParams, ModelDeployment, ModelInfo, RouterSettings};
use betterlite_models::decisions::Json;
use betterlite_models::model_registration::JsonObject;
use betterlite_router::catalog_updates::entries::ModelEntry;
use betterlite_router::search_tool_routing::entry::SearchToolEntry;
use betterlite_secret_managers::secret_lookup::SecretLookup;
use indexmap::IndexMap;
use jiff::tz::TimeZoneDatabase;
use secrecy::ExposeSecret as _;
use serde_json::Number;

// Everything the proxy hands Router(...): the model list entries, the router settings, the alias map, the routing groups, the search tools and the cache flag.
pub struct RouterParts {
    pub entries: Vec<ModelEntry>,
    pub settings: RouterSettings,
    pub model_group_alias: IndexMap<String, GroupAlias>,
    pub routing_groups: Option<Box<RoutingGroupsSettings>>,
    pub search_tools: Vec<SearchToolEntry>,
    pub cache_responses: bool,
    pub construction: RouterConstruction,
    pub timezones: TimeZoneDatabase,
}

impl RouterParts {
    // load_config's own values: cache_responses comes from whether a response cache exists, not from router_settings.
    #[must_use]
    pub fn from_config(config: &Config, cache_enabled: bool) -> Self {
        let settings = &config.sections.deployment_construction;
        let deployments: Vec<_> = settings.deployments.iter().cloned().map(Some).collect();
        Self {
            entries: config_entries(config, &deployments),
            settings: config.router_settings.as_ref().clone(),
            model_group_alias: config.sections.deployment_catalog.model_group_alias.clone(),
            routing_groups: config.sections.routing_groups.clone(),
            search_tools: Vec::new(),
            cache_responses: cache_enabled,
            construction: RouterConstruction {
                environment: settings.environment.clone(),
                ptu_cost_attribution: false,
            },
            timezones: TimeZoneDatabase::from_env(),
        }
    }

    // The config entries with PTU references resolved through the shared manager and startup's effective environment.
    #[must_use]
    pub fn from_shared(
        config: &Config,
        cache_enabled: bool,
        secrets: &SecretLookup,
        environment: &BTreeMap<String, String>,
    ) -> Self {
        let settings = &config.sections.deployment_construction;
        let deployments = off_runtime(|| settings.resolve_with(secrets, environment))
            .unwrap_or_else(|| settings.deployments.iter().cloned().map(Some).collect());
        let entries = config_entries(config, &deployments);
        let construction = router_construction(secrets, environment, &entries);
        Self {
            entries,
            construction,
            ..Self::from_config(config, cache_enabled)
        }
    }

    #[must_use]
    pub fn from_resolved(
        config: &Config,
        cache_enabled: bool,
        secrets: &SecretLookup,
        mut entries: Vec<ModelEntry>,
        environment: &BTreeMap<String, String>,
    ) -> Self {
        let settings = &config.sections.deployment_construction;
        let deployments = off_runtime(|| settings.resolve_with(secrets, environment))
            .unwrap_or_else(|| settings.deployments.iter().cloned().map(Some).collect());
        let construction = router_construction(secrets, environment, &entries);
        for (index, entry) in entries.iter_mut().enumerate() {
            if construction.ptu_cost_attribution
                && entry_declares_ptu(entry)
                && matches!(config.model_list.get(index), Some(row) if row.model_info.id.is_none())
            {
                entry.model_info.shift_remove("id");
            }
            let bounds_ok = deployments
                .get(index)
                .is_none_or(|resolved| resolved.as_ref().is_some_and(Deployment::bounds_valid));
            if !bounds_ok {
                entry.model_info.insert("id".to_owned(), Json::Bool(true));
            }
        }
        let mut parts = Self::from_config(config, cache_enabled);
        parts.entries = entries;
        parts.construction = construction;
        parts
    }
}

fn off_runtime<T: Send, F: FnOnce() -> T + Send>(work: F) -> Option<T> {
    std::thread::scope(|scope| {
        let handle = scope.spawn(work);
        handle.join().ok()
    })
}

fn router_construction(
    secrets: &SecretLookup,
    environment: &BTreeMap<String, String>,
    entries: &[ModelEntry],
) -> RouterConstruction {
    let ptu_cost_attribution = entries.iter().any(entry_declares_ptu)
        && off_runtime(|| load_ptu_cost_flag(secrets, environment)).unwrap_or(false);
    RouterConstruction {
        environment: environment.get(LITELLM_ENVIRONMENT_ENV_VAR).cloned(),
        ptu_cost_attribution,
    }
}

fn config_entries(config: &Config, deployments: &[Option<Deployment>]) -> Vec<ModelEntry> {
    let rows = &config.sections.model_info_v1.deployments;
    let mut entries = Vec::with_capacity(config.model_list.len());
    for (index, deployment) in config.model_list.iter().enumerate() {
        let mut entry = model_entry(deployment);
        if let Some(team_id) = rows.get(index).and_then(|row| row.team_id.as_ref()) {
            entry
                .model_info
                .insert("team_id".to_owned(), Json::Text(team_id.clone()));
        }
        let bounds = deployments.get(index).and_then(Option::as_ref);
        if let Some(bound) = bounds {
            for (key, value) in bound.entry_fields() {
                entry.model_info.insert(key.to_owned(), value);
            }
        }
        // An invalid id makes the router skip the deployment while keeping its model_list position.
        if !bounds.is_some_and(Deployment::bounds_valid) {
            entry.model_info.insert("id".to_owned(), Json::Bool(true));
        }
        entries.push(entry);
    }
    entries
}

// LiteLLM reads the PTU flag only when a config deployment declares PTU fields outside database models.
fn entry_declares_ptu(entry: &ModelEntry) -> bool {
    let info = &entry.model_info;
    !matches!(info.get("db_model"), Some(Json::Bool(true)))
        && [
            "ptu_count",
            "cost_per_ptu_per_hour",
            "ptu_effective_from",
            "ptu_effective_to",
        ]
        .into_iter()
        .any(|key| matches!(info.get(key), Some(value) if !matches!(value, Json::Null)))
}

// One config deployment as the model_list entry Router.set_model_list reads.
pub(crate) fn model_entry(deployment: &ModelDeployment) -> ModelEntry {
    let mut params = JsonObject::new();
    insert_text_params(&deployment.litellm_params, &mut params);
    insert_number_params(&deployment.litellm_params, &mut params);
    ModelEntry {
        model_name: deployment.model_name.clone(),
        litellm_params: params,
        model_info: model_info_entry(&deployment.model_info),
        extra: JsonObject::new(),
    }
}

// The text and boolean litellm_params keys the config declares, with the secret exposed only here.
fn insert_text_params(raw: &LiteLlmParams, params: &mut JsonObject) {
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
}

// The numeric litellm_params keys, each written only when the config sets it.
fn insert_number_params(raw: &LiteLlmParams, params: &mut JsonObject) {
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
}

// The model_info keys the config declares; set_model_list generates the id when this leaves it out.
fn model_info_entry(info: &ModelInfo) -> JsonObject {
    let mut object = JsonObject::new();
    if let Some(id) = &info.id {
        object.insert("id".to_owned(), Json::Text(id.clone()));
    }
    if !info.access_groups.is_empty() {
        object.insert(
            "access_groups".to_owned(),
            Json::List(info.access_groups.iter().cloned().map(Json::Text).collect()),
        );
    }
    object
}

// The entries carry their api_key as plain Json::Text once os.environ is resolved, so Debug shows their names and never their params.
impl fmt::Debug for RouterParts {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let model_names: Vec<&str> = self
            .entries
            .iter()
            .map(|entry| entry.model_name.as_str())
            .collect();
        f.debug_struct("RouterParts")
            .field("model_names", &model_names)
            .field("settings", &self.settings)
            .field("cache_responses", &self.cache_responses)
            .finish_non_exhaustive()
    }
}
