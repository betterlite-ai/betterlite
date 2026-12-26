use std::sync::Arc;

use async_trait::async_trait;

use super::support::{
    FakeMessages, GROUP, Harness, MessagesAnswer, VIDEO, harness, json, lock, request, text,
};
use crate::call_setup::RequestMap;
use crate::call_wrapper::error::plain_error;
use crate::router_call_contract::error::GenericError;
use crate::router_call_contract::{GenericCallExecutor, GenericOutcome, GenericRequest};
use crate::router_completion::types::{FallbackRun, RouterError};
use crate::router_generic::ports::{GenericAttempt, GenericFallbacks};
use crate::router_generic::{ANTHROPIC_MESSAGES, RouterGeneric};

// B017's loop at num_retries 1: the provider fails the first attempt and answers the second
struct RetryOnce(Arc<FakeMessages>);

#[async_trait]
impl GenericFallbacks for RetryOnce {
    fn update(
        &self,
        _model: &str,
        _request: &mut RequestMap,
        _metadata_key: &str,
    ) -> Result<(), RouterError> {
        Ok(())
    }

    async fn run(
        &self,
        run: Box<FallbackRun>,
        attempt: Arc<dyn GenericAttempt>,
    ) -> Result<GenericOutcome, GenericError> {
        let Err(_) = attempt.call(run.request.clone()).await else {
            panic!("the first attempt answered");
        };
        *lock(&self.0.answer) = MessagesAnswer::Response(json(r#"{"id":"msg_2"}"#));
        attempt.call(run.request).await
    }
}

// one call through a router over the harness parts with the fake executor registered under call_type
async fn call_registered(call_type: &str) -> Harness {
    let test_harness = harness();
    let executor_source = Arc::clone(&test_harness.fakes.executor);
    let executor: Arc<dyn GenericCallExecutor> = executor_source;
    let registered = vec![(String::from(call_type), executor)];
    let router = RouterGeneric::new(test_harness.parts.clone(), registered).unwrap();
    let outcome = router
        .generic_call(GenericRequest {
            call_type: String::from(call_type),
            args: request(&[("model", text(GROUP))]),
            logging: None,
            caller: None,
        })
        .await;
    let Ok(GenericOutcome::Json(_)) = outcome else {
        panic!("the {call_type} call did not answer the executor's JSON");
    };
    test_harness
}

fn begins(test_harness: &Harness) -> Vec<String> {
    lock(&test_harness.fakes.compaction.log.begins).clone()
}

fn armed(test_harness: &Harness) -> Vec<usize> {
    lock(&test_harness.fakes.compaction.log.armed).clone()
}

fn compacted(test_harness: &Harness) -> Vec<usize> {
    lock(&test_harness.fakes.compaction.log.compacted).clone()
}

#[tokio::test]
async fn compaction_begins_once_per_call() {
    let test_harness = harness();
    let mut parts = test_harness.parts.clone();
    parts.fallbacks = Arc::new(RetryOnce(Arc::clone(&test_harness.fakes.messages)));
    let router = RouterGeneric::new(parts, Vec::new()).unwrap();
    *lock(&test_harness.fakes.messages.answer) = MessagesAnswer::Error(plain_error("down"));
    let outcome = router
        .anthropic_messages(request(&[
            ("model", text(GROUP)),
            ("messages", json(r#"[{"role":"user","content":"hi"}]"#)),
            ("num_retries", json("1")),
        ]))
        .await;
    let Ok(GenericOutcome::Json(body)) = outcome else {
        panic!("the retried messages call did not answer");
    };
    assert_eq!(body, json(r#"{"id":"msg_2"}"#));
    assert_eq!(lock(&test_harness.fakes.messages.inputs).len(), 2);
    assert_eq!(
        begins(&test_harness),
        vec![String::from(ANTHROPIC_MESSAGES)]
    );
    assert_eq!(armed(&test_harness), vec![0, 0]);
    assert_eq!(compacted(&test_harness), vec![0, 0]);
    assert_eq!(*lock(&test_harness.fakes.routing.handles), vec![true, true]);
}

#[tokio::test]
async fn compaction_names_the_responses_surface() {
    let test_harness = call_registered("aresponses").await;
    assert_eq!(begins(&test_harness), vec![String::from("aresponses")]);
    assert_eq!(armed(&test_harness), vec![0]);
    assert_eq!(compacted(&test_harness), vec![0]);
}

// the adapter answers its unarmed handle for a name with no surface; the router only names the call type
#[tokio::test]
async fn compaction_leaves_other_call_types_unarmed() {
    let test_harness = call_registered("avideo_generation").await;
    assert_eq!(
        begins(&test_harness),
        vec![String::from("avideo_generation")]
    );
    assert_eq!(compacted(&test_harness), vec![0]);
    assert_eq!(*lock(&test_harness.fakes.routing.handles), vec![true]);
}

#[tokio::test]
async fn compaction_skips_the_blocking_selection() {
    let test_harness = harness();
    let executor_source = Arc::clone(&test_harness.fakes.executor);
    let executor: Arc<dyn GenericCallExecutor> = executor_source;
    let outcome = test_harness
        .router
        .generic_call_blocking(VIDEO, executor, request(&[("model", text(GROUP))]))
        .await;
    let Ok(GenericOutcome::Json(_)) = outcome else {
        panic!("the blocking call did not answer the executor's JSON");
    };
    assert_eq!(*lock(&test_harness.fakes.routing.handles), vec![false]);
    assert!(begins(&test_harness).is_empty());
    assert!(armed(&test_harness).is_empty());
}
