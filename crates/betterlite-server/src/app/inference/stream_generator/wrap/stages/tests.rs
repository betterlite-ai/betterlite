#![cfg(test)]

use std::sync::{Arc, Mutex};

use betterlite_logging::passthrough_stream_lifecycle::ports::DeferredStreamLogging as _;
use betterlite_logging::payload::response::served_texts;

use super::StageLog;
use crate::guardrails::callback_caps::errors::ProxyHookError;
use crate::guardrails::proxy_stream_wrapper::error::StreamWrapError;
use crate::guardrails::proxy_stream_wrapper::serve_log::{
    ParkedStreamLogging as _, discard_for_failure, fire,
};
use crate::pre_call::route_type::RouteType;
use crate::proxy_logging::deferred_stream::arming::StreamProducer;
use crate::proxy_logging::deferred_stream::tests::support::{
    Harness, RecordedQueue, flagged_job, lock,
};

#[test]
fn assembled_chat_block_preserves_served_text_and_bills_failure() {
    let request = Harness::with_cost(None);
    request.arm(
        StreamProducer::Native(Arc::<RecordedQueue>::clone(&request.queue)),
        RouteType::Responses,
        request.source(Vec::new(), &[]),
    );
    let log = StageLog {
        parking: &request.parking,
        pending: Mutex::new(None),
    };
    let reply = serde_json::from_str(
        r#"{"object":"chat.completion","usage":{"prompt_tokens":2,"completion_tokens":3,"total_tokens":5}}"#,
    ).unwrap();
    assert!(request.park(reply, Some(false)));
    let served = Some(vec![Some("partial".to_owned())]);
    log.record_served_texts(served.clone());
    let error = StreamWrapError::from(ProxyHookError::Http {
        status: 403,
        detail: "blocked".to_owned(),
    });
    assert!(discard_for_failure(Some(&log), &error));
    assert_eq!(served_texts(&lock(&request.parking.state)), served);
    assert!(!request.armed());
    assert!(request.call_detail("combined_usage_object").is_some());
}

#[tokio::test]
async fn native_job_is_claimed_at_fire_and_scheduled_at_flush() {
    let request = Harness::with_cost(None);
    request.arm(
        StreamProducer::Native(Arc::<RecordedQueue>::clone(&request.queue)),
        RouteType::AnthropicMessages,
        request.source(Vec::new(), &[]),
    );
    let log = StageLog {
        parking: &request.parking,
        pending: Mutex::new(None),
    };
    let ran = Arc::new(Mutex::new(false));
    request.parking.park(flagged_job(&ran));
    fire(Some(&log));
    assert!(!request.armed());
    assert!(request.parking.tasks.is_empty());
    assert!(lock(&request.queue.jobs).is_empty());
    log.flush();
    log.flush();
    request.drain().await;
    let job = lock(&request.queue.jobs).pop().unwrap();
    assert!(lock(&request.queue.jobs).is_empty());
    job.work.await;
    assert!(*lock(&ran));
}
