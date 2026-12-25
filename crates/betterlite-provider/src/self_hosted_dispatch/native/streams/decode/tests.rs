#![cfg(test)]

use super::{tool_calls, usage};
use crate::ollama_chat::stream::chunk::{DeltaFunction, DeltaToolCall};
use crate::ollama_chat::usage::Usage as ChatUsage;
use betterlite_streaming::stream_chunk_shaping::records::JsonValue;

#[test]
fn stream_tool_calls_preserve_function_deltas() {
    let calls = vec![DeltaToolCall {
        id: Some(String::from("call-1")),
        kind: String::from("function"),
        index: 2,
        function: DeltaFunction {
            name: Some(String::from("weather")),
            arguments: String::from("{\"city\":"),
        },
    }];
    let expected: JsonValue = serde_json::from_str(
        r#"[{"id":"call-1","type":"function","index":2,"function":{"name":"weather","arguments":"{\"city\":"}}]"#,
    ).unwrap();
    assert_eq!(tool_calls(calls), expected);
}

#[test]
fn stream_usage_preserves_all_counts() {
    let converted = usage(ChatUsage {
        prompt_tokens: 7,
        completion_tokens: 3,
        total_tokens: 10,
    });
    assert_eq!(converted.prompt_tokens, 7_i64);
    assert_eq!(converted.completion_tokens, 3_i64);
    assert_eq!(converted.total_tokens, 10_i64);
}
