use std::sync::{Arc, Mutex, PoisonError};

use betterlite_core::cost::completion::lookup::LoadedLookup;
use betterlite_core::cost::completion::resolver::MetadataCacheKind as Cache;
use betterlite_core::cost::completion::tool_source::ToolReads;
use betterlite_models::price_lookup::{PriceLookup, PriceRecord, PricedModel};
use betterlite_models::provider_model_sets::ProviderModelSets;
use indexmap::IndexSet;
use jiff::tz::TimeZoneDatabase;

use super::CostService;

// A reload between the metadata request and the charge must not mix two sets of rates.
pub(crate) struct ChargeView<'call> {
    pub(crate) lookup: LoadedLookup<'call>,
    pub(crate) models: Arc<ProviderModelSets>,
    pub(crate) reads: Arc<ToolReads>,
    pub(crate) database: &'call TimeZoneDatabase,
}

impl<'call> ChargeView<'call> {
    pub(crate) fn load<Formulas, Client>(service: &'call CostService<Formulas, Client>) -> Self {
        let lookup = service.lookup.load();
        let models = service.models.get(&lookup.snapshot, |snapshot, previous| {
            let mut sets = previous.cloned().unwrap_or_default();
            sets.add_known_models(&snapshot.catalog);
            sets
        });
        Self {
            lookup,
            models,
            reads: Arc::new(ToolReads::default()),
            database: &service.database,
        }
    }
}

// PriceLookup's record-only method normally promotes a helper entry. Batch and other full-model calls must not.
pub(super) struct FullPrices<'lookup>(
    pub(super) &'lookup LoadedLookup<'lookup>,
    pub(super) Option<&'lookup Mutex<IndexSet<String>>>,
);
impl PriceLookup for FullPrices<'_> {
    fn effective_model_info(
        &self,
        model: &str,
        custom_llm_provider: Option<&str>,
    ) -> Option<PriceRecord> {
        self.read(model, custom_llm_provider).map(|row| row.record)
    }
    fn raw_cost_map_entry(&self, key: &str) -> Option<PriceRecord> {
        self.0.raw_cost_map_entry(key)
    }
    fn effective_priced_model(
        &self,
        model: &str,
        custom_llm_provider: Option<&str>,
    ) -> Option<PricedModel> {
        self.read(model, custom_llm_provider)
    }
}
impl FullPrices<'_> {
    fn read(&self, model: &str, provider: Option<&str>) -> Option<PricedModel> {
        if let Some(names) = self.1 {
            let mut repositories = names.lock().unwrap_or_else(PoisonError::into_inner);
            repositories.insert(model.to_owned());
        }
        self.0.priced(Cache::Full, model, provider)
    }
}
