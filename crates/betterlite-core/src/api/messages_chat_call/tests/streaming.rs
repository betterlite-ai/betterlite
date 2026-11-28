use betterlite_models::decisions::Json;
use betterlite_prompts::arguments::json::Json as PromptJson;
use betterlite_streaming::stream_chunk_shaping::records::StreamChunk;
use indexmap::IndexMap;
use serde_json::from_str;

use crate::api::messages_chat_call::records::{ChatCallOutcome, MessagesChatCall};
use crate::api::messages_chat_call::seams::OutputTranslation;
use crate::api::messages_chat_transform::settings::AdapterSettings;
use crate::api::messages_chat_transform::stream::StreamOutput;

use super::{
    Completion, Declared, HELLO, NoBridge, Quiet, RecordingDispatch, TRANSLATED_MODEL, base_deps,
    extra_map, include_usage, json_value, messages_call, policies, run_async, run_sync,
    stream_translated, translated,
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

fn stream_call<'call>(
    messages: &'call [Json],
    output: OutputTranslation,
) -> MessagesChatCall<'call> {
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
    let frames: Vec<Vec<u8>> = frames
        .map(|encoded| encoded.expect("the frame encodes"))
        .collect();
    let events: Vec<String> = frames
        .iter()
        .map(|frame| event_type(frame.as_slice()))
        .collect();
    let first = frames.first().map(|frame| message_model(frame.as_slice()));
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
