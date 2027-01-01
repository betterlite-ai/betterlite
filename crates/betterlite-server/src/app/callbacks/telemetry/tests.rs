#![cfg(test)]

mod adapters;
mod receiver;
mod tenant;
mod tracing;
use super::LangfuseStreamAssembler;
use crate::state::ServerState;
use betterlite_anthropic::stream_state::state::UuidV4;
use betterlite_logging::otel::content_projections::{
    RelayedChunk, StreamOutputAssembler as _, stream_output,
};
use betterlite_logging::otel::logger_runtime::LoggerRuntime;
use betterlite_logging::otel::model::metadata::wire::MetadataMap;
use std::sync::Arc;

const TRACE: &str = "4bf92f3577b34da6a3ce929d0e0e4736";
const REMOTE: &str = "00-4bf92f3577b34da6a3ce929d0e0e4736-1234567890123456-01";

fn runtime(state: &ServerState) -> &Arc<LoggerRuntime> {
    let Ok(Some(runtime)) = &state.callback_loggers.runtime else {
        panic!("LITELLM_OTEL_V2 builds the logger runtime")
    };
    runtime
}

#[test]
fn assembled_chat_message() {
    let chunks = ["hello", " world"].map(|part| {
        let wire = serde_json::json!({
            "id":"completion","object":"chat.completion.chunk","created":101,"model":"gpt-4o",
            "choices":[{"index":0,"delta":{"role":"assistant","content":part},"finish_reason":null}]
        });
        RelayedChunk::Chat(serde_json::from_value(wire).unwrap())
    });
    let metadata =
        serde_json::from_str(r#"{"messages":[{"role":"user","content":"greet me"}]}"#).unwrap();
    let assembler = LangfuseStreamAssembler {
        now: || 0,
        ids: UuidV4,
    };
    let output = stream_output(&chunks, &metadata, &assembler).unwrap();
    assert!(output.contains("hello world"));
    assert!(assembler.assemble_chat(&[], None).is_none());
}

#[test]
fn no_output_without_message_start() {
    let raw = RelayedChunk::Raw(b"data: {\"type\":\"message_stop\"}\n\n".to_vec());
    let assembler = LangfuseStreamAssembler {
        now: || 0,
        ids: UuidV4,
    };
    assert!(stream_output(&[raw], &MetadataMap::new(), &assembler).is_none());
}
