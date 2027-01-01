use betterlite_models::resolution::{ResolutionRequest, resolve};

use super::super::direct::DirectRerank;
use crate::routes::tests::{empty_config, snapshot_over, state_for};

fn rerank_provider(rerank: &DirectRerank, model: &str) -> Option<String> {
    let model_cost = rerank.model_cost.load();
    let request = ResolutionRequest {
        model,
        custom_llm_provider: None,
        api_base: None,
        api_key: None,
    };
    let resolved = resolve(&request, &rerank.resolution(&model_cost)).ok()?;
    Some(resolved.provider.slug().to_owned())
}

#[test]
fn direct_rerank_follows_a_swapped_cost_map() {
    let state = state_for(&empty_config());
    let rerank = DirectRerank::from_server(&state);
    let model = "rerank-model-only-the-new-map-lists";
    assert_eq!(rerank_provider(&rerank, model), None);
    state.shared.model_cost.store(snapshot_over(
        r#"{"rerank-model-only-the-new-map-lists": {"litellm_provider": "cohere"}}"#,
    ));
    assert_eq!(rerank_provider(&rerank, model).as_deref(), Some("cohere"));
}
