use std::collections::VecDeque;
use std::sync::Arc;

use betterlite_config::sections::deployment_construction::RouterConstruction;
use betterlite_router::router_observations::counter::CounterSink as _;
use betterlite_sdk::router_call_contract::error::GenericError;
use betterlite_sdk::router_call_contract::{GenericCallExecutor as _, GenericOutcome};

use super::{CONFIG, SECOND, call, cooling, keys, load, stream_parts, target_for};
use crate::proxy_router::parts::RouterParts;
use crate::proxy_router::router::ProxyRouter;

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
