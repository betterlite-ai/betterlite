#![cfg(test)]

use super::{
    Flags, ModelCostMap, OpenAi, ProviderResolution as _, Query, ReasoningCapabilities as _,
    RequestMap,
};

#[tokio::test]
async fn capabilities_for_requested_model_fallback() {
    let selected = OpenAi.resolve_provider("o3-mini").unwrap();
    assert_eq!(selected.model, "o3-mini");
    assert_eq!(selected.provider, "openai");
    let query = Query {
        model: &selected.model,
        custom_llm_provider: Some(&selected.provider),
    };
    let empty = ModelCostMap::parse(b"{}").unwrap();
    let mut missing = Flags(&empty, RequestMap::new());
    assert!(!missing.catalogue_declares_default());
    assert!(!missing.supports_response_schema(&query).await);
    assert!(
        !missing
            .is_explicitly_disabled_factory(&query, "tools")
            .await
    );

    let data =
        r#"{"supports_response_schema":true,"tools":false,"default_reasoning_effort":"none"}"#;
    let catalogue = format!(r#"{{"o3-mini":{data}}}"#);
    let known = ModelCostMap::parse(catalogue.as_bytes()).unwrap();
    let mut flags = Flags(&known, serde_json::from_str(data).unwrap());
    assert!(flags.catalogue_declares_default());
    assert!(flags.supports_response_schema(&query).await);
    assert!(flags.is_explicitly_disabled_factory(&query, "tools").await);
    assert!(!flags.supports_factory(&query, "tools").await);
    let effort = flags
        .declared_value_factory(&query, "default_reasoning_effort")
        .await;
    assert_eq!(effort.as_deref(), Some("none"));
}
