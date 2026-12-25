use std::sync::Arc;

use betterlite_anthropic::anthropic_capability_catalog::CatalogSources;
use betterlite_bedrock::model_name_normalizers::name_normalizers;
use betterlite_context::anthropic_catalog_lookup::candidates::CandidatePatterns;
use betterlite_context::anthropic_catalog_lookup::{CatalogRecord, RawCatalog};
use betterlite_models::catalog::ModelCatalog;
use betterlite_models::model_metadata_resolution::MetadataEnvironment;
use betterlite_models::model_metadata_resolution::names::ModelCostMap;
use betterlite_models::resolution::ResolutionContext;
use betterlite_models::source::derived::CatalogDerived;
use betterlite_models::source::{CatalogSnapshot, CatalogStore};
use serde::de::IgnoredAny;

// the live cost map and the RawCatalog its Anthropic readers build from it once per swap; clones share both
#[derive(Clone, Default)]
pub struct LiveCatalog {
    pub store: Arc<CatalogStore>,
    pub raw: Arc<CatalogDerived<RawCatalog>>,
}

// what one call reads: the snapshot it loaded and the RawCatalog of that same snapshot
#[derive(Clone)]
pub struct LoadedCatalog {
    pub snapshot: Arc<CatalogSnapshot>,
    pub raw: Arc<RawCatalog>,
}

impl From<Arc<CatalogStore>> for LiveCatalog {
    fn from(store: Arc<CatalogStore>) -> Self {
        Self {
            store,
            raw: Arc::default(),
        }
    }
}

impl LiveCatalog {
    // the bundled cost map over a catalog the caller picks, for a runtime no server builds: the oracle helpers and the runtime tests
    #[must_use]
    pub fn bundled_map(catalog: Arc<ModelCatalog>) -> Self {
        let bundled = CatalogStore::bundled().load();
        let snapshot = CatalogSnapshot {
            catalog,
            ..CatalogSnapshot::clone(&bundled)
        };
        Self::from(Arc::new(CatalogStore::from(Arc::new(snapshot))))
    }

    #[must_use]
    pub fn load(&self) -> LoadedCatalog {
        let snapshot = self.store.load();
        let raw = self
            .raw
            .get(&snapshot, |loaded, _| raw_catalog(&loaded.cost_map));
        LoadedCatalog { snapshot, raw }
    }
}

impl LoadedCatalog {
    // the Anthropic catalog lookups read the live raw map as both the runtime and the packaged catalog, as litellm.model_cost is both
    #[must_use]
    pub fn sources<'call>(
        &'call self,
        patterns: &'call CandidatePatterns,
    ) -> CatalogSources<'call> {
        CatalogSources {
            patterns,
            runtime: &self.raw,
            packaged: &self.raw,
        }
    }

    // get_model_info's inputs over this snapshot's cost map and catalog, which the capability lookups read
    #[must_use]
    pub fn metadata<'call>(
        &'call self,
        resolution: &'call ResolutionContext<'call>,
    ) -> MetadataEnvironment<'call> {
        MetadataEnvironment {
            model_cost: &self.snapshot.cost_map.entries,
            vertex: &self.snapshot.cost_map.vertex,
            generalizations: &self.snapshot.catalog.generalizations,
            resolution,
            normalizers: name_normalizers(),
        }
    }
}

// litellm.model_cost's entries as the capability lookups read them; an entry that is no object of fields is malformed
fn raw_catalog(map: &ModelCostMap) -> RawCatalog {
    map.entries
        .iter()
        .map(|(name, entry)| {
            let record =
                serde_json::from_str(entry.get()).unwrap_or(CatalogRecord::Malformed(IgnoredAny));
            (name.clone(), record)
        })
        .collect()
}

pub(crate) mod tests;
