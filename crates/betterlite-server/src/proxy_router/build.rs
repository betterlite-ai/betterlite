use std::collections::{BTreeMap, BTreeSet};
use std::fmt::Display;
use std::sync::atomic::AtomicBool;
use std::sync::{Arc, Mutex, RwLock};

use betterlite_config::types::ModelDeployment;
use betterlite_context::anthropic_catalog_lookup::RawCatalog;
use betterlite_core::cost::completion::lookup::{
    CatalogLookup as ModelCostLookup, LookupSettings, NoHfConfig,
};
use betterlite_models::catalog::BundledCatalog;
use betterlite_models::full_model_metadata::cache::ModelInfoCache;
use betterlite_models::json_provider_registry::JSONProviderRegistry;
use betterlite_models::model_catalog_keys::ModelCostKeys;
use betterlite_models::model_metadata_resolution::hf_config::{HF_CONFIG_BASE_URL, HfConfigClient};
use betterlite_models::model_metadata_resolution::names::ModelCostMap;
use betterlite_models::model_registration::{JsonObject, ModelCostEntries, ModelRegistry};
use betterlite_models::provider_defaults_a::policies::ProviderPolicies;
use betterlite_models::provider_defaults_b::globals::GlobalCredentials;
use betterlite_models::provider_model_sets::ProviderModelSets;
use betterlite_models::resolution::inferred::inferred_provider;
use betterlite_router::catalog_updates::catalog::DeploymentCatalog;
use betterlite_router::catalog_updates::entries::{ModelEntry, deployment_inputs};
use betterlite_router::deployment_identity::construct::DeploymentInput;
use betterlite_router::deployment_identity::error::InvalidDeployment;
use betterlite_router::deployment_identity::params::litellm_params;
use betterlite_router::deployment_identity::spec::DeploymentSpec;
use betterlite_router::deployment_model_info::cache::DiscoveryCache;
use betterlite_router::model_catalog_lookup::alias;
use betterlite_router::model_group_lookups::access_groups::AccessGroups;
use betterlite_router::model_group_lookups::group_info::GroupInfoCache;
use betterlite_router::routing_groups::error::RoutingGroupError;
use betterlite_router::routing_groups::group::RoutingGroup;
use betterlite_router::routing_groups::index::RoutingGroupIndex;
use betterlite_router::search_tool_routing::entry::SearchToolList;
use uuid::Uuid;

use crate::cost_service::name_normalizers;

use super::error::ProxyRouterError;
use super::parts::{RouterParts, model_entry};
use super::router::ProxyRouter;

// A cached group info entry per named group; DEFAULT_MAX_LRU_CACHE_SIZE in LiteLLM's router.
const GROUP_INFO_CAPACITY: i64 = 64;

// The same size for the resolved model info behind cached_deployment_model_info, its own lru in LiteLLM.
const MODEL_INFO_CAPACITY: i64 = 64;

impl ProxyRouter {
    // Router.__init__ over the proxy's values: the catalog and its indexes, the aliases, the routing groups and the shared services behind them.
    pub fn build(parts: RouterParts) -> Result<Self, ProxyRouterError> {
        log_initialized_models(&parts.deployments);
        let entries: Vec<ModelEntry> = parts.deployments.iter().map(model_entry).collect();
        let catalog = seed_catalog(&entries);
        let aliases = alias::from_config(&parts.model_group_alias);
        let routing_groups = routing_group_index(&parts, &catalog.model_names)?;
        let bytes = (BundledCatalog::default().asset)()?;
        let cost_map = ModelCostMap::parse(&bytes)?;
        let lookup = Arc::new(model_cost_lookup(&bytes, &catalog)?);
        let inferred = inferred_names(Arc::clone(&lookup));
        let discovery = DiscoveryCache::for_deployments(catalog.models.len());
        let registry = seeded_registry(&bytes)?;
        let fast_mode: RawCatalog = serde_json::from_slice(&bytes)?;
        Ok(Self {
            catalog: RwLock::new(Arc::new(catalog)),
            aliases,
            routing_groups,
            group_info: GroupInfoCache::new(GROUP_INFO_CAPACITY),
            access_groups: AccessGroups::default(),
            discovery,
            registry: Mutex::new(registry),
            cost_map,
            fast_mode,
            inferred,
            lookup,
            hf: hf_client(),
            model_info_cache: ModelInfoCache::new(MODEL_INFO_CAPACITY),
            search_tools: Arc::new(SearchToolList::new(parts.search_tools)),
            settings: parts.settings,
            cache_responses: AtomicBool::new(parts.cache_responses),
            redis: RwLock::new(None),
        })
    }
}

// load_config's green block: the header once, then every model name it read, invalid entries included.
fn log_initialized_models(deployments: &[ModelDeployment]) {
    if deployments.is_empty() {
        return;
    }
    tracing::info!("LiteLLM: Proxy initialized with Config, Set models:");
    for deployment in deployments {
        tracing::info!("    {}", deployment.model_name);
    }
}

// set_model_list's synchronous half over config entries: every one becomes a deployment, and an invalid one is logged and skipped.
fn seed_catalog(entries: &[ModelEntry]) -> DeploymentCatalog {
    let mut catalog = DeploymentCatalog::default();
    for input in deployment_inputs(entries) {
        let spec = match spec_for(&input) {
            Ok(spec) => spec,
            Err(error) => {
                log_skipped(&error);
                continue;
            }
        };
        // a pattern the wildcard router refuses is the add step's failure, which ignore_invalid_deployments logs and skips
        if let Err(error) = catalog.index_patterns(&spec) {
            log_skipped(&error);
            continue;
        }
        catalog.push(spec);
    }
    // set_model_list stamps every entry's name, so a name whose deployment was skipped still lists
    catalog.model_names = entries
        .iter()
        .map(|entry| entry.model_name.clone())
        .collect();
    catalog
}

fn spec_for(input: &DeploymentInput) -> Result<DeploymentSpec, InvalidDeployment> {
    let params = litellm_params(&input.litellm_params)?;
    DeploymentSpec::new(
        input.model_name.clone(),
        params,
        input.model_info.clone(),
        input.extra.clone(),
        || Uuid::new_v4().to_string(),
    )
}

// _create_deployment's except branch with ignore_invalid_deployments: the same line LiteLLM logs.
fn log_skipped(error: &dyn Display) {
    tracing::error!(
        "Error creating deployment: {error}, ignoring and continuing with other deployments."
    );
}

// _init_routing_groups over the typed config groups, with the shadowing warnings it logs.
fn routing_group_index(
    parts: &RouterParts,
    known: &BTreeSet<String>,
) -> Result<RoutingGroupIndex, RoutingGroupError> {
    let Some(settings) = parts.routing_groups.as_ref() else {
        return Ok(RoutingGroupIndex::default());
    };
    let mut groups = Vec::with_capacity(settings.groups.len());
    for group in &settings.groups {
        groups.push(RoutingGroup::new(
            group.group_name.clone(),
            group.models.clone(),
            &group.routing_strategy,
            group.routing_strategy_args.clone(),
            group.model_priorities.clone(),
        )?);
    }
    // every alias name shadows a group of that name, even one whose target an unset os.environ/ left empty
    let aliases: BTreeMap<String, String> = parts
        .model_group_alias
        .iter()
        .map(|(name, alias)| (name.clone(), alias.model.clone()))
        .collect();
    let built = RoutingGroupIndex::build(groups, known, &aliases)?;
    for warning in &built.warnings {
        tracing::warn!("{warning}");
    }
    Ok(built.index)
}

// litellm.model_cost as the bundled map leaves it; the deployments' own entries arrive with B9710's registration.
fn seeded_registry(bytes: &[u8]) -> Result<ModelRegistry, ProxyRouterError> {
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
fn model_cost_lookup(
    bytes: &[u8],
    catalog: &DeploymentCatalog,
) -> Result<ModelCostLookup, ProxyRouterError> {
    let model_catalog = BundledCatalog::default().get();
    let settings = LookupSettings {
        known_model_names: catalog.model_names.clone(),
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
fn inferred_names(
    lookup: Arc<ModelCostLookup>,
) -> Box<dyn Fn(&str) -> Option<String> + Send + Sync> {
    Box::new(move |model: &str| {
        let resolution = lookup.resolution();
        inferred_provider(model, &resolution).map(|provider| provider.slug().to_owned())
    })
}

fn hf_client() -> HfConfigClient<NoHfConfig> {
    HfConfigClient {
        client: NoHfConfig,
        base_url: HF_CONFIG_BASE_URL.to_owned(),
    }
}
