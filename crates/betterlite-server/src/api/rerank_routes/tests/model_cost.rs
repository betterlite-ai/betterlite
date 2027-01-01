use std::sync::Arc;

use betterlite_core::api::rerank_provider_plan::plan::RerankIdentity as _;
use betterlite_models::resolution::ResolutionRequest;

use super::super::direct::DirectRerank;
use super::super::live_identity::LiveIdentity;
use crate::routes::tests::{empty_config, snapshot_over, state_for};

const NEW_MODEL: &str = "rerank-model-only-the-new-map-lists";
const NEW_MAP: &str = r#"{"rerank-model-only-the-new-map-lists": {"litellm_provider": "cohere"}}"#;

// the identity one arerank call builds: the cost map it starts with and the shared tables
fn call_identity(rerank: &DirectRerank) -> LiveIdentity {
    LiveIdentity {
        snapshot: rerank.tables.model_cost.load(),
        tables: Arc::clone(&rerank.tables),
    }
}

async fn rerank_provider(identity: &LiveIdentity, model: &str) -> Option<String> {
    let request = ResolutionRequest {
        model,
        custom_llm_provider: None,
        api_base: None,
        api_key: None,
    };
    let resolved = identity.resolve(&request).await.ok()?;
    Some(resolved.provider.slug().to_owned())
}

#[tokio::test]
async fn direct_rerank_follows_a_swapped_cost_map() {
    let state = state_for(&empty_config());
    let rerank = DirectRerank::from_server(&state);
    let before = call_identity(&rerank);
    assert_eq!(rerank_provider(&before, NEW_MODEL).await, None);
    state.shared.model_cost.store(snapshot_over(NEW_MAP));
    let after = call_identity(&rerank);
    assert_eq!(
        rerank_provider(&after, NEW_MODEL).await.as_deref(),
        Some("cohere")
    );
}

// a reload between attribution and preparation must not change what the second pass resolves
#[tokio::test]
async fn direct_rerank_keeps_the_cost_map_its_call_started_with() {
    let state = state_for(&empty_config());
    state.shared.model_cost.store(snapshot_over(NEW_MAP));
    let rerank = DirectRerank::from_server(&state);
    let identity = call_identity(&rerank);
    assert_eq!(
        rerank_provider(&identity, NEW_MODEL).await.as_deref(),
        Some("cohere")
    );
    state.shared.model_cost.store(snapshot_over("{}"));
    assert_eq!(
        rerank_provider(&identity, NEW_MODEL).await.as_deref(),
        Some("cohere")
    );
    assert_eq!(
        rerank_provider(&call_identity(&rerank), NEW_MODEL).await,
        None
    );
}
