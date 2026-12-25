#![cfg(test)]

use super::openai_tool_calls;
use crate::ollama_chat::reply::{Function, ToolCall};

#[test]
fn tool_calls_preserve_the_function_and_arguments() {
    let calls = vec![ToolCall {
        id: String::from("call-1"),
        kind: String::from("function"),
        function: Function {
            name: Some(String::from("weather")),
            arguments: String::from("{\"city\":\"Paris\"}"),
        },
    }];
    let result = openai_tool_calls(calls);
    assert_eq!(result.len(), 1_usize);
    assert_eq!(result[0].id, "call-1");
    assert_eq!(result[0].kind, "function");
    assert_eq!(result[0].function.name.as_deref(), Some("weather"));
    assert_eq!(result[0].function.arguments, "{\"city\":\"Paris\"}");
}
