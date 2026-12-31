#![cfg(test)]

use std::sync::Arc;
use std::time::Instant;

use betterlite_sdk::call_wrapper::target::CallTarget as _;
use betterlite_server_ops::policy_catalog_routes::sdk::ports::Runtime as SdkRuntime;
use indexmap::IndexMap;
use tokio::task::JoinSet;

use crate::app::inference::route_ports::{RerankTarget, rerank_target};
use crate::routes::tests::{empty_config, state_for};
use crate::state::ServerState;

async fn empty_target() -> (Arc<ServerState>, RerankTarget) {
    let mut loading = JoinSet::new();
    loading.spawn_blocking(empty_config);
    let state = state_for(&loading.join_next().await.unwrap().unwrap());
    let start = Instant::now();
    let target = rerank_target(&state, Arc::new(SdkRuntime { start })).unwrap();
    (state, target)
}

#[tokio::test]
async fn rerank_retry_requires_query() {
    let (_state, target) = empty_target().await;
    let body = r#"{"model":"hosted_vllm/primary-rerank","documents":["a"]}"#;
    let request = serde_json::from_str(body).unwrap();
    let error = target.retry(request, None).await.unwrap_err();
    assert!(error.to_string().contains("query"), "{error}");
    let empty = IndexMap::new();
    assert!(target.cache_attempt(&empty, None, "m").await.is_none());
    assert!(target.cache.get().is_none());
}

#[tokio::test]
async fn rerank_targets_share_cache() {
    let (state, target) = empty_target().await;
    assert!(Arc::ptr_eq(&target.cache, &state.shared.chat_calls.1));
}
