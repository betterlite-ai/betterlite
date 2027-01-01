use betterlite_core::api::rerank_provider_plan::plan::RerankIdentity as _;
use betterlite_models::resolution::ResolutionRequest;

use super::super::direct::DirectRerank;
use crate::routes::tests::{empty_config, snapshot_over, state_for};

async fn rerank_provider(rerank: &DirectRerank, model: &str) -> Option<String> {
    let request = ResolutionRequest {
        model,
        custom_llm_provider: None,
        api_base: None,
        api_key: None,
    };
    let resolved = rerank.identity.resolve(&request).await.ok()?;
    Some(resolved.provider.slug().to_owned())
}

#[tokio::test]
async fn direct_rerank_follows_a_swapped_cost_map() {
    let state = state_for(&empty_config());
    let rerank = DirectRerank::from_server(&state);
    let model = "rerank-model-only-the-new-map-lists";
    assert_eq!(rerank_provider(&rerank, model).await, None);
    state.shared.model_cost.store(snapshot_over(
        r#"{"rerank-model-only-the-new-map-lists": {"litellm_provider": "cohere"}}"#,
    ));
    assert_eq!(
        rerank_provider(&rerank, model).await.as_deref(),
        Some("cohere")
    );
}
