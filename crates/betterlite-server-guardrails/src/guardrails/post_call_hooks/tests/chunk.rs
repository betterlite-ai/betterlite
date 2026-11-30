use std::sync::Arc;

use betterlite_config::sections::settings::JsonValue;
use bytes::Bytes;

use super::harness::Harness;
use super::support::*;
use crate::guardrails::callback_caps::errors::{GuardrailGateError, ProxyHookError};
use crate::guardrails::callback_caps::traits::GuardrailEvent;
use crate::guardrails::pipeline_slots::streaming::StreamingSupport;
use crate::guardrails::post_call_hooks::chunk::StreamTranslation;
use betterlite_server_base::stream_chunks::{ChunkKind, StreamItem};

#[tokio::test]
async fn post_call_streaming_chunk_passes_the_text_so_far_plus_the_chunk_text() {
    let harness = Harness::new(Vec::new());
    let log = Arc::clone(&harness.log);
    let mut chunker = fake("ChunkLogger", None, &log);
    chunker.overrides = overrides(Surface::Chunk);
    let fakes = [Arc::new(chunker)];
    let capabilities = capabilities(&callbacks(&fakes));
    let services = harness.services();
    let data = map("{}");
    let item = chunk(
        ChunkKind::ModelStream,
        value(r#"{"choices":[{"delta":{"content":"there"}}]}"#),
    );
    let first = run_chunk(
        &services,
        &capabilities,
        &data,
        item.clone(),
        Some("hello "),
    )
    .await
    .unwrap();
    let second = run_chunk(&services, &capabilities, &data, item.clone(), None)
        .await
        .unwrap();
    assert_eq!(first, item);
    assert_eq!(second, item);
    assert_eq!(
        fakes[0].chunk_texts(),
        vec!["hello there".to_owned(), "there".to_owned()]
    );
}

#[tokio::test]
async fn post_call_streaming_chunk_reads_a_full_message_chunk() {
    let harness = Harness::new(Vec::new());
    let log = Arc::clone(&harness.log);
    let mut chunker = fake("ChunkLogger", None, &log);
    chunker.overrides = overrides(Surface::Chunk);
    let fakes = [Arc::new(chunker)];
    let capabilities = capabilities(&callbacks(&fakes));
    let services = harness.services();
    let data = map("{}");
    let item = chunk(
        ChunkKind::ModelFull,
        value(r#"{"choices":[{"message":{"content":"full"}}]}"#),
    );
    let result = run_chunk(&services, &capabilities, &data, item.clone(), None)
        .await
        .unwrap();
    assert_eq!(result, item);
    let empty = chunk(ChunkKind::ModelStream, value(r#"{"choices":[]}"#));
    run_chunk(&services, &capabilities, &data, empty, None)
        .await
        .unwrap();
    assert_eq!(
        fakes[0].chunk_texts(),
        vec!["full".to_owned(), String::new()]
    );
}

#[tokio::test]
async fn post_call_streaming_chunk_leaves_items_without_text_alone() {
    let harness = Harness::new(Vec::new());
    let log = Arc::clone(&harness.log);
    let mut chunker = fake("ChunkLogger", None, &log);
    chunker.overrides = overrides(Surface::Chunk);
    let fakes = [Arc::new(chunker)];
    let capabilities = capabilities(&callbacks(&fakes));
    let services = harness.services();
    let data = map("{}");
    let raw = StreamItem::Bytes(Bytes::from_static(b"data: raw"));
    let raw_result = run_chunk(&services, &capabilities, &data, raw.clone(), None)
        .await
        .unwrap();
    assert_eq!(raw_result, raw);
    let plain = StreamItem::Text("plain".to_owned());
    let plain_result = run_chunk(&services, &capabilities, &data, plain.clone(), None)
        .await
        .unwrap();
    assert_eq!(plain_result, plain);
    let event = chunk(ChunkKind::Event, value(r#"{"event":"ping"}"#));
    let event_result = run_chunk(&services, &capabilities, &data, event.clone(), None)
        .await
        .unwrap();
    assert_eq!(event_result, event);
    assert!(fakes[0].chunk_texts().is_empty());
}

#[tokio::test]
async fn post_call_streaming_chunk_extracts_a2a_text() {
    let harness = Harness::new(Vec::new());
    harness.a2a.set_answer(Ok("a2a-text".to_owned()));
    let log = Arc::clone(&harness.log);
    let mut chunker = fake("ChunkLogger", None, &log);
    chunker.overrides = overrides(Surface::Chunk);
    let fakes = [Arc::new(chunker)];
    let capabilities = capabilities(&callbacks(&fakes));
    let services = harness.services();
    let data = map("{}");
    let item = chunk(
        ChunkKind::Event,
        value(r#"{"jsonrpc":"2.0","id":1,"result":{"message":{}}}"#),
    );
    let result = run_chunk(&services, &capabilities, &data, item.clone(), None)
        .await
        .unwrap();
    assert_eq!(result, item);
    assert_eq!(fakes[0].chunk_texts(), vec!["a2a-text".to_owned()]);
    assert_eq!(harness.a2a.bodies().len(), 1);
    let missing = chunk(ChunkKind::Event, value(r#"{"jsonrpc":"2.0","id":1}"#));
    run_chunk(&services, &capabilities, &data, missing, None)
        .await
        .unwrap();
    assert_eq!(fakes[0].chunk_texts().len(), 1);
    assert_eq!(harness.a2a.bodies().len(), 1);
}

#[tokio::test]
async fn post_call_streaming_chunk_skips_pipeline_gated_guardrails() {
    let harness = Harness::new(Vec::new());
    harness
        .translation
        .set(StreamTranslation::Present { assembles: true });
    harness.pipeline_callbacks.set_support(
        "gated",
        StreamingSupport {
            unified_execution: true,
            streaming_execution: true,
        },
    );
    let log = Arc::clone(&harness.log);
    let mut gated = fake("GatedGuard", Some(guardrail(Some("gated"))), &log);
    gated.overrides = overrides(Surface::Chunk);
    gated.chunk = ChunkAnswer::Replace(value(r#"{"choices":[{"delta":{"content":"gated"}}]}"#));
    let mut free = fake("FreeGuard", Some(guardrail(Some("free"))), &log);
    free.overrides = overrides(Surface::Chunk);
    free.chunk = ChunkAnswer::Replace(value(r#"{"choices":[{"delta":{"content":"free"}}]}"#));
    let fakes = [Arc::new(gated), Arc::new(free)];
    let capabilities = capabilities(&callbacks(&fakes));
    let services = harness.services();
    let data = data_with_pipeline("post_call", "gated");
    let item = chunk(
        ChunkKind::ModelStream,
        value(r#"{"choices":[{"delta":{"content":"there"}}]}"#),
    );
    let result = run_chunk(&services, &capabilities, &data, item, None)
        .await
        .unwrap();
    assert_eq!(
        result,
        chunk(
            ChunkKind::ModelStream,
            value(r#"{"choices":[{"delta":{"content":"free"}}]}"#)
        )
    );
    assert!(fakes[0].chunk_texts().is_empty());
    assert!(fakes[0].guardrail.as_ref().unwrap().events().is_empty());
    assert_eq!(fakes[1].chunk_texts(), vec!["there".to_owned()]);
}

#[tokio::test]
async fn post_call_streaming_chunk_runs_a_guardrail_no_pipeline_gates() {
    let harness = Harness::new(Vec::new());
    let log = Arc::clone(&harness.log);
    let mut guard = fake("FreeGuard", Some(guardrail(Some("free"))), &log);
    guard.overrides = overrides(Surface::Chunk);
    let fakes = [Arc::new(guard)];
    let capabilities = capabilities(&callbacks(&fakes));
    let services = harness.services();
    let item = chunk(
        ChunkKind::ModelStream,
        value(r#"{"choices":[{"delta":{"content":"there"}}]}"#),
    );
    run_chunk(&services, &capabilities, &map("{}"), item, None)
        .await
        .unwrap();
    assert_eq!(fakes[0].chunk_texts(), vec!["there".to_owned()]);
}

#[tokio::test]
async fn post_call_streaming_chunk_leaves_the_gate_to_the_stream_when_the_translation_does_not_assemble()
 {
    let harness = Harness::new(Vec::new());
    harness
        .translation
        .set(StreamTranslation::Present { assembles: false });
    harness.pipeline_callbacks.set_support(
        "gated",
        StreamingSupport {
            unified_execution: false,
            streaming_execution: true,
        },
    );
    let log = Arc::clone(&harness.log);
    let mut gated = fake("GatedGuard", Some(guardrail(Some("gated"))), &log);
    gated.overrides = overrides(Surface::Chunk);
    let fakes = [Arc::new(gated)];
    let capabilities = capabilities(&callbacks(&fakes));
    let services = harness.services();
    let data = data_with_pipeline("post_call", "gated");
    let item = chunk(
        ChunkKind::ModelStream,
        value(r#"{"choices":[{"delta":{"content":"there"}}]}"#),
    );
    run_chunk(&services, &capabilities, &data, item, None)
        .await
        .unwrap();
    assert_eq!(fakes[0].chunk_texts(), vec!["there".to_owned()]);
}

#[tokio::test]
async fn post_call_streaming_chunk_gates_on_the_model_merge_once_per_chunk() {
    let harness = Harness::new(Vec::new());
    harness
        .deployments
        .set_guardrails(Some(value(r#"["model-g"]"#)));
    let log = Arc::clone(&harness.log);
    let first = keeper("FirstGuard", "a", &log);
    let second = keeper("SecondGuard", "b", &log);
    let fakes = [Arc::new(first), Arc::new(second)];
    let guard_capabilities = capabilities(&callbacks(&fakes));
    let services = harness.services();
    let data = map(r#"{"metadata":{"model_info":{"id":"dep-1"}}}"#);
    let item = chunk(
        ChunkKind::ModelStream,
        value(r#"{"choices":[{"delta":{"content":"there"}}]}"#),
    );
    run_chunk(&services, &guard_capabilities, &data, item.clone(), None)
        .await
        .unwrap();
    assert_eq!(harness.deployments.calls(), names(&["dep-1"]));
    let gated = fakes[1].guardrail.as_ref().unwrap().gated();
    let metadata = gated[0]
        .get("metadata")
        .and_then(JsonValue::as_object)
        .unwrap();
    assert_eq!(metadata.get("guardrails"), Some(&value(r#"["model-g"]"#)));
    let mut logger = fake("Logger", None, &log);
    logger.overrides = overrides(Surface::Chunk);
    let loggers = [Arc::new(logger)];
    let logger_capabilities = capabilities(&callbacks(&loggers));
    run_chunk(&services, &logger_capabilities, &data, item.clone(), None)
        .await
        .unwrap();
    assert_eq!(harness.deployments.calls().len(), 1);
    let silent = chunk(ChunkKind::Event, value(r#"{"event":"ping"}"#));
    run_chunk(&services, &guard_capabilities, &data, silent, None)
        .await
        .unwrap();
    assert_eq!(harness.deployments.calls().len(), 1);
}

#[tokio::test]
async fn post_call_streaming_chunk_keeps_the_chunk_shape_for_an_object_replacement() {
    let harness = Harness::new(Vec::new());
    let log = Arc::clone(&harness.log);
    let mut chunker = fake("ObjectGuard", None, &log);
    chunker.overrides = overrides(Surface::Chunk);
    chunker.chunk = ChunkAnswer::Replace(value(
        r#"{"choices":[{"delta":{"content":"edited"}}],"_hidden_params":{"p":1}}"#,
    ));
    let fakes = [Arc::new(chunker)];
    let capabilities = capabilities(&callbacks(&fakes));
    let services = harness.services();
    let item = chunk(
        ChunkKind::ModelFull,
        value(r#"{"choices":[{"message":{"content":"full"}}]}"#),
    );
    let result = run_chunk(&services, &capabilities, &map("{}"), item, None)
        .await
        .unwrap();
    let StreamItem::Chunk(replacement) = result else {
        panic!("an object replacement stays a chunk");
    };
    assert_eq!(replacement.kind, ChunkKind::ModelFull);
    assert_eq!(
        serde_json::to_value(&replacement.body).unwrap(),
        value(r#"{"choices":[{"delta":{"content":"edited"}}]}"#)
    );
    assert_eq!(
        serde_json::to_value(&replacement.hidden).unwrap(),
        value(r#"{"p":1}"#)
    );
}

#[tokio::test]
async fn post_call_streaming_chunk_rejects_a_hidden_params_that_is_not_an_object() {
    let harness = Harness::new(Vec::new());
    let log = Arc::clone(&harness.log);
    let mut chunker = fake("ObjectGuard", None, &log);
    chunker.overrides = overrides(Surface::Chunk);
    chunker.chunk = ChunkAnswer::Replace(value(r#"{"a":1,"_hidden_params":5}"#));
    let fakes = [Arc::new(chunker)];
    let capabilities = capabilities(&callbacks(&fakes));
    let services = harness.services();
    let item = chunk(
        ChunkKind::ModelStream,
        value(r#"{"choices":[{"delta":{"content":"there"}}]}"#),
    );
    let outcome = run_chunk(&services, &capabilities, &map("{}"), item, None).await;
    assert!(matches!(outcome, Err(ProxyHookError::Other(_))));
}

#[tokio::test]
async fn post_call_streaming_chunk_returns_a_string_replacement_as_text() {
    let harness = Harness::new(Vec::new());
    let log = Arc::clone(&harness.log);
    let mut chunker = fake("StringGuard", None, &log);
    chunker.overrides = overrides(Surface::Chunk);
    chunker.chunk = ChunkAnswer::Replace(JsonValue::String("plain".to_owned()));
    let fakes = [Arc::new(chunker)];
    let capabilities = capabilities(&callbacks(&fakes));
    let services = harness.services();
    let item = chunk(
        ChunkKind::ModelStream,
        value(r#"{"choices":[{"delta":{"content":"there"}}]}"#),
    );
    let result = run_chunk(&services, &capabilities, &map("{}"), item, None)
        .await
        .unwrap();
    assert_eq!(result, StreamItem::Text("plain".to_owned()));
}

#[tokio::test]
async fn post_call_streaming_chunk_serializes_any_other_replacement_as_json_text() {
    let harness = Harness::new(Vec::new());
    let log = Arc::clone(&harness.log);
    let mut chunker = fake("NumberGuard", None, &log);
    chunker.overrides = overrides(Surface::Chunk);
    chunker.chunk = ChunkAnswer::Replace(value("42"));
    let fakes = [Arc::new(chunker)];
    let capabilities = capabilities(&callbacks(&fakes));
    let services = harness.services();
    let item = chunk(
        ChunkKind::ModelStream,
        value(r#"{"choices":[{"delta":{"content":"there"}}]}"#),
    );
    let result = run_chunk(&services, &capabilities, &map("{}"), item, None)
        .await
        .unwrap();
    assert_eq!(result, StreamItem::Text("42".to_owned()));
}

#[tokio::test]
async fn post_call_streaming_chunk_keeps_the_text_for_later_callbacks() {
    let harness = Harness::new(Vec::new());
    let log = Arc::clone(&harness.log);
    let mut first = fake("FirstGuard", None, &log);
    first.overrides = overrides(Surface::Chunk);
    first.chunk = ChunkAnswer::Replace(value(r#"{"choices":[{"delta":{"content":"edited"}}]}"#));
    let second = fake("SecondGuard", None, &log);
    let fakes = [Arc::new(first), Arc::new(second)];
    let capabilities = capabilities(&callbacks(&fakes));
    let services = harness.services();
    let item = chunk(
        ChunkKind::ModelStream,
        value(r#"{"choices":[{"delta":{"content":"there"}}]}"#),
    );
    run_chunk(&services, &capabilities, &map("{}"), item, None)
        .await
        .unwrap();
    assert_eq!(fakes[1].chunk_texts(), vec!["there".to_owned()]);
}

#[tokio::test]
async fn post_call_streaming_chunk_propagates_callback_errors() {
    let harness = Harness::new(Vec::new());
    let log = Arc::clone(&harness.log);
    let mut chunker = fake("FailingGuard", None, &log);
    chunker.overrides = overrides(Surface::Chunk);
    chunker.chunk = ChunkAnswer::Fail(ProxyHookError::Other("chunk-boom".to_owned()));
    let fakes = [Arc::new(chunker)];
    let capabilities = capabilities(&callbacks(&fakes));
    let services = harness.services();
    let item = chunk(
        ChunkKind::ModelStream,
        value(r#"{"choices":[{"delta":{"content":"there"}}]}"#),
    );
    let outcome = run_chunk(&services, &capabilities, &map("{}"), item, None).await;
    assert_eq!(outcome, Err(ProxyHookError::Other("chunk-boom".to_owned())));
}

#[tokio::test]
async fn post_call_streaming_chunk_returns_early_without_chunk_hooks() {
    let harness = Harness::new(Vec::new());
    let log = Arc::clone(&harness.log);
    let mut chunker = fake("ChunkLogger", None, &log);
    chunker.overrides = overrides(Surface::Chunk);
    let fakes = [Arc::new(chunker)];
    let capabilities = without_hook_flags(&fakes);
    let services = harness.services();
    let item = chunk(
        ChunkKind::ModelStream,
        value(r#"{"choices":[{"delta":{"content":"there"}}]}"#),
    );
    let result = run_chunk(&services, &capabilities, &map("{}"), item.clone(), None)
        .await
        .unwrap();
    assert_eq!(result, item);
    assert!(fakes[0].chunk_texts().is_empty());
}

#[tokio::test]
async fn post_call_streaming_chunk_skips_a_guardrail_its_gate_refuses_and_runs_the_others() {
    let harness = Harness::new(Vec::new());
    let log = Arc::clone(&harness.log);
    let mut knobs = guardrail(Some("skipped"));
    knobs.knobs.gate = Gate::Skip;
    let mut skipped = fake("SkipGuard", Some(knobs), &log);
    skipped.overrides = overrides(Surface::Chunk);
    let mut running = keeper("RunGuard", "run", &log);
    running.overrides = overrides(Surface::Chunk);
    let fakes = [Arc::new(skipped), Arc::new(running)];
    let capabilities = capabilities(&callbacks(&fakes));
    let services = harness.services();
    let data = map("{}");
    let item = chunk(
        ChunkKind::ModelStream,
        value(r#"{"choices":[{"delta":{"content":"there"}}]}"#),
    );
    let result = run_chunk(&services, &capabilities, &data, item.clone(), None)
        .await
        .unwrap();
    assert_eq!(result, item);
    assert!(fakes[0].chunk_texts().is_empty());
    assert_eq!(
        fakes[0].guardrail.as_ref().unwrap().events(),
        vec![GuardrailEvent::PostCall]
    );
    assert_eq!(fakes[1].chunk_texts(), vec!["there".to_owned()]);
}

#[tokio::test]
async fn post_call_streaming_chunk_propagates_a_gate_error() {
    let harness = Harness::new(Vec::new());
    let log = Arc::clone(&harness.log);
    let mut knobs = guardrail(Some("broken"));
    knobs.knobs.gate = Gate::Fail(GuardrailGateError::TagMode);
    let mut broken = fake("BrokenGuard", Some(knobs), &log);
    broken.overrides = overrides(Surface::Chunk);
    let fakes = [Arc::new(broken)];
    let capabilities = capabilities(&callbacks(&fakes));
    let services = harness.services();
    let data = map("{}");
    let item = chunk(
        ChunkKind::ModelStream,
        value(r#"{"choices":[{"delta":{"content":"there"}}]}"#),
    );
    let outcome = run_chunk(&services, &capabilities, &data, item, None).await;
    assert_eq!(
        outcome,
        Err(ProxyHookError::Other(
            GuardrailGateError::TagMode.to_string()
        ))
    );
    assert!(fakes[0].chunk_texts().is_empty());
}
