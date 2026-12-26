#![cfg(test)]

use std::sync::Arc;

use betterlite_models::catalog::{ModelCatalog, UnknownFields};
use betterlite_models::resolution::CatalogTables;
use betterlite_models::source::{CatalogSnapshot, CatalogStore};
use rstest::rstest;

use crate::pass_through_credentials::catalog_provider_resolver;

#[rstest]
#[case::a_bare_catalog_model("gpt-4o", None, Some("openai"))]
#[case::a_prefixed_vertex_model("vertex_ai/gemini-1.5-pro", None, Some("vertex_ai"))]
#[case::a_declared_provider("my-deployment", Some("anthropic"), Some("anthropic"))]
#[case::an_unknown_model_resolves_to_none("not-a-known-model", None, None)]
fn resolves_the_provider(
    #[case] model: &str,
    #[case] declared: Option<&str>,
    #[case] expected: Option<&str>,
) {
    let resolver = catalog_provider_resolver(CatalogTables::new(Arc::new(CatalogStore::bundled())));
    assert_eq!(resolver(model, declared).as_deref(), expected);
}

fn snapshot_over(json: &str) -> Arc<CatalogSnapshot> {
    let catalog = ModelCatalog::parse(json.as_bytes(), UnknownFields::Reject).unwrap();
    Arc::new(CatalogSnapshot::from(Arc::new(catalog)))
}

#[test]
fn provider_resolver_follows_a_swapped_cost_map() {
    let store = Arc::new(CatalogStore::from(snapshot_over(
        r#"{"first-model": {"litellm_provider": "anthropic"}}"#,
    )));
    let resolver = catalog_provider_resolver(CatalogTables::new(Arc::clone(&store)));
    assert_eq!(resolver("first-model", None).as_deref(), Some("anthropic"));
    assert_eq!(resolver("second-model", None), None);
    store.store(snapshot_over(
        r#"{"second-model": {"litellm_provider": "cohere"}}"#,
    ));
    assert_eq!(resolver("second-model", None).as_deref(), Some("cohere"));
    assert_eq!(resolver("first-model", None), None);
}
