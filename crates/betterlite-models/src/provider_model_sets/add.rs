use std::collections::BTreeMap;

use crate::catalog::ModelCatalog;
use crate::entry::ProviderProjection;
use crate::identity::provider_id::ProviderId;

use super::ProviderModelSets;
use super::by_provider;
use super::provider;

impl ProviderModelSets {
    pub fn add_known_models(&mut self, catalog: &ModelCatalog) {
        for entry in catalog.entries.values() {
            self.add_entry(&entry.name, entry.fields.provider_projection());
        }
        self.models_by_provider = by_provider::build(&self.sets);
    }

    // models_by_provider keyed by the provider ids the listings enumerate; a key no ProviderId names is left out
    #[must_use]
    pub fn by_provider_id(&self) -> BTreeMap<ProviderId, Vec<String>> {
        self.models_by_provider
            .iter()
            .filter_map(|(name, models)| {
                let provider = name.parse::<ProviderId>().ok()?;
                Some((provider, models.iter().cloned().collect()))
            })
            .collect()
    }

    fn add_entry(&mut self, key: &str, provider: ProviderProjection<'_>) {
        let Some(set) = provider::set_for(provider.litellm_provider, provider.mode) else {
            return;
        };
        let Some(name) = provider::name_for(set, key) else {
            return;
        };
        self.sets.entry(set).or_default().insert(name);
    }
}
