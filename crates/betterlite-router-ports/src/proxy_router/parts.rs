use std::collections::BTreeMap;
use std::fmt;

use betterlite_config::ptu_pricing::PTU_COST_ATTRIBUTION_ENV_VAR;
use betterlite_config::sections::deployment_catalog::GroupAlias;
use betterlite_config::sections::deployment_construction::{
    ResolveError, RouterConstruction, off_runtime,
};
use betterlite_config::sections::routing_groups::RoutingGroupsSettings;
use betterlite_config::types::{Config, LiteLlmParams, ModelDeployment, ModelInfo, RouterSettings};
use betterlite_models::decisions::Json;
use betterlite_models::model_registration::JsonObject;
use betterlite_models::ptu_pricing::{PtuModelInfo, ptu_terms};
use betterlite_models::tiered_pricing::Scalar;
use betterlite_router::catalog_updates::entries::ModelEntry;
use betterlite_router::search_tool_routing::entry::SearchToolEntry;
use betterlite_secret_managers::secret_lookup::{SecretLookup, text_to_bool};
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
    // Callers without a startup dependency can build the base entries from the loaded environment.
    #[must_use]
    pub fn from_config(config: &Config, cache_enabled: bool) -> Self {
        let section = &config.sections.deployment_construction;
        let construction = RouterConstruction {
            environment: section.environment.clone(),
            ptu_cost_attribution: section
                .flag_environment
                .get(PTU_COST_ATTRIBUTION_ENV_VAR)
                .and_then(|value| text_to_bool(value))
                .unwrap_or(false),
        };
        let entries = config.model_list.iter().map(model_entry).collect();
        Self::with_entries(config, cache_enabled, entries, construction)
    }

    // The PTU flag reads the startup lookup and the environment after get_config's YAML overlay.
    pub fn from_shared(
        config: &Config,
        cache_enabled: bool,
        secrets: &SecretLookup,
        environment: &BTreeMap<String, String>,
    ) -> Result<Self, ResolveError> {
        let mut entries: Vec<ModelEntry> = config.model_list.iter().map(model_entry).collect();
        let construction = off_runtime(|| {
            lay_deferred_info(config, secrets, &mut entries)?;
            Ok::<_, ResolveError>(RouterConstruction::read(secrets, environment))
        })??;
        let parts = Self::with_entries(config, cache_enabled, entries, construction);
        Ok(parts)
    }

    // set_model_list checks a PTU row's own id, so an id route preparation generated must not stand in for one.
    pub fn drop_generated_ptu_ids(&mut self, config: &Config) {
        if !self.construction.ptu_cost_attribution {
            return;
        }
        for (entry, deployment) in self.entries.iter_mut().zip(&config.model_list) {
            if deployment.model_info.id.is_none() && reserves(entry) {
                entry.model_info.shift_remove("id");
            }
        }
    }

    // load_config's own values: cache_responses follows the response cache, not router_settings.
    #[must_use]
    pub fn with_entries(
        config: &Config,
        cache_enabled: bool,
        entries: Vec<ModelEntry>,
        construction: RouterConstruction,
    ) -> Self {
        Self {
            entries,
            settings: config.router_settings.as_ref().clone(),
            model_group_alias: config.sections.deployment_catalog.model_group_alias.clone(),
            routing_groups: config.sections.routing_groups.clone(),
            search_tools: Vec::new(),
            cache_responses: cache_enabled,
            construction,
            timezones: TimeZoneDatabase::from_env(),
        }
    }
}

// load_config resolves model_info references through the manager and the process environment, before environment_variables applies.
pub fn lay_deferred_info(
    config: &Config,
    secrets: &SecretLookup,
    entries: &mut [ModelEntry],
) -> Result<(), ResolveError> {
    let section = &config.sections.deployment_construction;
    for (entry, info) in entries.iter_mut().zip(&section.deployments) {
        for (name, value) in info.resolve(secrets, &section.reference_environment)? {
            entry.model_info.insert(name.to_owned(), value);
        }
    }
    Ok(())
}

// _create_deployment checks a declared id only for a config row whose ptu_terms parse.
fn reserves(entry: &ModelEntry) -> bool {
    let info = &entry.model_info;
    if matches!(info.get("db_model"), Some(Json::Bool(true))) {
        return false;
    }
    let scalars =
        serde_json::to_value(info).and_then(serde_json::from_value::<BTreeMap<String, Scalar>>);
    scalars.is_ok_and(|fields| ptu_terms(&PtuModelInfo::from(&fields)).is_some())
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
