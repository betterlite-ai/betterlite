use std::collections::{BTreeMap, BTreeSet};
use std::sync::atomic::AtomicBool;
use std::sync::{Arc, Mutex, RwLock};

use betterlite_config::sections::routing_groups::RoutingGroupSettings;
use betterlite_core::cost::completion::lookup::{
    CatalogLookup as ModelCostLookup, LookupSettings, NoHfConfig,
};
use betterlite_models::decisions::Json;
use betterlite_models::model_catalog_keys::ModelCostKeys;
use betterlite_models::model_metadata_resolution::hf_config::{HF_CONFIG_BASE_URL, HfConfigClient};
use betterlite_models::model_registration::{JsonObject, ModelCostEntries, ModelRegistry};
use betterlite_models::provider_defaults_a::policies::ProviderPolicies;
use betterlite_models::provider_defaults_b::globals::GlobalCredentials;
use betterlite_models::provider_model_sets::ProviderModelSets;
use betterlite_models::resolution::inferred::inferred_provider;
use betterlite_models::source::{CatalogSnapshot, CatalogStore};
use betterlite_router::catalog_updates::catalog::DeploymentCatalog;
use betterlite_router::catalog_updates::entries::ModelEntry;
use betterlite_router::deployment_model_info::cache::DiscoveryCache;
use betterlite_router::model_catalog_lookup::alias;
use betterlite_router::model_group_lookups::access_groups::AccessGroups;
use betterlite_router::model_group_lookups::group_info::GroupInfoCache;
use betterlite_router::router_predicates::JsonMap;
use betterlite_router::router_runtime_settings::applied::AppliedSettings;
use betterlite_router::routing_groups::error::RoutingGroupError;
use betterlite_router::routing_groups::group::parse_routing_groups;
use betterlite_router::routing_groups::index::RoutingGroupIndex;
use betterlite_router::search_tool_routing::entry::SearchToolList;
use serde_json::Number;

use betterlite_bedrock::model_name_normalizers::name_normalizers;

use super::construction::{build_catalog, registered_cost_map};
use super::error::ProxyRouterError;
use super::indexes::RouterIndexes;
use super::model_info::{
    RouterMetadata, RouterModelInfo, SelfHostedLookups, live_snapshot::LiveCostSnapshot,
};
use super::parts::RouterParts;
use super::router::{InferredProvider, MODEL_INFO_CAPACITY, ProxyRouter};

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
fn routing_group_index(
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

pub(super) fn seeded_registry(
    snapshot: &CatalogSnapshot,
    mut provider_sets: ProviderModelSets,
    runtime_registered: ModelCostEntries,
) -> Result<ModelRegistry, ProxyRouterError> {
    let model_cost = snapshot
        .cost_map
        .entries
        .iter()
        .map(|(key, entry)| Ok((key.clone(), serde_json::from_str(entry.get())?)))
        .collect::<Result<JsonObject, serde_json::Error>>()?;
    provider_sets.add_known_models(&snapshot.catalog);
    Ok(ModelRegistry {
        model_cost,
        runtime_registered,
        provider_sets,
        keys: ModelCostKeys::default(),
        live_replay: None,
    })
}

fn model_cost_lookup(store: Arc<CatalogStore>, parts: &RouterParts) -> ModelCostLookup {
    let settings = LookupSettings {
        known_model_names: parts
            .entries
            .iter()
            .map(|entry| entry.model_name.clone())
            .collect(),
        custom_providers: BTreeSet::new(),
        environment: parts.environment.clone(),
        policies: ProviderPolicies::default(),
        globals: GlobalCredentials::default(),
        normalizers: name_normalizers(),
    };
    ModelCostLookup::live(store, settings)
}

// litellm's inferred_provider behind the wildcard lookup's closure.
fn inferred_names(lookup: Arc<ModelCostLookup>) -> InferredProvider {
    Box::new(move |model: &str| {
        let cost_snapshot = lookup.model_cost.load();
        let resolution = lookup.resolution(&cost_snapshot);
        inferred_provider(model, &resolution).map(|provider| provider.slug().to_owned())
    })
}

fn hf_client() -> HfConfigClient<NoHfConfig> {
    HfConfigClient {
        client: NoHfConfig,
        base_url: HF_CONFIG_BASE_URL.to_owned(),
    }
}

// One snapshot supplies both provider admission and every deployment price at construction.
struct Tables {
    snapshot: Arc<CatalogSnapshot>,
    catalog: Arc<DeploymentCatalog>,
    lookup: Arc<ModelCostLookup>,
    registry: ModelRegistry,
}

impl Tables {
    fn load(
        parts: &RouterParts,
        store: Arc<CatalogStore>,
        metadata: &RouterMetadata,
        live: &LiveCostSnapshot,
        hf: &HfConfigClient<NoHfConfig>,
    ) -> Result<Self, ProxyRouterError> {
        let snapshot = store.load();
        let lookup = Arc::new(model_cost_lookup(store, parts));
        let mut registry = seeded_registry(
            &snapshot,
            ProviderModelSets::default(),
            ModelCostEntries::new(),
        )?;
        let model_info = RouterModelInfo {
            cost_map: &snapshot.cost_map,
            resolution: &lookup.resolution(&snapshot),
            hf,
            snapshot: live,
            metadata,
        };
        let catalog = build_catalog(parts, &model_info, &mut registry)?;
        Ok(Self {
            snapshot,
            catalog,
            lookup,
            registry,
        })
    }
}

// The catalog's routing groups and discovery slots, computed from its named deployments.
struct CatalogIndexes {
    routing_groups: RoutingGroupIndex,
    discovery: DiscoveryCache,
}

impl CatalogIndexes {
    fn new(parts: &RouterParts, catalog: &DeploymentCatalog) -> Result<Self, ProxyRouterError> {
        // LiteLLM's known_model_names holds the deployments it created, not every config entry
        let known: BTreeSet<String> = catalog.name_index.keys().cloned().collect();
        Ok(Self {
            routing_groups: routing_group_index(parts, &known)?,
            discovery: DiscoveryCache::for_deployments(catalog.models.len()),
        })
    }
}

// A cached group info entry per named group; DEFAULT_MAX_LRU_CACHE_SIZE in LiteLLM's router.
const GROUP_INFO_CAPACITY: i64 = 64;

pub(super) fn build_with(
    parts: RouterParts,
    model_cost: Arc<CatalogStore>,
    lookups: Option<SelfHostedLookups>,
) -> Result<ProxyRouter, ProxyRouterError> {
    let metadata = lookups.map_or(RouterMetadata::CostMapOnly, |hosted| {
        RouterMetadata::SelfHosted(Box::new(hosted))
    });
    let hf = hf_client();
    let snapshot = LiveCostSnapshot::new(None, MODEL_INFO_CAPACITY);
    let tables = Tables::load(&parts, model_cost, &metadata, &snapshot, &hf)?;
    let costs = registered_cost_map(&tables.registry)?;
    let indexes = CatalogIndexes::new(&parts, &tables.catalog)?;
    Ok(ProxyRouter {
        catalog: RwLock::new(tables.catalog),
        indexes: RwLock::new(Arc::new(RouterIndexes {
            aliases: alias::from_config(&parts.model_group_alias),
            routing_groups: indexes.routing_groups,
        })),
        group_info: GroupInfoCache::new(GROUP_INFO_CAPACITY),
        access_groups: AccessGroups::default(),
        discovery: indexes.discovery,
        registry: Mutex::new(tables.registry),
        fast_mode: Arc::clone(&costs.fast_mode),
        cost_map: RwLock::new(costs),
        timezones: parts.timezones,
        environment: parts.construction.environment,
        ptu_cost_attribution: parts.construction.ptu_cost_attribution,
        inferred: inferred_names(Arc::clone(&tables.lookup)),
        lookup: tables.lookup,
        lookup_snapshot: tables.snapshot,
        hf,
        metadata,
        live_cost: RwLock::new(Arc::new(snapshot)),
        search_tools: Arc::new(SearchToolList::new(parts.search_tools)),
        settings: parts.settings,
        cache_responses: AtomicBool::new(parts.cache_responses),
        redis: RwLock::new(None),
        routing_plugins: Vec::new(),
        tier_plugins: BTreeMap::new(),
        applied: RwLock::new(Arc::new(AppliedSettings::default())),
    })
}
