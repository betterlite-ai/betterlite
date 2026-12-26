#![cfg(test)]

use betterlite_models::resolution::{ResolutionRequest, resolve};

use super::Transport;
use crate::routes::tests::{empty_config, snapshot_over, state_for};

fn provider_of(transport: &Transport, model: &str) -> Option<String> {
    let model_cost = transport.model_cost.load();
    let request = ResolutionRequest {
        model,
        custom_llm_provider: None,
        api_base: None,
        api_key: None,
    };
    let resolved = resolve(&request, &transport.resolution(&model_cost)).ok()?;
    Some(resolved.provider.slug().to_owned())
}

#[test]
fn transport_follows_a_swapped_cost_map() {
    let state = state_for(&empty_config());
    let transport = Transport::build(&state, 600.0_f64);
    let model = "realtime-model-only-the-new-map-lists";
    assert_eq!(provider_of(&transport, model), None);
    state.shared.model_cost.store(snapshot_over(
        r#"{"realtime-model-only-the-new-map-lists": {"litellm_provider": "anthropic"}}"#,
    ));
    assert_eq!(provider_of(&transport, model).as_deref(), Some("anthropic"));
}
