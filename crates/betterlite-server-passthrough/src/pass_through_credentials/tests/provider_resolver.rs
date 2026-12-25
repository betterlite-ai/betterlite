#![cfg(test)]

use betterlite_models::catalog::BundledCatalog;
use betterlite_models::resolution::CatalogTables;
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
    let resolver = catalog_provider_resolver(CatalogTables::new(BundledCatalog::default().get()));
    assert_eq!(resolver(model, declared).as_deref(), expected);
}
