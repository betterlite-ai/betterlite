use std::collections::VecDeque;
use std::sync::Arc;
use std::sync::atomic::Ordering;

use betterlite_config::sections::deployment_construction::RouterConstruction;
use betterlite_core::api::api_boundaries::ApiLimits;
use betterlite_router::router_observations::counter::CounterSink as _;
use betterlite_sdk::router_call_contract::error::GenericError;
use betterlite_sdk::router_call_contract::{GenericCallExecutor as _, GenericOutcome};
use rstest::rstest;

use super::{CONFIG, SECOND, call, cooling, generic_stream, keys, load, stream_parts, target_for};
use crate::proxy_router::parts::RouterParts;
use crate::proxy_router::router::ProxyRouter;

#[rstest]
#[case::exact(0)]
#[case::too_large(1)]
#[tokio::test]
async fn generic_attempts_event_bound(#[case] extra: usize) {
    let mut event =
        br#"{"type":"response.completed","response":{"usage":{"total_tokens":12}}}"#.to_vec();
    event.resize(
        ApiLimits::default()
            .max_event_bytes
            .checked_add(extra)
            .unwrap(),
        b' ',
    );
    let (target, mut stream, source) =
        generic_stream("aresponses", VecDeque::from([Ok(event.clone())])).await;
    assert_eq!(stream.next_chunk().await.unwrap(), Some(event));
    assert_eq!(source.history_reads.load(Ordering::Relaxed), extra);
    assert_eq!(stream.next_chunk().await.unwrap(), None);
    let failed = i64::try_from(extra).unwrap();
    assert_eq!(target.counters.failures_for_minute(SECOND), failed);
    assert_eq!(
        target.counters.successes_for_minute(SECOND),
        i64::from(extra == 0)
    );
    assert_eq!(
        target.counters.read(&keys(SECOND).tpm),
        (extra == 0).then_some(12)
    );
}

#[tokio::test]
async fn generic_attempts_content_policy() {
    let mut parts = RouterParts::from_config(&load(CONFIG), false, RouterConstruction::default());
    let policy = serde_json::from_str(r#"{"ContentPolicyViolationErrorAllowedFails":0}"#).unwrap();
    parts
        .entries
        .last_mut()
        .unwrap()
        .model_info
        .insert("allowed_fails_policy".to_owned(), policy);
    let event = br#"{"type":"response.failed","response":{"error":{"type":"invalid_request_error","code":"content_policy_violation","message":"blocked"}}}"#.to_vec();
    let (source, _) = stream_parts::<GenericError>(VecDeque::from([Ok(event.clone())]));
    let mut target = target_for(Ok(GenericOutcome::Stream(source)));
    target.source = Arc::new(Arc::new(ProxyRouter::build(parts).unwrap()));
    let answer = target.call(call(SECOND, "aresponses")).await.unwrap();
    let GenericOutcome::Stream(mut stream) = answer else {
        panic!("missing Responses stream")
    };
    assert_eq!(stream.next_chunk().await.unwrap(), Some(event));
    assert_eq!(cooling(&target).await, [SECOND]);
    assert_eq!(stream.next_chunk().await.unwrap(), None);
    assert_eq!(target.counters.failures_for_minute(SECOND), 1);
    assert_eq!(target.counters.successes_for_minute(SECOND), 0);
    assert_eq!(target.counters.read(&keys(SECOND).rpm), Some(1));
}
