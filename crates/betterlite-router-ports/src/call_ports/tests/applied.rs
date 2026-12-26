use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use betterlite_sdk::call_setup::RequestMap;
use betterlite_sdk::router_completion::types::{RouterError, SyncAnswer, SyncAttempt};
use betterlite_sdk::router_single_calls::ports::BlockingFallbacks;

use super::support::{
    Absent, chat_request, fallback_run, fallbacks_with_retries, lock, two_deployments,
};
use crate::call_ports::fallbacks::BlockingFallbacksAdapter;
use crate::completion_ports::tests::applied::install_applied;
use crate::completion_ports::tests::support::server_error;

#[derive(Default)]
struct DownSync {
    seen: Mutex<Vec<RequestMap>>,
}

#[async_trait]
impl SyncAttempt for DownSync {
    async fn call(&self, request: RequestMap) -> Result<SyncAnswer, RouterError> {
        lock(&self.seen).push(request);
        Err(RouterError::from(server_error()))
    }
}

#[tokio::test]
async fn applied_num_retries_drive_the_blocking_walk_over_a_zero_constructor() {
    let router = two_deployments();
    install_applied(&router, &[("num_retries", "2")]);
    let adapter = BlockingFallbacksAdapter {
        source: Arc::new(router),
        config: fallbacks_with_retries(0),
    };
    assert_eq!(BlockingFallbacks::num_retries(&adapter), 2);
    let attempt = Arc::new(DownSync::default());
    let handed: Arc<dyn SyncAttempt> = Arc::<DownSync>::clone(&attempt);
    let run = fallback_run(chat_request("chat"), "null");
    let answer = BlockingFallbacks::run(&adapter, Box::new(run), handed).await;
    assert!(answer.is_err());
    assert_eq!(lock(&attempt.seen).len(), 3);
}

#[test]
fn applied_num_retries_without_a_router_keep_the_constructor_value() {
    let adapter = BlockingFallbacksAdapter {
        source: Arc::new(Absent),
        config: fallbacks_with_retries(0),
    };
    assert_eq!(BlockingFallbacks::num_retries(&adapter), 0);
}
