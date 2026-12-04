#![cfg(test)]

use betterlite_models::decisions::Json;
use rstest::rstest;

use crate::api::messages_mcp::conversation::{
    GeneratedMessage, MessageList, assistant_message, response_content, stop_reason,
    tool_result_message, tool_use_calls,
};
use crate::api::responses_mcp_results::McpToolResult;
use crate::api::responses_mcp_tool_selection::McpToolCall;

use super::fixtures::json;

#[rstest]
#[case::empty_object("{}")]
#[case::null_content(r#"{"content":null}"#)]
#[case::object_content(r#"{"content":{"type":"text"}}"#)]
#[case::text_content(r#"{"content":"tool_use"}"#)]
#[case::list_response(r#"[]"#)]
#[case::text_response(r#""text""#)]
fn response_content_treats_non_list_content_as_empty(#[case] source: &str) {
    assert!(response_content(&json(source)).is_empty(), "{source}");
}

#[test]
fn response_content_keeps_only_object_blocks() {
    let blocks = response_content(&json(
        r#"{"content":["tool_use",{"type":"text","text":"hi"},7]}"#,
    ));
    assert_eq!(blocks, vec![json(r#"{"type":"text","text":"hi"}"#)]);
}

#[test]
fn stop_reason_reads_only_a_string() {
    assert_eq!(
        stop_reason(&json(r#"{"stop_reason":"end_turn"}"#)),
        Some("end_turn")
    );
    assert_eq!(stop_reason(&json(r#"{"stop_reason":""}"#)), Some(""));
    assert_eq!(stop_reason(&json(r#"{"stop_reason":7}"#)), None);
    assert_eq!(stop_reason(&json(r#"{"stop_reason":null}"#)), None);
    assert_eq!(stop_reason(&json(r#"{}"#)), None);
    assert_eq!(stop_reason(&json(r#"[]"#)), None);
}

#[test]
fn tool_use_calls_reads_tool_use_blocks_as_fields() {
    let calls = tool_use_calls(&json(
        r#"{"content":[{"type":"text","text":"hi"},{"type":"tool_use","id":"toolu_1","name":"get_weather","input":{"city":"Paris"}}]}"#,
    ));
    assert_eq!(calls.len(), 1);
    let McpToolCall::Fields(fields) = &calls[0] else {
        panic!("an anthropic tool_use block becomes its field values");
    };
    assert_eq!(fields.get("id"), Some(&Json::Text("toolu_1".to_owned())));
    assert_eq!(
        fields.get("name"),
        Some(&Json::Text("get_weather".to_owned()))
    );
    assert_eq!(fields.get("input"), Some(&json(r#"{"city":"Paris"}"#)));
}

#[test]
fn assistant_message_keeps_the_content_list_as_emitted() {
    let response = json(
        r#"{"role":"assistant","content":[{"type":"text","text":"hi"},{"type":"tool_use","id":"toolu_1"}],"stop_reason":"tool_use"}"#,
    );
    assert_eq!(
        encoded(vec![assistant_message(&response)]),
        vec![json(
            r#"{"role":"assistant","content":[{"type":"text","text":"hi"},{"type":"tool_use","id":"toolu_1"}]}"#
        )]
    );
}

#[test]
fn tool_result_message_writes_one_block_per_result() {
    let results = vec![
        McpToolResult {
            tool_call_id: Some("toolu_1".to_owned()),
            result: "sunny".to_owned(),
            name: Some("get_weather".to_owned()),
        },
        McpToolResult {
            tool_call_id: None,
            result: String::new(),
            name: None,
        },
    ];
    assert_eq!(
        encoded(vec![tool_result_message(&results)]),
        vec![json(
            r#"{"role":"user","content":[{"type":"tool_result","tool_use_id":"toolu_1","content":"sunny"},{"type":"tool_result","tool_use_id":"","content":""}]}"#
        )]
    );
}

fn encoded(messages: Vec<GeneratedMessage>) -> Vec<Json> {
    let mut list = MessageList::new(Vec::new());
    for message in messages {
        list.generated.push(message);
    }
    list.encode().expect("the generated turns encode")
}
