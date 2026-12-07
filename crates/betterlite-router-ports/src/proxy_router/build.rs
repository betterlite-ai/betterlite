use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;

use betterlite_config::sections::routing_groups::RoutingGroupSettings;
use betterlite_core::cost::completion::lookup::{
    CatalogLookup as ModelCostLookup, LookupSettings, NoHfConfig,
};
use betterlite_models::catalog::BundledCatalog;
use betterlite_models::decisions::Json;
use betterlite_models::json_provider_registry::JSONProviderRegistry;
use betterlite_models::model_catalog_keys::ModelCostKeys;
use betterlite_models::model_metadata_resolution::hf_config::{HF_CONFIG_BASE_URL, HfConfigClient};
use betterlite_models::model_registration::{JsonObject, ModelCostEntries, ModelRegistry};
use betterlite_models::provider_defaults_a::policies::ProviderPolicies;
use betterlite_models::provider_defaults_b::globals::GlobalCredentials;
use betterlite_models::provider_model_sets::ProviderModelSets;
use betterlite_models::resolution::inferred::inferred_provider;
use betterlite_router::catalog_updates::entries::ModelEntry;
use betterlite_router::router_predicates::JsonMap;
use betterlite_router::routing_groups::error::RoutingGroupError;
use betterlite_router::routing_groups::group::parse_routing_groups;
use betterlite_router::routing_groups::index::RoutingGroupIndex;
use serde_json::Number;

use betterlite_bedrock::model_name_normalizers::name_normalizers;

use super::error::ProxyRouterError;
use super::parts::RouterParts;
use super::router::InferredProvider;

// load_config's green block: the header once, then every model name it read, invalid entries included.
pub(super) fn log_initialized_models(entries: &[ModelEntry]) {
    if entries.is_empty() {
        return;
    }
    tracing::info!("LiteLLM: Proxy initialized with Config, Set models:");
    for entry in entries {
        tracing::info!("    {}", entry.model_name);
    }
}

// _init_routing_groups over the typed config groups, through the same parse and with the warnings it logs.
pub(super) fn routing_group_index(
    parts: &RouterParts,
    known: &BTreeSet<String>,
) -> Result<RoutingGroupIndex, RoutingGroupError> {
    let Some(settings) = parts.routing_groups.as_ref() else {
        return Ok(RoutingGroupIndex::default());
    };
    let raw: Vec<JsonMap> = settings.groups.iter().map(raw_group).collect();
    let parsed = parse_routing_groups(Some(&raw), known)?;
    for warning in &parsed.warnings {
        tracing::warn!("{warning}");
    }
    // every alias name shadows a group of that name, even one whose target an unset os.environ/ left empty
    let aliases: BTreeMap<String, String> = parts
        .model_group_alias
        .iter()
        .map(|(name, alias)| (name.clone(), alias.model.clone()))
        .collect();
    let built = RoutingGroupIndex::build(parsed.groups, known, &aliases)?;
    for warning in &built.warnings {
        tracing::warn!("{warning}");
    }
    Ok(built.index)
}

// One typed group as the raw entry parse_routing_groups reads, with every key the loader resolved.
fn raw_group(group: &RoutingGroupSettings) -> JsonMap {
    let mut raw = JsonMap::new();
    raw.insert(
        "group_name".to_owned(),
        Json::Text(group.group_name.clone()),
    );
    raw.insert(
        "models".to_owned(),
        Json::List(
            group
                .models
                .iter()
                .map(|model| Json::Text(model.clone()))
                .collect(),
        ),
    );
    raw.insert(
        "routing_strategy".to_owned(),
        Json::Text(group.routing_strategy.clone()),
    );
    if let Some(args) = &group.routing_strategy_args {
        raw.insert(
            "routing_strategy_args".to_owned(),
            Json::Object(args.clone()),
        );
    }
    if let Some(priorities) = &group.model_priorities {
        let mut numbers = JsonMap::new();
        for (model, priority) in priorities {
            numbers.insert(model.clone(), Json::Number(Number::from(*priority)));
        }
        raw.insert("model_priorities".to_owned(), Json::Object(numbers));
    }
    raw
}

// litellm.model_cost as the bundled map leaves it; the deployments' own entries arrive with B9710's registration.
pub(super) fn seeded_registry(bytes: &[u8]) -> Result<ModelRegistry, ProxyRouterError> {
    let model_cost: JsonObject = serde_json::from_slice(bytes)?;
    Ok(ModelRegistry {
        model_cost,
        runtime_registered: ModelCostEntries::new(),
        provider_sets: ProviderModelSets::default(),
        keys: ModelCostKeys::default(),
        live_replay: None,
    })
}

// B205 over the bundled cost map, so litellm.get_model_info resolves a backend model the way a request would.
pub(super) fn model_cost_lookup(
    bytes: &[u8],
    entries: &[ModelEntry],
) -> Result<ModelCostLookup, ProxyRouterError> {
    let model_catalog = BundledCatalog::default().get();
    let settings = LookupSettings {
        known_model_names: entries
            .iter()
            .map(|entry| entry.model_name.clone())
            .collect(),
        custom_providers: BTreeSet::new(),
        environment: BTreeMap::new(),
        registry: JSONProviderRegistry::default(),
        policies: ProviderPolicies::default(),
        globals: GlobalCredentials::default(),
        normalizers: name_normalizers(),
    };
    Ok(ModelCostLookup::new(bytes, model_catalog, settings)?)
}

// litellm's inferred_provider behind the wildcard lookup's closure.
pub(super) fn inferred_names(lookup: Arc<ModelCostLookup>) -> InferredProvider {
    Box::new(move |model: &str| {
        let resolution = lookup.resolution();
        inferred_provider(model, &resolution).map(|provider| provider.slug().to_owned())
    })
}

pub(super) fn hf_client() -> HfConfigClient<NoHfConfig> {
    HfConfigClient {
        client: NoHfConfig,
        base_url: HF_CONFIG_BASE_URL.to_owned(),
    }
}
