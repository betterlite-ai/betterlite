use std::sync::Arc;

use betterlite_core::api::interactions::utils::selection::InteractionsProvider;
use indexmap::IndexMap;

use super::super::interaction_configs;
use super::support::{StreamHarness, default_shared};

#[test]
fn pair_interaction_configs_builds_studio_and_vertex_over_one_shared_value() {
    let harness = StreamHarness::new(IndexMap::new());
    let shared = default_shared();
    let configs = interaction_configs(&shared, &harness.handles);
    assert_eq!(
        configs.studio.provider,
        InteractionsProvider::GoogleAiStudio
    );
    assert_eq!(configs.vertex.provider, InteractionsProvider::VertexAi);
    assert!(Arc::ptr_eq(&shared, &configs.studio.shared));
    assert!(Arc::ptr_eq(&shared, &configs.vertex.shared));
    assert_eq!(Arc::strong_count(&shared), 3);
    let studio = configs.for_provider(InteractionsProvider::GoogleAiStudio);
    let vertex = configs.for_provider(InteractionsProvider::VertexAi);
    assert!(Arc::ptr_eq(studio, &configs.studio));
    assert!(Arc::ptr_eq(vertex, &configs.vertex));
    assert!(Arc::ptr_eq(
        &configs.studio.stream.state,
        &harness.handles.state
    ));
    assert!(Arc::ptr_eq(
        &configs.studio.stream.callbacks,
        &harness.handles.callbacks
    ));
    assert!(Arc::ptr_eq(
        &configs.vertex.stream.state,
        &configs.studio.stream.state
    ));
    assert!(Arc::ptr_eq(
        &configs.vertex.stream.callbacks,
        &configs.studio.stream.callbacks
    ));
}
