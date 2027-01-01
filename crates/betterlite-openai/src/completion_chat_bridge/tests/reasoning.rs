use std::sync::Arc;

use betterlite_models::catalog::{ModelCatalog, UnknownFields};
use betterlite_models::model_capability_predicates::CapabilityRequest;
use betterlite_models::model_metadata_resolution::names::ModelCostMap;
use rstest::rstest;

use crate::completion_chat_bridge::reasoning::{Capabilities, Reasoning};
use crate::reasoning_models::{ProviderResolution as _, ReasoningCapabilities as _};

fn azure<'catalog>(
    model: &'catalog str,
    catalog: &'catalog ModelCatalog,
    source: &'catalog ModelCostMap,
) -> Option<Reasoning<'catalog>> {
    Reasoning::azure(
        model,
        Capabilities {
            catalog,
            source: Some(source),
            index: Arc::default(),
        },
    )
}

const CATALOG: &[u8] = br#"{
    "azure/gpt-5.1": {
        "litellm_provider": "azure", "mode": "chat", "aliases": ["azure/chat-up"],
        "supports_reasoning": true, "default_reasoning_effort": "none",
        "supports_none_reasoning_effort": true, "supports_minimal_reasoning_effort": false,
        "supports_low_reasoning_effort": true, "supports_xhigh_reasoning_effort": false,
        "supports_function_calling": true, "supports_parallel_function_calling": false,
        "supports_tool_choice": true, "supports_response_schema": true
    },
    "gpt-5.1": {"litellm_provider": "openai", "mode": "chat", "supports_xhigh_reasoning_effort": true},
    "o3-mini": {"litellm_provider": "openai", "mode": "chat", "aliases": ["Custom-Mini"]}
}"#;

#[rstest]
#[case::reasoning("supports_reasoning", Some(true))]
#[case::none("supports_none_reasoning_effort", Some(true))]
#[case::minimal("supports_minimal_reasoning_effort", Some(false))]
#[case::low("supports_low_reasoning_effort", Some(true))]
#[case::xhigh("supports_xhigh_reasoning_effort", Some(false))]
#[case::functions("supports_function_calling", Some(true))]
#[case::parallel("supports_parallel_function_calling", Some(false))]
#[case::choice("supports_tool_choice", Some(true))]
#[case::schema("supports_response_schema", Some(true))]
#[case::absent("unspecified", None)]
#[tokio::test]
async fn catalog_flags_distinguish_absent_and_disabled(
    #[case] key: &str,
    #[case] expected: Option<bool>,
) {
    let source = ModelCostMap::parse(CATALOG).unwrap();
    let catalog = ModelCatalog::parse(CATALOG, UnknownFields::Reject).unwrap();
    let mut flags = &azure("gpt-5.1", &catalog, &source).unwrap().flags;
    let query = CapabilityRequest {
        model: "azure/gpt-5.1",
        custom_llm_provider: None,
    };
    assert_eq!(
        flags.supports_factory(&query, key).await,
        expected == Some(true)
    );
    assert_eq!(
        flags.is_explicitly_disabled_factory(&query, key).await,
        expected == Some(false)
    );
}

#[rstest]
#[case::canonical("azure/gpt-5.1")]
#[case::alias("azure/chat-up")]
#[case::mixed_alias("azure/Chat-Up")]
#[tokio::test]
async fn reasoning_defaults_and_schemas_follow_the_selected_model(#[case] model: &str) {
    let source = ModelCostMap::parse(CATALOG).unwrap();
    let catalog = ModelCatalog::parse(CATALOG, UnknownFields::Reject).unwrap();
    let mut flags = &azure("gpt-5.1", &catalog, &source).unwrap().flags;
    let mut query = CapabilityRequest {
        model,
        custom_llm_provider: None,
    };
    assert!(flags.catalogue_declares_default());
    let key = "default_reasoning_effort";
    let effort = flags.declared_value_factory(&query, key).await;
    assert_eq!(effort.as_deref(), Some("none"));
    assert_eq!(flags.declared_value_factory(&query, "other").await, None);
    assert!(flags.supports_response_schema(&query).await);
    query.model = "o3-mini";
    assert_eq!(flags.declared_value_factory(&query, key).await, None);
    assert!(!flags.supports_response_schema(&query).await);
    let resolved = flags.resolve_provider(query.model).unwrap();
    assert_eq!(resolved.provider, "openai");
    assert_eq!(resolved.model, query.model);
    assert_eq!(flags.resolve_provider("custom-MINI"), Some(resolved));
    assert_eq!(flags.resolve_provider("unknown"), None);
}

#[rstest]
#[case::exact("azure/gpt-5-PRO", true)]
#[case::last("azure/gpt-5-Pro", false)]
#[tokio::test]
async fn exact_keys_and_explicit_provider_flags_win(#[case] model: &str, #[case] disabled: bool) {
    let data = br#"{
        "azure/gpt-5-PRO": {"litellm_provider":"azure","supports_xhigh_reasoning_effort":false},
        "azure/gpt-5-pro": {"litellm_provider":"azure","supports_xhigh_reasoning_effort":true},
        "gpt-5-pro": {"litellm_provider":"openai","supports_xhigh_reasoning_effort":true}
    }"#;
    let source = ModelCostMap::parse(data).unwrap();
    let catalog = ModelCatalog::parse(data, UnknownFields::Reject).unwrap();
    let mut flags = &azure("gpt-5-PRO", &catalog, &source).unwrap().flags;
    let query = CapabilityRequest {
        model,
        custom_llm_provider: None,
    };
    let key = "supports_xhigh_reasoning_effort";
    assert_eq!(
        flags.is_explicitly_disabled_factory(&query, key).await,
        disabled
    );
    assert_eq!(flags.supports_factory(&query, key).await, !disabled);
}

#[test]
fn fixed_catalog_keeps_mixed_case_aliases() {
    let catalog = ModelCatalog::parse(CATALOG, UnknownFields::Reject).unwrap();
    let source = ModelCostMap::default();
    let mut flags = &azure("o3-mini", &catalog, &source).unwrap().flags;
    let canonical = flags.resolve_provider("o3-mini").unwrap();
    assert_eq!(flags.resolve_provider("custom-MINI"), Some(canonical));
}

#[test]
fn ordinary_deployments_skip_reasoning_mapping() {
    let source = ModelCostMap::parse(b"{}").unwrap();
    let catalog = ModelCatalog::parse(b"{}", UnknownFields::Reject).unwrap();
    assert!(azure("chat-up", &catalog, &source).is_none());
    assert!(azure("gpt-5-chat", &catalog, &source).is_none());
    let mut flags = &azure("o3-mini", &catalog, &source).unwrap().flags;
    assert!(!flags.catalogue_declares_default());
    assert_eq!(flags.resolve_provider("o3-mini"), None);
}

#[rstest]
#[case::wildcard("azure/gpt-5-unconstrained", true)]
#[case::mismatch("azure/gpt-5-other", false)]
#[case::missing_field("azure/gpt-5-missing", true)]
#[case::bare_azure("azure/gpt-5-bare", true)]
#[case::fine_tune("azure/ft:gpt-5-adapter:org:suffix:id", true)]
#[tokio::test]
async fn azure_requires_a_compatible_primary_entry(#[case] model: &str, #[case] enabled: bool) {
    let data = br#"{
        "azure/gpt-5-unconstrained": {"supports_xhigh_reasoning_effort":true},
        "gpt-5-other": {"litellm_provider":"openai","supports_xhigh_reasoning_effort":true},
        "azure/gpt-5-missing": {"litellm_provider":"azure"},
        "gpt-5-missing": {"litellm_provider":"openai","supports_xhigh_reasoning_effort":true},
        "azure/gpt-5-bare": {"litellm_provider":"openai","supports_xhigh_reasoning_effort":false},
        "gpt-5-bare": {"litellm_provider":"azure","supports_xhigh_reasoning_effort":true},
        "azure/ft:gpt-5-adapter": {"litellm_provider":"azure","supports_xhigh_reasoning_effort":true}
    }"#;
    let source = ModelCostMap::parse(data).unwrap();
    let catalog = ModelCatalog::parse(data, UnknownFields::Reject).unwrap();
    let mut flags = &azure(model, &catalog, &source).unwrap().flags;
    let request = CapabilityRequest {
        model,
        custom_llm_provider: Some("azure"),
    };
    assert_eq!(
        flags
            .supports_factory(&request, "supports_xhigh_reasoning_effort")
            .await,
        enabled
    );
}
