use betterlite_anthropic::anthropic_capability_catalog::CatalogSources;
use betterlite_bedrock::bedrock_model_capabilities::ModelInfoLookup;
use betterlite_bedrock::mantle_inputs::region::split_region_prefix;
use betterlite_context::anthropic_catalog_lookup::{CatalogRecord, RawCatalog};
use betterlite_context::bedrock_model::{get_bedrock_base_model, strip_bedrock_routing_prefix};
use betterlite_core::cost::completion::lookup::NoHfConfig;
use betterlite_models::catalog::BundledCatalog;
use betterlite_models::full_model_metadata::error::ModelRecordError;
use betterlite_models::full_model_metadata::record::ModelInfo;
use betterlite_models::json_provider_registry::JSONProviderRegistry;
use betterlite_models::model_capability_predicates::CapabilityEnvironment;
use betterlite_models::model_catalog_keys::ModelCostKeys;
use betterlite_models::model_metadata_resolution::dynamic::NoDynamicMetadata;
use betterlite_models::model_metadata_resolution::error::ModelMetadataError;
use betterlite_models::model_metadata_resolution::hf_config::HfConfigClient;
use betterlite_models::model_metadata_resolution::names::{
    ModelCostMap, NameNormalizers, VertexModelSets,
};
use betterlite_models::model_metadata_resolution::{
    MetadataEnvironment, MetadataRequest, get_model_info_helper,
};
use betterlite_models::provider_defaults_a::policies::ProviderPolicies;
use betterlite_models::resolution::ResolutionContext;
use betterlite_models::source::derived::CatalogDerived;
use betterlite_models::source::{CatalogProvenance, CatalogSnapshot};
use futures_util::FutureExt as _;
use indexmap::IndexMap;
use serde::Deserialize;
use serde::de::IgnoredAny;
use serde_json::value::RawValue;
use std::future::{Future, ready};
use std::sync::{Arc, Mutex, PoisonError};

use crate::anthropic_dispatch::gateway::runtime::{
    AnthropicRuntime, CapabilityCatalogs, LiveCostMap,
};

pub(super) struct Catalogs<'call> {
    pub(super) runtime: &'call AnthropicRuntime,
    snapshot: Arc<CatalogSnapshot>,
    pub(super) cost: Arc<LiveCostMap>,
    source: Arc<RawCatalog>,
}

pub(super) fn catalogs(runtime: &AnthropicRuntime, snapshot: Arc<CatalogSnapshot>) -> Catalogs<'_> {
    let (cost, source) = (
        runtime.catalogs.model_cost(&snapshot),
        runtime.catalogs.current(&snapshot),
    );
    Catalogs {
        runtime,
        snapshot,
        cost,
        source,
    }
}

impl Catalogs<'_> {
    pub(super) fn sources(&self) -> CatalogSources<'_> {
        CatalogSources {
            patterns: &self.runtime.patterns,
            runtime: &self.source,
            packaged: &self.runtime.catalogs.packaged,
        }
    }

    pub(super) fn capability_environment<'call>(
        &'call self,
        resolution: &'call ResolutionContext<'call>,
        keys: &'call mut ModelCostKeys,
    ) -> CapabilityEnvironment<'call, NoDynamicMetadata, NoHfConfig> {
        CapabilityEnvironment {
            metadata: self.metadata(resolution),
            keys,
            dynamic: &NoDynamicMetadata,
            hf: &self.runtime.hf,
            provider_catalog: &self.runtime.provider_catalog,
            provider_generation: 0,
        }
    }

    pub(super) fn resolution(&self) -> ResolutionContext<'_> {
        let runtime = self.runtime;
        ResolutionContext {
            catalog: &self.snapshot.catalog,
            known_model_names: &runtime.known_model_names,
            custom_providers: &runtime.custom_providers,
            environment: &runtime.environment,
            registry: JSONProviderRegistry::load(),
            policies: ProviderPolicies::default(),
            globals: runtime.credentials.clone(),
        }
    }

    pub(super) fn metadata<'call>(
        &'call self,
        resolution: &'call ResolutionContext<'call>,
    ) -> MetadataEnvironment<'call> {
        MetadataEnvironment {
            model_cost: &self.cost.map.entries,
            vertex: &self.cost.map.vertex,
            generalizations: &self.snapshot.catalog.generalizations,
            resolution,
            normalizers: NameNormalizers {
                bedrock_base_model: get_bedrock_base_model,
                bedrock_routing_prefix: strip_bedrock_routing_prefix,
                mantle_region_split: split_region_prefix,
            },
        }
    }
}

// get_model_info(model, custom_llm_provider="bedrock"): the qualified name first, the provider match and the matched key
pub(crate) struct CatalogLookup<'call> {
    pub(crate) sources: CatalogSources<'call>,
    pub(crate) metadata: MetadataEnvironment<'call>,
    pub(crate) hf: &'call HfConfigClient<NoHfConfig>,
    pub(crate) keys: &'call Mutex<ModelCostKeys>,
}

#[derive(Debug, thiserror::Error)]
pub(crate) enum ModelInfoError {
    #[error(transparent)]
    Metadata(#[from] ModelMetadataError),
    #[error(transparent)]
    Record(#[from] ModelRecordError),
    #[error("the model metadata lookup for {model} waited on a live read")]
    Pending { model: String },
}

impl ModelInfoLookup for CatalogLookup<'_> {
    type Error = ModelInfoError;
    fn bedrock_model_info(
        &self,
        model: &str,
    ) -> impl Future<Output = Result<ModelInfo, Self::Error>> + Send {
        let request = MetadataRequest {
            model,
            custom_llm_provider: Some("bedrock"),
            api_base: None,
            api_key: None,
        };
        let mut keys = self.keys.lock().unwrap_or_else(PoisonError::into_inner);
        // Without live metadata or HF reads the helper finishes on its first poll.
        let found = get_model_info_helper(
            &request,
            &self.metadata,
            &mut keys,
            &NoDynamicMetadata,
            self.hf,
        )
        .now_or_never();
        drop(keys);
        ready(
            found
                .ok_or_else(|| ModelInfoError::Pending {
                    model: model.to_owned(),
                })
                .and_then(|raw| Ok(ModelInfo::parse(&raw?)?)),
        )
    }
}

impl From<Arc<CatalogSnapshot>> for CapabilityCatalogs {
    fn from(snapshot: Arc<CatalogSnapshot>) -> Self {
        Self {
            raw: CatalogDerived::default(),
            cost: CatalogDerived::default(),
            packaged: Arc::new(records(snapshot.cost_map.entries.iter())),
            packaged_snapshot: snapshot,
        }
    }
}

// A malformed candidate stops the lookup before a less specific name can match.
fn records<'map, Pairs, Raw>(pairs: Pairs) -> RawCatalog
where
    Pairs: Iterator<Item = (&'map String, &'map Raw)>,
    Raw: AsRef<RawValue> + 'map,
{
    pairs
        .map(|(model, raw)| {
            let record = serde_json::from_str(raw.as_ref().get())
                .unwrap_or(CatalogRecord::Malformed(IgnoredAny));
            (model.clone(), record)
        })
        .collect()
}

impl Default for CapabilityCatalogs {
    fn default() -> Self {
        let mut bundled = BundledCatalog::default();
        let snapshot = CatalogSnapshot::bundled(&mut bundled, CatalogProvenance::default());
        Self::from(Arc::new(snapshot))
    }
}

impl CapabilityCatalogs {
    #[must_use]
    pub fn current(&self, snapshot: &Arc<CatalogSnapshot>) -> Arc<RawCatalog> {
        self.raw.get(snapshot, |_loaded, _previous| {
            records(self.model_cost(snapshot).map.entries.iter())
        })
    }

    #[must_use]
    pub fn model_cost(&self, snapshot: &Arc<CatalogSnapshot>) -> Arc<LiveCostMap> {
        self.cost.get(snapshot, |loaded, _previous| {
            let entries = expand(loaded);
            let vertex = VertexModelSets::build(&entries);
            LiveCostMap {
                map: Arc::new(ModelCostMap { entries, vertex }),
                keys: Mutex::default(),
            }
        })
    }
}

// LiteLLM's _expand_model_aliases: each entry drops its aliases, then the aliases follow every canonical entry in listed order
fn expand(loaded: &CatalogSnapshot) -> IndexMap<String, Box<RawValue>> {
    let mut entries = loaded.cost_map.entries.clone();
    // _finalize_model_cost_map pops the generalization rules before the aliases expand
    entries.shift_remove("fallback_generalizations");
    let mut claims = Vec::new();
    for (index, (name, raw)) in entries.iter_mut().enumerate() {
        let Ok(Declared {
            aliases: Some(declared),
        }) = serde_json::from_str(raw.get())
        else {
            continue;
        };
        let listed: Vec<String> = serde_json::from_str(declared.get()).unwrap_or_default();
        // The catalog already gave a contested alias to its first claimant and kept literal entries.
        let owned = listed.into_iter().filter(|alias| {
            let owner = loaded.catalog.lookup.get(alias);
            owner.is_some_and(|canonical| canonical.as_ref() == name.as_str())
        });
        claims.extend(owned.map(|alias| (alias, index)));
        let stripped = serde_json::from_str::<IndexMap<String, &RawValue>>(raw.get()).and_then(
            |mut fields| {
                fields.shift_remove("aliases");
                serde_json::value::to_raw_value(&fields)
            },
        );
        if let Ok(record) = stripped {
            *raw = record;
        }
    }
    for (alias, owner) in claims {
        // A literal key the typed catalog leaves out, such as sample_spec, keeps its own entry.
        if !entries.contains_key(&alias)
            && let Some((_canonical, record)) = entries.get_index(owner)
        {
            let copy = record.clone();
            entries.insert(alias, copy);
        }
    }
    entries
}

#[derive(Deserialize)]
struct Declared<'raw> {
    #[serde(borrow)]
    aliases: Option<&'raw RawValue>,
}
