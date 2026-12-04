#![cfg(test)]

use std::sync::Arc;

use rstest::rstest;
use tokio_util::sync::CancellationToken;

use super::error::LoopError;
use super::records::ResponsesMcpStreamLoopInput;
use super::{ResponsesMcpStreamLoop, SequencedEvent};
use crate::api::response_id_traversal::response_id::transcode;
use crate::api::responses_mcp_results::McpToolResult;
use crate::api::responses_mcp_stream_round::error::StreamError;
use crate::api::responses_mcp_stream_round::step::{Phase, RoundStep};
use crate::api::responses_stream_hooks::events::nested_response;
use betterlite_models::decisions::Json;
use betterlite_openai::api::responses_objects::ResponseOutputItem;

#[path = "fixtures/executor.rs"]
mod executor;
#[path = "fixtures/script.rs"]
mod fixtures;
use fixtures::{Script, collect, input};

#[tokio::test]
async fn tool_round_followup() {
    let script = Arc::new(Script::default());
    let mut service = ResponsesMcpStreamLoop::new(input(Arc::clone(&script), 2)).unwrap();
    let events = collect(&mut service).await;
    assert_eq!(
        events
            .iter()
            .filter(|event| event.kind == "response.completed")
            .count(),
        1
    );
    assert_eq!(
        events
            .iter()
            .filter(|event| event.kind == "response.output_item.done")
            .count(),
        2
    );
    assert_eq!(script.executed.lock().unwrap().len(), 2);
    let requests = script.requests.lock().unwrap();
    assert_eq!(requests.len(), 2);
    assert!(
        serde_json::to_string(&*requests)
            .unwrap()
            .contains("reasoning")
    );
    assert!(
        requests
            .iter()
            .all(|request| !request.contains_key("tool_choice"))
    );
    assert!(requests.iter().all(|request| request.contains_key("tools")));
    let final_event = events.last().unwrap();
    assert_eq!(
        final_event.output_types,
        ["reasoning", "mcp_call", "reasoning", "mcp_call"]
    );
    assert_eq!(
        events
            .iter()
            .filter_map(|event| event.sequence)
            .collect::<Vec<_>>(),
        (1_i64..=13).collect::<Vec<_>>()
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
    script
        .tool_failure
        .store(tool_failure, std::sync::atomic::Ordering::SeqCst);
    script
        .followup_failure
        .store(followup_failure, std::sync::atomic::Ordering::SeqCst);
    let mut service = ResponsesMcpStreamLoop::new(input(Arc::clone(&script), 1)).unwrap();
    let events = collect(&mut service).await;
    assert_eq!(
        events.iter().filter(|event| event.kind == "error").count(),
        errors
    );
    assert_eq!(script.requests.lock().unwrap().len(), 1);
    assert!(service.next().await.unwrap().is_none());
    assert!(
        script
            .logs
            .lock()
            .unwrap()
            .iter()
            .any(|entry| entry.message.starts_with("Error"))
    );
}

#[rstest]
#[case::below(4, false)]
#[case::at(5, true)]
#[case::above(6, true)]
#[tokio::test]
async fn iteration_limit(#[case] rounds: usize, #[case] capped: bool) {
    let script = Arc::new(Script::default());
    let mut service = ResponsesMcpStreamLoop::new(input(Arc::clone(&script), rounds)).unwrap();
    let events = collect(&mut service).await;
    assert_eq!(events.last().unwrap().kind, "response.completed");
    let requests = script.requests.lock().unwrap();
    assert_eq!(requests.len(), rounds);
    assert_eq!(!requests.last().unwrap().contains_key("tools"), capped);
    assert_eq!(
        script
            .logs
            .lock()
            .unwrap()
            .iter()
            .filter(|entry| entry
                .message
                .starts_with("MCP auto-execute hit MAX_MCP_TOOL_CALL_ROUNDS=5;"))
            .count(),
        rounds.saturating_sub(4)
    );
}

#[tokio::test]
async fn client_cancel_tool_round() {
    let script = Arc::new(Script::default());
    script
        .block
        .store(true, std::sync::atomic::Ordering::SeqCst);
    let cancellation = CancellationToken::new();
    let configured = input(Arc::clone(&script), 1);
    let mut service = ResponsesMcpStreamLoop::new(ResponsesMcpStreamLoopInput {
        cancellation: cancellation.clone(),
        ..configured
    })
    .unwrap();
    let pending = service.next();
    let cancel = async {
        script.started.notified().await;
        cancellation.cancel();
    };
    let (result, ()) = tokio::join!(pending, cancel);
    assert!(matches!(result, Err(LoopError::Cancelled)));
    assert_eq!(script.active.load(std::sync::atomic::Ordering::SeqCst), 0);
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
    let mut service = ResponsesMcpStreamLoop::new(input(Arc::new(Script::default()), 1)).unwrap();
    service.input.round.last_sequence_number = last;
    let event = serde_json::from_str(&format!(
        r#"{{"type":"extension","sequence_number":{sequence}}}"#
    ))
    .unwrap();
    let result = service.emit(event).unwrap();
    let wire: SequencedEvent = transcode(&result.event).unwrap();
    assert_eq!(wire.sequence_number, Some(expected));
    assert_eq!(service.input.round.last_sequence_number, expected.max(0));
    let unnumbered = serde_json::from_str(r#"{"type":"extension"}"#).unwrap();
    let unnumbered_result = service.emit(unnumbered).unwrap();
    let unchanged: SequencedEvent = transcode(&unnumbered_result.event).unwrap();
    assert_eq!(unchanged.sequence_number, None);
}

#[tokio::test]
async fn nonstreaming_followup_ends() {
    let script = Arc::new(Script::default());
    script
        .complete
        .store(true, std::sync::atomic::Ordering::SeqCst);
    let mut service = ResponsesMcpStreamLoop::new(input(Arc::clone(&script), 1)).unwrap();
    let events = collect(&mut service).await;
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
    let mut service = ResponsesMcpStreamLoop::new(input(Arc::clone(&script), 1)).unwrap();
    if collected {
        service.input.round.next_step().await.unwrap();
    }
    service.input.round.tool_results_for_response = false;
    assert!(matches!(
        service.followup().await.unwrap(),
        RoundStep::Finished
    ));
    assert!(script.requests.lock().unwrap().is_empty());
    assert!(service.input.round.base_iterator.is_none());
}

#[tokio::test]
async fn initial_failure_is_emitted_once() {
    let mut service = ResponsesMcpStreamLoop::new(input(Arc::new(Script::default()), 1)).unwrap();
    service.input.round.phase = Phase::Finished;
    service.input.round.stream_error = Some(StreamError {
        status_code: Some(503),
        message: String::from("failed"),
    });
    let events = collect(&mut service).await;
    assert_eq!(events.len(), 1);
    assert_eq!(events.first().unwrap().kind, "error");
    assert_eq!(events.first().unwrap().sequence, Some(1));
}

#[tokio::test(start_paused = true)]
async fn timeout_drops_inflight_tool() {
    let script = Arc::new(Script::default());
    script
        .block
        .store(true, std::sync::atomic::Ordering::SeqCst);
    let mut service = ResponsesMcpStreamLoop::new(input(Arc::clone(&script), 1)).unwrap();
    assert!(matches!(service.next().await, Err(LoopError::Timeout(_))));
    assert_eq!(script.active.load(std::sync::atomic::Ordering::SeqCst), 0);
    assert!(service.next().await.unwrap().is_none());
}

#[tokio::test]
async fn limits_bound_queues_and_events() {
    let configured = input(Arc::new(Script::default()), 1);
    let mut service = ResponsesMcpStreamLoop::new(configured).unwrap();
    service.input.limits.max_json_bytes = 2;
    service.check_bytes(2).unwrap();
    assert!(matches!(service.check_bytes(1), Err(LoopError::Limit(_))));
    service.input.limits.max_json_bytes = usize::MAX;
    service.input.limits.max_items = 5;
    assert!(matches!(service.next().await, Err(LoopError::Limit(_))));
    let bounded_input = input(Arc::new(Script::default()), 1);
    let mut bounded = ResponsesMcpStreamLoop::new(bounded_input).unwrap();
    bounded.input.limits.max_event_bytes = 0;
    assert!(matches!(bounded.next().await, Err(LoopError::Limit(_))));
    let mut rejected = input(Arc::new(Script::default()), 1);
    rejected.limits.max_json_bytes = 0;
    assert!(matches!(
        ResponsesMcpStreamLoop::new(rejected),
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
async fn tool_event_shapes(#[case] fields: &str, #[case] count: usize) {
    let script = Arc::new(Script::default());
    *script.results.lock().unwrap() = Some(vec![McpToolResult {
        tool_call_id: Some(String::from("other")),
        name: None,
        result: String::from("orphan"),
    }]);
    let mut service = ResponsesMcpStreamLoop::new(input(script, 1)).unwrap();
    let mut response = nested_response(&fixtures::completion(true))
        .unwrap()
        .clone();
    response.output = vec![ResponseOutputItem::Unknown(
        serde_json::from_str(fields).unwrap(),
    )];
    service.run_tools(&response).await.unwrap();
    assert_eq!(service.events.len(), count);
    if count == 6 {
        let progress: SequencedEvent = transcode(service.events.get(1).unwrap()).unwrap();
        assert_eq!(progress.sequence_number, Some(2));
    }
    let done: SequencedEvent = transcode(service.events.back().unwrap()).unwrap();
    let Some(Json::Object(item)) = done.payload.get("item") else {
        panic!("a completion item")
    };
    assert_eq!(item.get("name"), Some(&Json::Text(String::from("unknown"))));
    assert_eq!(item.get("arguments"), Some(&Json::Text(String::from("{}"))));
    assert_eq!(
        item.get("id"),
        Some(&Json::Text(String::from("mcp_12345678")))
    );
    assert_eq!(
        item.get("approval_request_id"),
        Some(&Json::Text(String::from("mcpr_12345678")))
    );
    assert_eq!(
        item.get("output"),
        Some(&Json::Text(String::from("orphan")))
    );
    assert_eq!(
        item.get("status"),
        Some(&Json::Text(String::from("completed")))
    );
}

#[tokio::test]
async fn generation_failure_keeps_followup() {
    let script = Arc::new(Script::default());
    let mut service = ResponsesMcpStreamLoop::new(input(Arc::clone(&script), 1)).unwrap();
    let mut response = nested_response(&fixtures::completion(true))
        .unwrap()
        .clone();
    response.output = vec![ResponseOutputItem::Unknown(
        serde_json::from_str(
            r#"{"type":"function_call","name":"weather","call_id":"call","arguments":{}}"#,
        )
        .unwrap(),
    )];
    service.run_tools(&response).await.unwrap();
    assert!(service.input.round.tool_results.is_empty());
    assert!(service.input.round.tool_results_for_response);
    assert!(script.requests.lock().unwrap().is_empty());
    assert_eq!(script.logs.lock().unwrap().len(), 2);
}

#[tokio::test]
async fn native_executor() {
    let configured = input(Arc::new(Script::default()), 1);
    let mut service = ResponsesMcpStreamLoop::new(ResponsesMcpStreamLoopInput {
        executor: Arc::new(executor::executor()),
        ..configured
    })
    .unwrap();
    service.next().await.unwrap().unwrap();
    assert_eq!(
        service.input.round.tool_results.first().unwrap().result,
        "native"
    );
}
