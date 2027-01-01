use std::collections::VecDeque;
use std::sync::Arc;
use std::sync::atomic::Ordering;

use betterlite_config::sections::deployment_construction::RouterConstruction;
use betterlite_core::api::api_boundaries::ApiLimits;
use betterlite_router::router_observations::counter::CounterSink as _;
use betterlite_sdk::router_call_contract::error::GenericError;
use betterlite_sdk::router_call_contract::{GenericCallExecutor as _, GenericOutcome};
use rstest::rstest;

use super::{
    CONFIG, SECOND, call, cooling, generic_stream, keys, limited, load, stream_parts, target_for,
};
use crate::proxy_router::parts::RouterParts;
use crate::proxy_router::router::ProxyRouter;

#[rstest]
#[case::async_text("atext_completion")]
#[case::sync_text("text_completion")]
#[tokio::test]
async fn generic_attempts_text_projection(#[case] name: &str) {
    let item = br#""hello""#.to_vec();
    let (target, mut stream, source) =
        generic_stream(name, VecDeque::from([Ok(item.clone())])).await;
    assert_eq!(stream.next_chunk().await.unwrap(), Some(item));
    assert_eq!(target.counters.successes_for_minute(SECOND), 0);
    assert_eq!(stream.next_chunk().await.unwrap(), None);
    assert_eq!(source.history_reads.load(Ordering::Relaxed), 1);
    assert_eq!(target.counters.successes_for_minute(SECOND), 1);
    assert_eq!(target.counters.read(&keys(SECOND).tpm), Some(19));
}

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

#[rstest]
#[case::policy(r#"{"type":"response.failed","response":{"error":{"type":"invalid_request_error","code":"content_policy_violation","message":"blocked"}}}"#, true)]
#[case::policy_fallback(r#"{"type":"error","error":{"type":"invalid_request_error","code":"content_policy_violation","message":"blocked"}}"#, false)]
#[case::rate_limit(
    r#"{"type":"response.failed","response":{"error":{"code":"rate_limit_exceeded"}}}"#,
    true
)]
#[case::fallback(r#"{"type":"error","error":{"code":"rate_limit_exceeded"}}"#, false)]
#[case::unauthorized(
    r#"{"type":"error","error":{"code":"401","message":"invalid key"}}"#,
    true
)]
#[tokio::test]
async fn generic_attempts_content_policy(#[case] payload: &str, #[case] cooled: bool) {
    let mut parts = RouterParts::from_config(&load(CONFIG), false, RouterConstruction::default());
    let policy = serde_json::from_str(
        r#"{
        "ContentPolicyViolationErrorAllowedFails":0,
        "AuthenticationErrorAllowedFails":0,
        "RateLimitErrorAllowedFails":0,
        "ServiceUnavailableErrorAllowedFails":1
    }"#,
    )
    .unwrap();
    parts
        .entries
        .last_mut()
        .unwrap()
        .model_info
        .insert("allowed_fails_policy".to_owned(), policy);
    let event = payload.as_bytes().to_vec();
    let (source, _) = stream_parts::<GenericError>(VecDeque::from([Ok(event.clone())]));
    let mut target = target_for(Ok(GenericOutcome::Stream(source)));
    target.source = Arc::new(Arc::new(ProxyRouter::build(parts).unwrap()));
    let answer = target.call(call(SECOND, "aresponses")).await.unwrap();
    let GenericOutcome::Stream(mut stream) = answer else {
        panic!("missing Responses stream")
    };
    assert_eq!(stream.next_chunk().await.unwrap(), Some(event));
    if cooled {
        assert_eq!(cooling(&target).await, [SECOND]);
    } else {
        assert!(cooling(&target).await.is_empty());
    }
    assert_eq!(stream.next_chunk().await.unwrap(), None);
    assert_eq!(target.counters.failures_for_minute(SECOND), 1);
    assert_eq!(target.counters.successes_for_minute(SECOND), 0);
    assert_eq!(target.counters.read(&keys(SECOND).rpm), Some(1));
}

#[rstest]
#[case::async_text("atext_completion")]
#[case::sync_text("text_completion")]
#[tokio::test]
async fn generic_attempts_text_iteration(#[case] name: &str) {
    let items = VecDeque::from([Err(GenericError::from(limited().class))]);
    let (target, mut stream, _) = generic_stream(name, items).await;
    assert_eq!(
        stream.next_chunk().await.unwrap_err().class(),
        limited().class
    );
    assert_eq!(stream.next_chunk().await.unwrap(), None);
    assert_eq!(cooling(&target).await, [SECOND]);
    assert_eq!(target.counters.successes_for_minute(SECOND), 0);
    assert_eq!(target.counters.failures_for_minute(SECOND), 1);
    assert_eq!(target.counters.read(&keys(SECOND).rpm), Some(1));
}
