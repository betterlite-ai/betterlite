#![cfg(test)]

use std::sync::Arc;

use betterlite_auth::auth_model_patterns::pattern::ProviderInference as _;
use betterlite_models::source::CatalogStore;

use super::view::ProviderCatalog;
use crate::routes::tests::snapshot_over;

#[test]
fn provider_catalog_follows_a_swapped_cost_map() {
    let store = Arc::new(CatalogStore::from(snapshot_over(
        r#"{"first-content-model": {"litellm_provider": "anthropic"}}"#,
    )));
    let provider = ProviderCatalog(Arc::clone(&store));
    let first = provider
        .identify("first-content-model")
        .expect("the first map names it");
    assert_eq!(first.provider, "anthropic");
    assert!(provider.identify("second-content-model").is_none());
    store.store(snapshot_over(
        r#"{"second-content-model": {"litellm_provider": "cohere"}}"#,
    ));
    let second = provider
        .identify("second-content-model")
        .expect("the new map names it");
    assert_eq!(second.provider, "cohere");
}
