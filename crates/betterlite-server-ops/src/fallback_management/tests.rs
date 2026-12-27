#![cfg(test)]

use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;

use betterlite_config::loader::ConfigLoader;
use betterlite_config::sections::settings::{Section, SettingsStore};
use betterlite_models::catalog::{ModelCatalog, UnknownFields};
use betterlite_models::source::{CatalogSnapshot, CatalogStore};

use super::{Kind, Service};

const CONFIG: &str =
    "router_settings:\n  fallbacks: [{\"anthropic/swapped-fallback-model\": [\"target-model\"]}]\n";

// a bare model group finds its provider-prefixed chain once the map the store holds names the provider
#[tokio::test]
async fn fallback_management_follows_a_swapped_cost_map() {
    let config = ConfigLoader {
        lookup: BTreeMap::new(),
    }
    .load(CONFIG)
    .unwrap();
    let store = Arc::new(CatalogStore::bundled());
    let models = BTreeSet::from([
        "swapped-fallback-model".to_owned(),
        "target-model".to_owned(),
    ]);
    let settings = SettingsStore::from(Section::RouterSettings);
    let service = Service::new(&config, settings, None, Some(models), Arc::clone(&store));
    let missing = service
        .get("swapped-fallback-model", Kind::General)
        .await
        .unwrap_err();
    assert_eq!(
        missing.to_string(),
        "No general fallbacks configured for model 'swapped-fallback-model'"
    );
    let swapped =
        r#"{"swapped-fallback-model": {"litellm_provider": "anthropic", "mode": "chat"}}"#;
    let catalog = ModelCatalog::parse(swapped.as_bytes(), UnknownFields::Reject).unwrap();
    store.store(Arc::new(CatalogSnapshot::from(Arc::new(catalog))));
    let reply = service
        .get("swapped-fallback-model", Kind::General)
        .await
        .unwrap();
    assert_eq!(reply.fallback_models, Some(vec!["target-model".to_owned()]));
}
