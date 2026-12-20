#![cfg(test)]

use std::collections::BTreeSet;
use std::sync::Arc;

use betterlite_redis::redis_client_reuse::breaker_gate::BreakerGate;
use rust_decimal::Decimal;

use super::support::{PLAIN, key};
use crate::central_auth_checks::input::CounterBatch as _;
use crate::spend_counter_batch::scope::SpendCounterScope;
use crate::test_support::{RecordingGate, dead_redis};

// the trait impl is what the stage wires, so a read for a bound admission key reaches the batch, and a released batch takes no more recorded values
#[tokio::test]
async fn counter_batch_trait_forwards_to_the_request_batch() {
    let gate = Arc::new(RecordingGate::default());
    let concrete: Arc<RecordingGate> = Arc::clone(&gate);
    let recording: Arc<dyn BreakerGate> = concrete;
    let cache = Arc::new(dead_redis(recording).await);
    let scope = SpendCounterScope::default();
    let _guard = scope.enter(Some(&cache), &BTreeSet::new());
    let token = key(PLAIN);

    scope.bind(&token, None);
    let bound = scope
        .read_spend_counter("spend:team:team-1")
        .await
        .expect("the batched read");
    assert!(bound.is_none(), "the dead cache has no value to return");
    assert_eq!(
        gate.calls(),
        vec!["async_batch_get_cache"],
        "binding the admission keys sent their read through the request batch"
    );

    scope.release();
    scope.record_spend_counter_value("spend:team:team-1", Decimal::new(5, 0));
    let closed = scope
        .read_spend_counter("spend:team:team-1")
        .await
        .expect("the closed read");
    assert!(
        closed.is_none(),
        "a released batch takes no more recorded values"
    );
}
