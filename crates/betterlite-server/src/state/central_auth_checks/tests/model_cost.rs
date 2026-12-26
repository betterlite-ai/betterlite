use tokio_util::task::TaskTracker;

use crate::routes::tests::{empty_config, snapshot_over, state_for};

#[tokio::test]
async fn central_auth_checks_follows_a_swapped_cost_map() {
    let state = state_for(&empty_config());
    let ports = state
        .virtual_key_auth
        .central_ports
        .install(&state, || None, &TaskTracker::new())
        .expect("the shared ports build without a database");
    let provider = &ports.collaborators.provider;
    let model = "checked-model-only-the-new-map-lists";
    assert!(provider.identify(model).is_none());
    state.shared.model_cost.store(snapshot_over(
        r#"{"checked-model-only-the-new-map-lists": {"litellm_provider": "anthropic"}}"#,
    ));
    let identified = provider
        .identify(model)
        .expect("the swapped map names the model");
    assert_eq!(identified.provider, "anthropic");
}
