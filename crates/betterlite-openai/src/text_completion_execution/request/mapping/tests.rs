#![cfg(test)]

use std::collections::BTreeSet;

use betterlite_config::sections::drop_params::DeploymentDropPolicy;
use betterlite_models::source::CatalogStore;
use rstest::rstest;
use serde_json::Value;

use super::super::prepare;
use super::{Parameters, ProviderId, names};
use crate::openai_base_config::CatalogCapabilities;
use crate::text_completion_execution::http::headers::ScopedHeaders;

#[rstest]
#[case::unrelated(None)]
#[case::base_model(Some("gpt-4o-mini"))]
fn fireworks_resource_and_aliases(#[case] base_model: Option<&str>) {
    let store = CatalogStore::bundled();
    let snapshot = store.load();
    let parameters = Parameters {
        provider: ProviderId::FireworksAi,
        model: "gpt-4o",
        base_model,
        supported: Vec::new(),
        capabilities: &snapshot.catalog,
        catalog: &CatalogCapabilities {
            chat_models: BTreeSet::new(),
            text_models: BTreeSet::new(),
        },
        global_drop_params: false,
        defaults: DeploymentDropPolicy::default(),
    };
    let catalog = parameters.fireworks();
    assert!(catalog.contains_key("gpt-4o"));
    assert!(catalog.contains_key("fireworks_ai/accounts/fireworks/routers/firerouter"));
    assert_eq!(catalog.contains_key("gpt-4o-mini"), base_model.is_some());
}

#[tokio::test]
async fn model_specific_support() {
    let store = CatalogStore::bundled();
    let snapshot = store.load();
    let parameters = Parameters {
        provider: ProviderId::TextCompletionOpenai,
        model: "custom",
        base_model: None,
        supported: vec!["seed".to_owned(), "max_completion_tokens".to_owned()],
        capabilities: &snapshot.catalog,
        catalog: &CatalogCapabilities {
            chat_models: BTreeSet::new(),
            text_models: BTreeSet::new(),
        },
        global_drop_params: true,
        defaults: DeploymentDropPolicy::default(),
    };
    let input =
        serde_json::from_str(r#"{"temperature":0.5,"seed":0,"max_completion_tokens":2}"#).unwrap();
    let result = prepare(parameters, input, (&ScopedHeaders::default(), None))
        .await
        .unwrap()
        .params;
    assert_eq!(result.len(), 2);
    assert_eq!(result.get("seed"), Some(&Value::from(0_i64)));
    assert_eq!(
        result.get("max_completion_tokens"),
        Some(&Value::from(2_i64))
    );
}

#[rstest]
#[case::count("0,".repeat(256))]
#[case::bytes(format!(r#""{}","#, "a".repeat(0x0001_0001)))]
fn bounds_before_conversion(
    #[values("additional_drop_params", "allowed_openai_params")] key: &str,
    #[case] items: String,
) {
    let fields = serde_json::from_str(&format!(r#"{{"{key}":[{items}false]}}"#)).unwrap();
    let error = names(&fields, key).unwrap_err();
    assert_eq!(error.status, 400);
    assert!(error.message.contains(key));
}
