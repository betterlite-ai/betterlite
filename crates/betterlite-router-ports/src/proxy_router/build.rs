use std::collections::{BTreeMap, BTreeSet};
use std::fmt;
use std::sync::{Arc, PoisonError, RwLock};

use betterlite_config::sections::routing_groups::RoutingGroupSettings;
use betterlite_core::cost::completion::lookup::{
    CatalogLookup as ModelCostLookup, LookupSettings, NoHfConfig,
};
use betterlite_models::catalog::ModelCatalog;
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
use betterlite_router::deployment_catalog::error::CatalogLookupError as LookupError;
use betterlite_router::deployment_catalog::lookup::CatalogResolver;
use betterlite_router::deployment_catalog::scope::all_deployments;
use betterlite_router::deployment_catalog::types::{CandidateView, CatalogMatch, LookupRequest};
use betterlite_router::deployment_identity::spec::DeploymentSpec as Spec;
use betterlite_router::deployment_model_info::cache::DiscoveryCache;
use betterlite_router::fallback_attempts::targets::target_model_group;
use betterlite_router::model_catalog_lookup::alias;
use betterlite_router::retry_policy::fallback::first_default_fallback;
use betterlite_router::router_predicates::JsonMap;
use betterlite_router::routing_groups::error::RoutingGroupError;
use betterlite_router::routing_groups::group::parse_routing_groups;
use betterlite_router::routing_groups::index::RoutingGroupIndex;
use serde_json::Number;

use betterlite_bedrock::model_name_normalizers::name_normalizers;

use super::construction::{RouterCosts, add_provider_hint, build_catalog};
use super::error::ProxyRouterError;
use super::indexes::RouterIndexes;
use super::model_info::{
    MODEL_INFO_CAPACITY, RouterMetadata, RouterModelInfo, live_snapshot::LiveCostSnapshot,
};
use super::parameters::remember_catalog;
use super::parts::RouterParts;
use super::router::{InferredProvider, ProxyRouter, RouterSources};

impl fmt::Debug for ProxyRouter {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ProxyRouter")
            .field("settings", &self.settings)
            .finish_non_exhaustive()
    }
}

impl From<Arc<CatalogStore>> for RouterSources {
    fn from(model_cost: Arc<CatalogStore>) -> Self {
        Self {
            model_cost,
            custom_providers: Vec::new(),
        }
    }
}

// LiteLLM's DEFAULT_MAX_LRU_CACHE_SIZE bounds the model group info cache.
pub(super) const GROUP_INFO_CAPACITY: i64 = 64;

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
    let models = group.models.iter().cloned().map(Json::Text).collect();
    raw.insert("models".to_owned(), Json::List(models));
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
    remember_catalog(&mut provider_sets, &snapshot.catalog);
    Ok(ModelRegistry {
        model_cost,
        runtime_registered,
        provider_sets,
        keys: ModelCostKeys::default(),
        live_replay: None,
    })
}

fn model_cost_lookup(sources: RouterSources, parts: &RouterParts) -> ModelCostLookup {
    if !parts.entries.is_empty() {
        tracing::info!("LiteLLM: Proxy initialized with Config, Set models:");
        for entry in &parts.entries {
            tracing::info!("    {}", entry.model_name);
        }
    }
    let settings = LookupSettings {
        known_model_names: parts
            .entries
            .iter()
            .map(|entry| entry.model_name.clone())
            .collect(),
        custom_providers: sources.custom_providers.into_iter().collect(),
        environment: parts.environment.clone(),
        policies: ProviderPolicies::default(),
        globals: GlobalCredentials::default(),
        normalizers: name_normalizers(),
    };
    ModelCostLookup::live(sources.model_cost, settings)
}

// litellm's inferred_provider behind the wildcard lookup's closure.
pub(super) fn inferred_names(
    lookup: Arc<ModelCostLookup>,
    cost_map: Arc<RwLock<Arc<RouterCosts>>>,
) -> InferredProvider {
    Box::new(move |model: &str| {
        let costs = cost_map.read().unwrap_or_else(PoisonError::into_inner);
        if let Some(answer) = costs.prefixes.resolve(model, None) {
            return Some(answer.provider);
        }
        let mut resolution = lookup.resolution(&costs.snapshot);
        let current = inferred_provider(model, &resolution);
        if let Some(&slug) = costs.providers.get(model) {
            let mut hints = ModelCatalog::default();
            add_provider_hint(&mut hints, model, slug);
            resolution.catalog = &hints;
            if let Some(provider) = inferred_provider(model, &resolution) {
                return Some(provider.slug().to_owned());
            }
        }
        current.map(|provider| provider.slug().to_owned())
    })
}

// One snapshot supplies both provider admission and every deployment price at construction.
pub(super) struct Tables {
    pub(super) snapshot: Arc<CatalogSnapshot>,
    pub(super) catalog: Arc<DeploymentCatalog>,
    pub(super) lookup: Arc<ModelCostLookup>,
    pub(super) hf: HfConfigClient<NoHfConfig>,
    pub(super) live: LiveCostSnapshot,
    pub(super) indexes: RouterIndexes,
    pub(super) discovery: DiscoveryCache,
    pub(super) registry: ModelRegistry,
}

impl Tables {
    pub(super) fn load(
        parts: &RouterParts,
        sources: RouterSources,
        metadata: &RouterMetadata,
    ) -> Result<Self, ProxyRouterError> {
        let lookup = Arc::new(model_cost_lookup(sources, parts));
        let snapshot = lookup.model_cost.load();
        let hf = HfConfigClient {
            client: NoHfConfig,
            base_url: HF_CONFIG_BASE_URL.to_owned(),
        };
        let live = LiveCostSnapshot::new(None, MODEL_INFO_CAPACITY);
        let mut registry = seeded_registry(
            &snapshot,
            ProviderModelSets::default(),
            ModelCostEntries::new(),
        )?;
        let model_info = RouterModelInfo {
            cost_map: &snapshot.cost_map,
            resolution: &lookup.resolution(&snapshot),
            hf: &hf,
            snapshot: &live,
            metadata,
        };
        let catalog = build_catalog(parts, &model_info, &mut registry)?;
        let known = catalog.name_index.keys().cloned().collect();
        Ok(Self {
            indexes: RouterIndexes {
                aliases: alias::from_config(&parts.model_group_alias),
                routing_groups: routing_group_index(parts, &known)?,
            },
            discovery: DiscoveryCache::for_deployments(catalog.models.len()),
            snapshot,
            catalog,
            lookup,
            registry,
            hf,
            live,
        })
    }
}

struct EmbeddingView<'router>(
    &'router RouterIndexes,
    &'router ProxyRouter,
    &'router DeploymentCatalog,
    bool,
);
impl CandidateView for EmbeddingView<'_> {
    fn routing_group(&self, model: &str, team_id: Option<&str>) -> Option<Vec<Spec>> {
        let group = self.0.routing_groups.callable_group(model)?;
        let priorities = group.model_priorities.as_ref();
        let rows = group.models.iter().flat_map(|name| {
            let mut deployments = all_deployments(self.2, name, team_id);
            let Some(order) = priorities.and_then(|levels| levels.get(name)) else {
                return deployments;
            };
            for row in &mut deployments {
                row.litellm_params
                    .insert("order".to_owned(), Json::Number(Number::from(*order)));
            }
            deployments
        });
        Some(rows.collect())
    }
    fn filter_access_groups(&self, _: &str, deployments: Vec<Spec>, _: Option<&str>) -> Vec<Spec> {
        deployments
    }
    fn filter_reserved(
        &self,
        deployments: Vec<Spec>,
        _: Option<&str>,
    ) -> Result<Vec<Spec>, LookupError> {
        Ok(deployments)
    }
    fn default_fallback(&self) -> Option<String> {
        let configured = || first_default_fallback(&self.1.settings.fallbacks);
        let first = self.3.then(configured).flatten()?;
        Some(target_model_group(first).to_owned())
    }
    fn inferred_provider(&self, model: &str) -> Option<String> {
        (self.1.inferred)(model)
    }
}
pub(super) fn resolve_embedding_candidates(
    router: &ProxyRouter,
    catalog: &DeploymentCatalog,
    indexes: &RouterIndexes,
    request: &LookupRequest<'_>,
    admitted: bool,
) -> Result<CatalogMatch, LookupError> {
    CatalogResolver {
        catalog,
        model_group_alias: &indexes.alias_targets(),
        model_alias_map: &BTreeMap::new(),
        view: &EmbeddingView(indexes, router, catalog, admitted),
    }
    .resolve(request)
}
