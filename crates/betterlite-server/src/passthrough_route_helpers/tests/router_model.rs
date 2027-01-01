use betterlite_router::model_catalog_lookup::error::LookupError;

use super::super::router_model::uses_router_model;
use super::support::json;
use crate::api::proxy_endpoint_support::ModelNameCatalog;
use crate::proxy_router::tests::{load_config, router_from_config};

struct BrokenCatalog;

impl ModelNameCatalog for BrokenCatalog {
    fn model_names(&self) -> Result<Vec<String>, LookupError> {
        Err(LookupError::InvalidRow { index: 0 })
    }
}

fn broken() -> &'static dyn ModelNameCatalog {
    &BrokenCatalog
}

#[test]
fn uses_router_model_answers_the_configured_groups_and_aliases() {
    let config = load_config();
    let router = router_from_config(&config, false);
    let snapshot = router.catalog_snapshot();
    let indexes = router.indexes_snapshot();
    let queries = router.catalog_queries(&snapshot, &indexes);
    let catalog: &dyn ModelNameCatalog = &queries.lookup;
    assert!(uses_router_model(
        &json(r#"{"model": "chat"}"#),
        Some(catalog)
    ));
    assert!(uses_router_model(
        &json(r#"{"model": "chat-alias"}"#),
        Some(catalog)
    ));
    assert!(!uses_router_model(
        &json(r#"{"model": "no-such-group"}"#),
        Some(catalog)
    ));
}

#[test]
fn uses_router_model_is_false_without_a_router_or_a_text_model() {
    assert!(!uses_router_model(&json(r#"{"model": "chat"}"#), None));
    assert!(!uses_router_model(&json(r#"{"model": 7}"#), Some(broken())));
    assert!(!uses_router_model(
        &json(r#"{"messages": []}"#),
        Some(broken())
    ));
}

#[test]
fn uses_router_model_is_false_when_the_lookup_fails() {
    assert!(!uses_router_model(
        &json(r#"{"model": "chat"}"#),
        Some(broken())
    ));
}
