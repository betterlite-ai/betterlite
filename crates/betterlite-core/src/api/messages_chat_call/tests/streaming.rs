use std::sync::Mutex;

use betterlite_models::decisions::Json;
use betterlite_prompts::arguments::json::Json as PromptJson;
use betterlite_streaming::stream_chunk_shaping::records::StreamChunk;
use indexmap::IndexMap;
use serde_json::from_str;

use crate::api::messages_chat_call::records::{ChatCallOutcome, MessagesChatCall};
use crate::api::messages_chat_call::seams::OutputTranslation;
use crate::api::messages_chat_tools_schema::tools::ToolNameMapping;
use crate::api::messages_chat_transform::settings::AdapterSettings;
use crate::api::messages_chat_transform::stream::StreamOutput;
use crate::api::messages_context_clear::result::{
    AppliedEdit, CompactionBlock, CompactionKind, PolyfillResult, UsageIteration, UsageKind,
};

use super::logging::logging_state;
use super::{
    Completion, Declared, Echo, HELLO, NoBridge, Quiet, RecordingDispatch, TRANSLATED_MODEL,
    base_deps, extra_map, include_usage, json_value, messages_call, object, policies, run_async,
    run_sync, stream_translated, translated,
};

fn chunk(source: &str) -> StreamChunk {
    from_str(source).expect("the chunk fixture parses")
}

fn text_chunk(text: &str) -> StreamChunk {
    chunk(&format!(
        r#"{{"choices":[{{"index":0,"delta":{{"content":"{text}"}},"finish_reason":null}}]}}"#
    ))
}

fn finish_chunk(reason: &str) -> StreamChunk {
    chunk(&format!(
        r#"{{"choices":[{{"index":0,"delta":{{}},"finish_reason":"{reason}"}}]}}"#
    ))
}

fn usage_chunk(prompt: i64, completion: i64) -> StreamChunk {
    chunk(&format!(
        r#"{{"choices":[],"usage":{{"prompt_tokens":{prompt},"completion_tokens":{completion}}}}}"#
    ))
}

fn data(frame: &[u8]) -> PromptJson {
    let text = String::from_utf8(frame.to_vec()).expect("the frame is UTF-8");
    for line in text.lines() {
        if let Some(payload) = line.strip_prefix("data: ") {
            return from_str(payload).expect("the data line is JSON");
        }
    }
    panic!("the frame carries a data line");
}

fn field_of<'node>(node: &'node PromptJson, key: &str) -> Option<&'node PromptJson> {
    match node {
        PromptJson::Object(fields) => fields.get(key),
        PromptJson::Null
        | PromptJson::Bool(_)
        | PromptJson::Number(_)
        | PromptJson::Text(_)
        | PromptJson::List(_) => None,
    }
}

fn event_type(frame: &[u8]) -> String {
    field_of(&data(frame), "type")
        .and_then(PromptJson::as_str)
        .expect("the event names its type")
        .to_owned()
}

fn message_model(frame: &[u8]) -> String {
    field_of(&data(frame), "message")
        .and_then(|message| field_of(message, "model"))
        .and_then(PromptJson::as_str)
        .expect("message_start names the model")
        .to_owned()
}

fn chunks() -> Vec<StreamChunk> {
    vec![text_chunk("Hello"), finish_chunk("stop"), usage_chunk(5, 2)]
}

fn stream_call(messages: &[Json], output: OutputTranslation) -> MessagesChatCall<'_> {
    let mut call = messages_call(
        messages,
        extra_map(&[("custom_llm_provider", Json::Text("openai".to_owned()))]),
        None,
    );
    call.arguments.stream = Some(true);
    call.output = output;
    call
}

#[tokio::test]
async fn streamed_chat_result() {
    let messages = vec![json_value(r#"{"role":"user","content":"Hi"}"#)];
    let completion = Completion::streaming(chunks());
    let dispatcher = RecordingDispatch::new(None);
    let quiet = Quiet::new();
    let bridge = NoBridge;
    let declared = Declared;
    let settings = AdapterSettings::new(&declared);
    let deps = base_deps(
        policies(settings, &quiet, &bridge),
        &dispatcher,
        None,
        &completion,
    );
    let mut message_call = stream_call(&messages, OutputTranslation::Adapter);
    let outcome = run_async(&mut message_call, &deps, &stream_translated())
        .await
        .expect("the stream starts");
    assert_eq!(completion.field(0, "stream"), Some(Json::Bool(true)));
    assert_eq!(completion.field(0, "stream_options"), Some(include_usage()));
    let ChatCallOutcome::Stream(output) = outcome else {
        panic!("the call answered a message");
    };
    let StreamOutput::Async(mut view) = output else {
        panic!("the async handler answers the async view");
    };
    let mut events = Vec::new();
    let mut first = None;
    while let Some(frame) = view.next_frame().await {
        if first.is_none() {
            first = Some(message_model(&frame));
        }
        events.push(event_type(&frame));
    }
    assert_eq!(
        events,
        vec![
            "message_start".to_owned(),
            "content_block_start".to_owned(),
            "content_block_delta".to_owned(),
            "content_block_stop".to_owned(),
            "message_delta".to_owned(),
            "message_stop".to_owned(),
        ]
    );
    assert_eq!(first.as_deref(), Some(TRANSLATED_MODEL));

    let completion = Completion::streaming(chunks());
    let dispatcher = RecordingDispatch::new(None);
    let deps = base_deps(
        policies(settings, &quiet, &bridge),
        &dispatcher,
        None,
        &completion,
    );
    let mut message_call = stream_call(&messages, OutputTranslation::Adapter);
    let outcome = run_sync(&mut message_call, &deps, &stream_translated())
        .await
        .expect("the stream starts");
    let ChatCallOutcome::Stream(output) = outcome else {
        panic!("the call answered a message");
    };
    let StreamOutput::Sync(frames) = output else {
        panic!("the sync handler answers the frame iterator");
    };
    let written: Vec<Vec<u8>> = frames
        .map(|encoded| encoded.expect("the frame encodes"))
        .collect();
    let events: Vec<String> = written
        .iter()
        .map(|frame| event_type(frame.as_slice()))
        .collect();
    let first = written.first().map(|frame| message_model(frame.as_slice()));
    assert_eq!(events.len(), 6);
    assert_eq!(events.first().map(String::as_str), Some("message_start"));
    assert_eq!(events.last().map(String::as_str), Some("message_stop"));
    assert_eq!(first.as_deref(), Some(TRANSLATED_MODEL));

    let completion = Completion::streaming(chunks());
    let dispatcher = RecordingDispatch::new(None);
    let deps = base_deps(
        policies(settings, &quiet, &bridge),
        &dispatcher,
        None,
        &completion,
    );
    let mut message_call = stream_call(&messages, OutputTranslation::Null);
    let failure = run_async(&mut message_call, &deps, &stream_translated())
        .await
        .err()
        .expect("a null stream translation fails");
    assert_eq!(
        failure.to_string(),
        "Failed to transform streaming response"
    );
    assert_eq!(completion.calls(), 1);

    let completion = Completion::answering(HELLO);
    let dispatcher = RecordingDispatch::new(None);
    let deps = base_deps(
        policies(settings, &quiet, &bridge),
        &dispatcher,
        None,
        &completion,
    );
    let mut message_call = messages_call(&messages, IndexMap::new(), None);
    message_call.output = OutputTranslation::Null;
    let failure = run_async(&mut message_call, &deps, &translated())
        .await
        .err()
        .expect("a null response translation fails");
    assert_eq!(
        failure.to_string(),
        "Failed to transform response to Anthropic format"
    );
    assert_eq!(completion.calls(), 1);
}

fn tool_chunk(name: &str) -> StreamChunk {
    chunk(&format!(
        r#"{{"choices":[{{"index":0,"delta":{{"tool_calls":[{{"index":0,"id":"call_1","type":"function","function":{{"name":"{name}","arguments":"{{}}"}}}}]}},"finish_reason":null}}]}}"#
    ))
}

fn at<'node>(node: &'node PromptJson, path: &[&str]) -> Option<&'node PromptJson> {
    path.iter()
        .try_fold(node, |current, key| field_of(current, key))
}

fn events_of(frames: &[Vec<u8>], kind: &str) -> Vec<PromptJson> {
    frames
        .iter()
        .map(|frame| data(frame))
        .filter(|payload| at(payload, &["type"]).and_then(PromptJson::as_str) == Some(kind))
        .collect()
}

#[tokio::test]
async fn streamed_chat_forwards_tool_map_polyfill_and_logging() {
    let messages = vec![json_value(r#"{"role":"user","content":"Hi"}"#)];
    let long_tool = "a".repeat(65);
    let truncated_tool = format!("{}_635361c4", "a".repeat(55));
    let mut mapping = ToolNameMapping::new();
    mapping.insert(truncated_tool.clone(), long_tool.clone());
    let translated = object(
        r#"{"model":"gpt-4o-mini","messages":[{"role":"user","content":"Hi"}],"max_tokens":32}"#,
    );
    let edit = AppliedEdit {
        edit_type: Some(String::from("clear_tool_uses_20250919")),
        cleared_input_tokens: None,
        cleared_tool_uses: Some(1),
        cleared_thinking_turns: None,
        summary_input_tokens: None,
        summary_output_tokens: None,
        error: None,
        warnings: None,
    };
    let result = PolyfillResult {
        messages: messages.clone(),
        system: None,
        applied_edits: vec![edit],
        compaction_block: Some(CompactionBlock {
            kind: CompactionKind::Compaction,
            content: Some(String::from("S")),
            signature: None,
        }),
        iterations_usage: Some(vec![UsageIteration {
            kind: UsageKind::Compaction,
            input_tokens: Some(4),
            output_tokens: Some(1),
        }]),
    };
    let chunks = vec![
        tool_chunk(&truncated_tool),
        finish_chunk("tool_calls"),
        usage_chunk(5, 2),
    ];
    let completion = Completion::streaming(chunks);
    let dispatcher = RecordingDispatch::new(None).answering(result);
    let quiet = Quiet::new();
    let bridge = NoBridge;
    let declared = Declared;
    let settings = AdapterSettings::new(&declared);
    let deps = base_deps(
        policies(settings, &quiet, &bridge),
        &dispatcher,
        None,
        &completion,
    );
    let spec = json_value(r#"{"edits":[{"type":"clear_tool_uses_20250919"}]}"#);
    let state = Mutex::new(logging_state());
    let mut message_call = messages_call(&messages, IndexMap::new(), Some(&spec));
    message_call.arguments.stream = Some(true);
    message_call.logging = Some(&state);
    let outcome = run_async(
        &mut message_call,
        &deps,
        &Echo::scripted_with_mapping(translated, mapping),
    )
    .await
    .expect("the stream starts");
    assert_eq!(completion.field(0, "stream"), Some(Json::Bool(true)));
    assert_eq!(completion.field(0, "stream_options"), Some(include_usage()));
    let ChatCallOutcome::Stream(output) = outcome else {
        panic!("the call answered a message");
    };
    let StreamOutput::Async(mut view) = output else {
        panic!("the async handler answers the async view");
    };
    let mut frames = Vec::new();
    while let Some(frame) = view.next_frame().await {
        frames.push(frame);
    }

    let starts = events_of(&frames, "content_block_start");
    assert_eq!(
        starts.len(),
        2,
        "the compaction block and the tool block both start"
    );
    assert_eq!(
        at(&starts[0], &["content_block", "type"]).and_then(PromptJson::as_str),
        Some("compaction"),
        "the polyfill compaction block is streamed before the answer"
    );
    assert_eq!(
        at(&starts[1], &["content_block", "name"]).and_then(PromptJson::as_str),
        Some(long_tool.as_str()),
        "the tool name is restored through the translation's mapping"
    );

    let deltas = events_of(&frames, "content_block_delta");
    assert_eq!(
        at(&deltas[0], &["delta", "content"]).and_then(PromptJson::as_str),
        Some("S"),
        "the compaction block carries the polyfill summary"
    );
    let closing = events_of(&frames, "message_delta");
    let final_delta = closing
        .last()
        .expect("the stream closes with a message delta");
    let expected_edits: PromptJson =
        from_str(r#"[{"type":"clear_tool_uses_20250919","cleared_tool_uses":1}]"#)
            .expect("the edit fixture parses");
    assert_eq!(
        at(final_delta, &["context_management", "applied_edits"]),
        Some(&expected_edits),
        "the polyfill's applied edits reach the closing delta"
    );
    let expected_iterations: PromptJson = from_str(
        r#"[{"type":"compaction","input_tokens":4,"output_tokens":1},{"type":"message","input_tokens":5,"output_tokens":2}]"#,
    )
    .expect("the iteration fixture parses");
    assert_eq!(
        at(final_delta, &["usage", "iterations"]),
        Some(&expected_iterations),
        "the polyfill's iterations precede the message's own"
    );

    let start = data(
        frames
            .first()
            .expect("the stream starts with message_start"),
    );
    let message_id = at(&start, &["message", "id"])
        .and_then(PromptJson::as_str)
        .expect("message_start names the message");
    let recorded = state.lock().unwrap();
    assert_eq!(
        recorded.streamed_anthropic_message_id.as_deref(),
        Some(message_id),
        "the caller's logging state records the streamed message id"
    );
}
