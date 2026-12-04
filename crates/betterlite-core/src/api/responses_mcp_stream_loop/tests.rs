#![cfg(test)]

use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

use crate::api::api_boundaries::ApiLimitError;
use rstest::rstest;
use serde::Deserialize;

use super::error::LoopError;
use super::execution::run_tools;
use super::followup::followup;
use super::{ResponsesMcpStreamLoop as StreamLoop, SequencedEvent};
use crate::api::response_id_traversal::response_id::transcode;
use crate::api::responses_mcp_events::event::{EventField, McpEventKind, StreamEvent};
use crate::api::responses_mcp_results::McpToolResult;
use crate::api::responses_mcp_stream_round::step::RoundStep;
use crate::api::responses_stream_hooks::events::nested_response;
use betterlite_models::decisions::Json;
use betterlite_openai::api::responses_objects::ResponseOutputItem;

#[path = "fixtures/executor.rs"]
mod executor;
#[path = "fixtures/script.rs"]
mod fixtures;
use fixtures::{Script, collect};

#[tokio::test]
async fn tool_round_followup() {
    let script = Arc::new(Script::default());
    let mut service = fixtures::service(Arc::clone(&script), 2);
    let events = collect(&mut service, usize::MAX).await;
    assert_composed_stream(&events);
    assert_eq!(script.executed.lock().unwrap().len(), 2);
    let requests = script.requests.lock().unwrap().clone();
    assert_eq!(requests.len(), 2);
    assert!(
        serde_json::to_string(&requests)
            .unwrap()
            .contains("reasoning")
    );
    assert!(
        requests
            .iter()
            .all(|request| !request.contains_key("tool_choice") && request.contains_key("tools"))
    );
    let final_event = events.last().unwrap();
    assert_eq!(
        final_event.output_types,
        ["reasoning", "mcp_call", "reasoning", "mcp_call"]
    );
}

#[rstest]
#[case::tool_failure(true, false, 0)]
#[case::followup_failure(false, true, 1)]
#[tokio::test]
async fn streamed_tool_error(
    #[case] tool_failure: bool,
    #[case] followup_failure: bool,
    #[case] errors: usize,
) {
    let script = Arc::new(Script::default());
    script.tool_failure.store(tool_failure, Ordering::SeqCst);
    script
        .followup_failure
        .store(followup_failure, Ordering::SeqCst);
    let mut service = fixtures::service(Arc::clone(&script), 1);
    let events = collect(&mut service, usize::MAX).await;
    assert_eq!(
        events.iter().filter(|event| event.kind == "error").count(),
        errors
    );
    assert_eq!(script.requests.lock().unwrap().len(), 1);
    assert!(service.next().await.unwrap().is_none());
    let logs = script.logs.lock().unwrap().clone();
    assert!(logs.iter().any(|entry| entry.message.starts_with("Error")));
}

#[rstest]
#[case::below(4, false)]
#[case::at(5, true)]
#[case::above(6, true)]
#[tokio::test]
async fn iteration_limit(#[case] rounds: usize, #[case] capped: bool) {
    let script = Arc::new(Script::default());
    let mut service = fixtures::service(Arc::clone(&script), rounds);
    let events = collect(&mut service, usize::MAX).await;
    assert_eq!(events.last().unwrap().kind, "response.completed");
    let requests = script.requests.lock().unwrap().clone();
    assert_eq!(requests.len(), rounds);
    assert_eq!(!requests.last().unwrap().contains_key("tools"), capped);
    let logs = script.logs.lock().unwrap().clone();
    let warnings = logs
        .iter()
        .filter(|entry| {
            entry
                .message
                .starts_with("MCP auto-execute hit MAX_MCP_TOOL_CALL_ROUNDS=5;")
        })
        .count();
    assert_eq!(warnings, rounds.saturating_sub(4));
}

#[tokio::test]
async fn client_cancel_tool_round() {
    let script = Arc::new(Script::default());
    script.block.store(true, Ordering::SeqCst);
    let mut service = fixtures::service(Arc::clone(&script), 1);
    let cancellation = service.input.cancellation.clone();
    let pending = service.next();
    let cancel = async {
        script.started.notified().await;
        cancellation.cancel();
    };
    let (result, ()) = tokio::join!(pending, cancel);
    assert!(matches!(result, Err(LoopError::Cancelled)));
    assert_eq!(script.active.load(Ordering::SeqCst), 0);
    assert!(script.requests.lock().unwrap().is_empty());
    assert!(service.next().await.unwrap().is_none());
}

#[rstest]
#[case::equal(3, 3, 4)]
#[case::older(3, 1, 4)]
#[case::newer(3, 5, 5)]
#[case::zero(0, 0, 0)]
#[case::negative(0, -1, -1)]
fn sequence_repair(#[case] last: i64, #[case] sequence: i64, #[case] expected: i64) {
    let mut service = fixtures::service(Arc::new(Script::default()), 1);
    service.input.round.last_sequence_number = last;
    let event = serde_json::from_str(&format!(
        r#"{{"type":"extension","sequence_number":{sequence}}}"#
    ))
    .unwrap();
    let result = service.emit(&event).unwrap();
    let wire: SequencedEvent = transcode(&result.event).unwrap();
    assert_eq!(wire.sequence_number, Some(expected));
    assert_eq!(service.input.round.last_sequence_number, expected.max(0));
    let unnumbered = serde_json::from_str(r#"{"type":"extension"}"#).unwrap();
    let unnumbered_result = service.emit(&unnumbered).unwrap();
    let unchanged: SequencedEvent = transcode(&unnumbered_result.event).unwrap();
    assert_eq!(unchanged.sequence_number, None);
}

#[tokio::test]
async fn nonstreaming_followup_ends() {
    let script = Arc::new(Script::default());
    script.complete.store(true, Ordering::SeqCst);
    let mut service = fixtures::service(Arc::clone(&script), 1);
    let events = collect(&mut service, usize::MAX).await;
    assert_eq!(events.last().unwrap().kind, "error");
    assert_eq!(script.requests.lock().unwrap().len(), 1);
    assert!(service.next().await.unwrap().is_none());
}

#[rstest]
#[case::no_response(false)]
#[case::stale_results(true)]
#[tokio::test]
async fn no_followup_for_stale_results(#[case] collected: bool) {
    let script = Arc::new(Script::default());
    let mut service = fixtures::service(Arc::clone(&script), 1);
    if collected {
        service.input.round.next_step().await.unwrap();
    }
    service.input.round.tool_results_for_response = false;
    assert!(matches!(
        followup(&mut service).await.unwrap(),
        RoundStep::Finished
    ));
    assert!(script.requests.lock().unwrap().is_empty());
    assert!(service.input.round.base_iterator.is_none());
}

#[tokio::test]
async fn initial_failure_is_emitted_once() {
    let script = Arc::new(Script::default());
    script.followup_failure.store(true, Ordering::SeqCst);
    let mut service = fixtures::service(Arc::clone(&script), 1);
    service.input.round.base_iterator = None;
    let mut discovery_event = StreamEvent::new(McpEventKind::ListToolsInProgress, 1, 0);
    discovery_event
        .fields
        .insert(String::from("item_id"), EventField::from("discovery"));
    service
        .input
        .round
        .mcp_discovery_events
        .push_back(discovery_event);
    let discovery = service.next().await.unwrap().unwrap();
    let first: SequencedEvent = transcode(&discovery.event).unwrap();
    assert_eq!(
        first.payload.get("type"),
        Some(&Json::Text(String::from(
            "response.mcp_list_tools.in_progress"
        )))
    );
    let result = service.next().await.unwrap().unwrap();
    let wire: SequencedEvent = transcode(&result.event).unwrap();
    let expected: Json = serde_json::from_str(r#"{"type":"mcp_gateway_error","code":"503","param":null,"message":"provider unavailable"}"#).unwrap();
    assert_eq!(wire.payload.get("error"), Some(&expected));
    assert_eq!(wire.sequence_number, Some(2));
    assert_eq!(script.requests.lock().unwrap().len(), 1);
    assert!(service.next().await.unwrap().is_none());
}

#[tokio::test(start_paused = true)]
async fn timeout_drops_inflight_tool() {
    let script = Arc::new(Script::default());
    script.block.store(true, Ordering::SeqCst);
    let mut service = fixtures::service(Arc::clone(&script), 1);
    assert!(matches!(service.next().await, Err(LoopError::Timeout(_))));
    assert_eq!(script.active.load(Ordering::SeqCst), 0);
    assert!(service.next().await.unwrap().is_none());
}

#[tokio::test]
async fn limits_bound_queues_and_events() {
    let mut service = fixtures::service(Arc::new(Script::default()), 1);
    service.input.limits.max_json_bytes = 2;
    service.check_bytes(2).unwrap();
    assert!(matches!(service.check_bytes(1), Err(LoopError::Limit(_))));
    service.input.limits.max_json_bytes = usize::MAX;
    service.input.limits.max_items = 5;
    assert!(matches!(service.next().await, Err(LoopError::Limit(_))));
    let mut bounded = fixtures::service(Arc::new(Script::default()), 1);
    bounded.input.limits.max_event_bytes = 0;
    assert!(matches!(bounded.next().await, Err(LoopError::Limit(_))));
    let mut rejected = fixtures::service(Arc::new(Script::default()), 1).input;
    rejected.limits.max_json_bytes = 0;
    assert!(matches!(
        StreamLoop::new(rejected),
        Err(LoopError::Limit(_))
    ));
}

#[rstest]
#[case::named(
    r#"{"type":"function_call","name":"weather","call_id":"call","arguments":""}"#,
    6
)]
#[case::missing_arguments(r#"{"type":"function_call","name":"weather","call_id":"call"}"#, 6)]
#[case::missing_name(r#"{"type":"function_call","call_id":"call"}"#, 2)]
#[case::missing_id(r#"{"type":"function_call","name":"weather"}"#, 2)]
#[case::empty_name(r#"{"type":"function_call","name":"","call_id":"call"}"#, 2)]
#[case::empty_id(r#"{"type":"function_call","name":"weather","call_id":""}"#, 2)]
#[tokio::test]
async fn orphan_event_shapes(#[case] fields: &str, #[case] count: usize) {
    let script = Arc::new(Script::default());
    *script.results.lock().unwrap() = Some(vec![McpToolResult {
        tool_call_id: Some(String::from("other")),
        name: None,
        result: String::from("orphan"),
    }]);
    let mut service = fixtures::service(script, 1);
    let mut response = nested_response(&fixtures::completion(true))
        .unwrap()
        .clone();
    response.output = vec![ResponseOutputItem::Unknown(
        serde_json::from_str(fields).unwrap(),
    )];
    run_tools(&mut service, &response).await.unwrap();
    assert_eq!(service.events.len(), count);
    if count == 6 {
        let progress: SequencedEvent = transcode(&service.events[1]).unwrap();
        assert_eq!(progress.sequence_number, Some(2));
    }
    let done: SequencedEvent = transcode(service.events.back().unwrap()).unwrap();
    let expected: Json = serde_json::from_str(r#"{"type":"mcp_call","id":"mcp_12345678","name":"unknown","arguments":"{}","approval_request_id":"mcpr_12345678","output":"orphan","status":"completed","server_label":"litellm","error":null}"#).unwrap();
    assert_eq!(done.payload.get("item"), Some(&expected));
}

#[tokio::test]
async fn generation_failure_keeps_followup() {
    let script = Arc::new(Script::default());
    let mut service = fixtures::service(Arc::clone(&script), 1);
    let mut response = nested_response(&fixtures::completion(true))
        .unwrap()
        .clone();
    response.output = vec![ResponseOutputItem::Unknown(
        serde_json::from_str(
            r#"{"type":"function_call","name":"weather","call_id":"call","arguments":{}}"#,
        )
        .unwrap(),
    )];
    run_tools(&mut service, &response).await.unwrap();
    assert!(service.input.round.tool_results.is_empty());
    assert!(service.input.round.tool_results_for_response);
    assert!(script.requests.lock().unwrap().is_empty());
    assert_eq!(script.logs.lock().unwrap().len(), 2);
}

#[tokio::test]
async fn native_executor() {
    let mut service = fixtures::service(Arc::new(Script::default()), 1);
    service.input.executor = Arc::new(executor::executor());
    service.next().await.unwrap().unwrap();
    assert_eq!(
        service.input.round.tool_results.first().unwrap().result,
        "native"
    );
}

#[derive(Deserialize)]
struct CallIdentity {
    item_id: Option<String>,
    item: Option<CallItemId>,
}
#[derive(Deserialize)]
struct CallItemId {
    id: String,
}

#[tokio::test]
async fn tool_event_shapes() {
    let mut service = fixtures::service(Arc::new(Script::default()), 1);
    let counter = AtomicUsize::new(0);
    service.input.round.ids =
        Arc::new(move || format!("{:08}", counter.fetch_add(1, Ordering::SeqCst)));
    let event = fixtures::completion(true);
    run_tools(&mut service, nested_response(&event).unwrap())
        .await
        .unwrap();
    let identities = service
        .events
        .iter()
        .map(|queued| transcode::<_, CallIdentity>(queued).unwrap())
        .map(|wire| {
            wire.item_id
                .or_else(|| wire.item.map(|item| item.id))
                .unwrap()
        })
        .collect::<Vec<_>>();
    assert_eq!(identities, vec![String::from("mcp_00000000"); 6]);
}

#[rstest]
#[case::emitted_items(6, None, 7)]
#[case::returned_results(0, Some(7), 0)]
#[tokio::test]
async fn item_limits_are_independent(
    #[case] emitted: usize,
    #[case] results: Option<usize>,
    #[case] observed: usize,
) {
    let script = Arc::new(Script::default());
    *script.results.lock().unwrap() = results.map(|count| {
        vec![
            McpToolResult {
                tool_call_id: Some(String::from("call")),
                name: Some(String::from("weather")),
                result: String::from("sunny"),
            };
            count
        ]
    });
    let mut service = fixtures::service(script, 2);
    service.input.limits.max_items = 6;
    let prefix = collect(&mut service, emitted).await;
    assert_eq!(prefix.len(), emitted);
    assert!(matches!(
        service.next().await,
        Err(LoopError::Limit(ApiLimitError::TooManyItems {
            observed: 7,
            limit: 6
        }))
    ));
    assert_eq!(service.observed, observed);
}

fn assert_composed_stream(events: &[fixtures::View]) {
    let mut kinds = [
        "response.output_item.added",
        "response.mcp_call.in_progress",
        "response.mcp_call_arguments.delta",
        "response.mcp_call_arguments.done",
        "response.mcp_call.completed",
        "response.output_item.done",
    ]
    .repeat(2);
    kinds.push("response.completed");
    let actual = events
        .iter()
        .map(|event| event.kind.as_str())
        .collect::<Vec<_>>();
    assert_eq!(actual, kinds);
    assert_eq!(
        events
            .iter()
            .filter_map(|event| event.sequence)
            .collect::<Vec<_>>(),
        (1_i64..=13).collect::<Vec<_>>()
    );
}
