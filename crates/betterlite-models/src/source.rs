use std::sync::{Arc, PoisonError, RwLock};

use chrono::{DateTime, Utc};

use crate::catalog::{BundledCatalog, CatalogEntry, CatalogError, ModelCatalog};
use crate::entry::ModelFields;
use crate::metadata::MetadataFields;
use crate::model_metadata_resolution::names::ModelCostMap;
use crate::price_fields::PriceFields;
use crate::provider_defaults_a::policies::ModelSets;
use crate::provider_model_sets::ProviderModelSets;
use crate::source::derived::CatalogDerived;

pub mod derived;

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub enum SourceKind {
    #[default]
    Local,
    Remote,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub enum CatalogSource {
    Local,
    Remote { url: String },
}

impl CatalogSource {
    #[must_use]
    pub fn from_settings(local: bool, url: &str) -> Self {
        if local {
            return Self::Local;
        }
        Self::Remote {
            url: url.to_owned(),
        }
    }
}

#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct CatalogProvenance {
    pub kind: SourceKind,
    pub url: Option<String>,
    pub is_env_forced: bool,
    pub fallback_reason: Option<String>,
    pub loaded_at: Option<DateTime<Utc>>,
    pub source_revision: Option<String>,
    pub etag: Option<String>,
}

pub type CatalogClock = Arc<dyn Fn() -> DateTime<Utc> + Send + Sync>;

#[derive(Clone, Debug, Default)]
pub struct CatalogSnapshot {
    pub catalog: Arc<ModelCatalog>,
    // LiteLLM's raw litellm.model_cost entries, parsed from the same bytes as the catalog
    pub cost_map: Arc<ModelCostMap>,
    pub provenance: CatalogProvenance,
}

impl CatalogSnapshot {
    // BundledCatalog::get turns an asset error into an empty catalog without a revision, so the raw map stays empty too
    pub fn bundled<F>(bundled: &mut BundledCatalog<F>, provenance: CatalogProvenance) -> Self
    where
        F: Fn() -> Result<Vec<u8>, CatalogError>,
    {
        let catalog = bundled.get();
        let cost_map = if catalog.revision.is_some() {
            (bundled.asset)()
                .ok()
                .and_then(|bytes| ModelCostMap::parse(&bytes).ok())
                .unwrap_or_default()
        } else {
            ModelCostMap::default()
        };
        Self {
            catalog,
            cost_map: Arc::new(cost_map),
            provenance,
        }
    }
}

// a snapshot over a catalog alone, with no raw cost map and no provenance, for callers handed a fixed catalog
impl From<Arc<ModelCatalog>> for CatalogSnapshot {
    fn from(catalog: Arc<ModelCatalog>) -> Self {
        Self {
            catalog,
            cost_map: Arc::default(),
            provenance: CatalogProvenance::default(),
        }
    }
}

// Readers take the whole snapshot or the previous one; a replacement never leaves a mixed pair
#[derive(Debug, Default)]
pub struct CatalogStore {
    current: RwLock<Published>,
    sets: CatalogDerived<ModelSets>,
}

#[derive(Debug, Default)]
struct Published {
    snapshot: Arc<CatalogSnapshot>,
    publishers: Arc<ProviderModelSets>,
}

impl From<Arc<CatalogSnapshot>> for CatalogStore {
    fn from(snapshot: Arc<CatalogSnapshot>) -> Self {
        let store = Self::default();
        store.store(snapshot);
        store
    }
}

impl CatalogStore {
    // a store no reload reaches, over the bundled asset: the SDK sessions and the server's tests seed it
    #[must_use]
    pub fn bundled() -> Self {
        let snapshot =
            CatalogSnapshot::bundled(&mut BundledCatalog::default(), CatalogProvenance::default());
        Self::from(Arc::new(snapshot))
    }

    #[must_use]
    pub fn load(&self) -> Arc<CatalogSnapshot> {
        match self.current.read() {
            Ok(guard) => Arc::clone(&guard.snapshot),
            Err(poisoned) => Arc::clone(&poisoned.into_inner().snapshot),
        }
    }

    #[must_use]
    pub fn load_with_publishers(&self) -> (Arc<CatalogSnapshot>, Arc<ProviderModelSets>) {
        let current = self.current.read().unwrap_or_else(PoisonError::into_inner);
        (
            Arc::clone(&current.snapshot),
            Arc::clone(&current.publishers),
        )
    }

    #[must_use]
    pub fn model_sets(&self, snapshot: &Arc<CatalogSnapshot>) -> Arc<ModelSets> {
        self.sets.get(snapshot, |loaded, previous| {
            let mut sets = previous.cloned().unwrap_or_default();
            sets.add_known_models(&loaded.catalog);
            sets.add_known_models(&alias_rows(&loaded.catalog));
            sets
        })
    }

    // production code swaps the map only through CatalogService; a test swaps it here the way a reload does
    pub fn store(&self, snapshot: Arc<CatalogSnapshot>) {
        let mut current = self.current.write().unwrap_or_else(PoisonError::into_inner);
        // LiteLLM folds every adopted map, even when another reload precedes the next lookup.
        drop(self.model_sets(&snapshot));
        let publishers = Arc::make_mut(&mut current.publishers);
        publishers.add_known_models(&snapshot.catalog);
        publishers.add_known_models(&alias_rows(&snapshot.catalog));
        current.snapshot = snapshot;
    }
}

// LiteLLM expands each alias into a key of its own; a model set reads only its name, provider and mode
fn alias_rows(catalog: &ModelCatalog) -> ModelCatalog {
    let mut aliases = ModelCatalog::default();
    for (alias, canonical) in &catalog.lookup {
        if alias.as_str() != canonical.as_ref()
            && let Some(entry) = catalog.entries.get(canonical.as_ref())
        {
            let source = &entry.fields.metadata;
            let metadata = MetadataFields {
                litellm_provider: source.litellm_provider.clone(),
                mode: source.mode,
                ..MetadataFields::default()
            };
            let row = CatalogEntry {
                name: alias.clone(),
                fields: ModelFields {
                    metadata,
                    ..ModelFields::default()
                },
                prices: PriceFields::default(),
            };
            aliases.entries.insert(alias.clone(), row);
        }
    }
    aliases
}

mod tests;
