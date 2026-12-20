use betterlite_core::api::api_boundaries::{ApiLimitError, ApiLimits};
use betterlite_core::api::responses_input_messages::error::InputMessagesError;
use betterlite_models::decisions::Json;
use betterlite_openai::chat::{ChatMessage, MessageContent, Role};
use rstest::rstest;

use super::{assert_conversion_invalid, prefix_with_limits};
use crate::compaction_history::compactor::ResponsesPrefix as _;
use crate::compaction_history::error::{CompactionSource, ErrorKind, RequestValidationError};
use crate::compaction_history::prefix::CachedPrefix;
use crate::compaction_history::prefix::validation::validate_input_items;

fn prefix_with_max_items(max_items: usize) -> CachedPrefix {
    prefix_with_limits(ApiLimits {
        max_json_bytes: 16 * 1024 * 1024,
        max_event_bytes: 1024 * 1024,
        max_items,
    })
}

fn assert_limit_error(input: &str, observed: usize, limit: usize) {
    let prefix = prefix_with_max_items(limit);
    let items: Vec<Json> = serde_json::from_str(input).unwrap();
    let request: Json = serde_json::from_str("{}").unwrap();
    let error = prefix.messages(&items, &request).unwrap_err();
    assert_eq!(error.kind, ErrorKind::Conversion);
    assert_eq!(
        error.reason,
        format!("the request collected {observed} items; the maximum is {limit}")
    );
    assert!(matches!(
        error.source,
        Some(CompactionSource::Input(InputMessagesError::Limit(
            ApiLimitError::TooManyItems {
                observed: actual_observed,
                limit: actual_limit,
            }
        ))) if actual_observed == observed && actual_limit == limit
    ));
}

fn content_json(message: &ChatMessage, prefix: &str) -> Json {
    let Some(MessageContent::Text(text)) = &message.content else {
        panic!("message content is not text");
    };
    let Some(encoded) = text.strip_prefix(prefix) else {
        panic!("message content lacks the expected prefix");
    };
    serde_json::from_str(encoded).unwrap()
}

fn assert_tool_messages(messages: &[ChatMessage], expected: &[(&str, &str)]) {
    assert_eq!(messages.len(), expected.len());
    for (message, (call_id, content)) in messages.iter().zip(expected) {
        assert_eq!(message.role, Role::Tool);
        assert_eq!(message.tool_call_id.as_deref(), Some(*call_id));
        let wanted: Json = serde_json::from_str(content).unwrap();
        assert_eq!(content_json(message, ""), wanted);
    }
}

fn assert_hosted_search(message: &ChatMessage, expected: &str) {
    assert_eq!(message.role, Role::Assistant);
    let wanted: Json = serde_json::from_str(expected).unwrap();
    assert_eq!(content_json(message, "Hosted web search: "), wanted);
}

fn assert_map_limit(at_limit: &str, above_limit: &str) {
    let prefix = prefix_with_max_items(1);
    let request: Json = serde_json::from_str("{}").unwrap();
    let items: Vec<Json> = serde_json::from_str(at_limit).unwrap();
    assert!(prefix.messages(&items, &request).unwrap().is_empty());
    assert_limit_error(above_limit, 2, 1);
}

#[test]
fn prefix_limit_counts_message_content_blocks() {
    let prefix = prefix_with_max_items(1);
    let request: Json = serde_json::from_str("{}").unwrap();
    let at_limit: Vec<Json> =
        serde_json::from_str(r#"[{"role":"user","content":[{"type":"input_text","text":"a"}]}]"#)
            .unwrap();
    assert_eq!(prefix.messages(&at_limit, &request).unwrap().len(), 1);
    assert_limit_error(
        r#"[{"role":"user","content":[{"type":"input_text","text":"a"},{"type":"input_text","text":"b"}]}]"#,
        2,
        1,
    );
}

#[test]
fn prefix_limit_counts_function_output_blocks() {
    let prefix = prefix_with_max_items(1);
    let request: Json = serde_json::from_str("{}").unwrap();
    let at_limit: Vec<Json> = serde_json::from_str(
        r#"[{"type":"function_call_output","call_id":"call_blocks","output":[{"type":"input_text","text":"a"}]}]"#,
    )
    .unwrap();
    let messages = prefix.messages(&at_limit, &request).unwrap();
    assert_eq!(messages.len(), 1);
    assert_eq!(messages[0].role, Role::Tool);
    assert_limit_error(
        r#"[{"type":"function_call_output","call_id":"call_blocks","output":[{"type":"input_text","text":"a"},{"type":"input_text","text":"b"}]}]"#,
        2,
        1,
    );
}

#[test]
fn prefix_limit_counts_deeply_nested_collections() {
    let prefix = prefix_with_max_items(1);
    let request: Json = serde_json::from_str("{}").unwrap();
    let at_limit: Vec<Json> = serde_json::from_str(
        r#"[{"type":"computer_call","call_id":"call_deep","id":"cu_deep","pending_safety_checks":[],"status":"completed","actions":[{"type":"drag","path":[{"x":1,"y":2}]}]}]"#,
    )
    .unwrap();
    assert!(prefix.messages(&at_limit, &request).unwrap().is_empty());
    assert_limit_error(
        r#"[{"type":"computer_call","call_id":"call_deep","id":"cu_deep","pending_safety_checks":[],"status":"completed","actions":[{"type":"drag","path":[{"x":1,"y":2},{"x":3,"y":4}]}]}]"#,
        2,
        1,
    );
}

#[test]
fn prefix_item_reference_strips_extra_content() {
    let prefix = prefix_with_limits(ApiLimits::default());
    let items: Vec<Json> = serde_json::from_str(
        r#"[{"id":"item_untyped","content":"ignored"},{"id":"item_explicit","type":"item_reference","content":"ignored"},{"id":"item_null_type","type":null,"content":"ignored"},{"id":"item_output","role":"assistant","status":"completed","content":[{"type":"output_text","text":"ignored","annotations":[]}]}]"#,
    )
    .unwrap();
    let request: Json = serde_json::from_str("{}").unwrap();
    assert!(prefix.messages(&items, &request).unwrap().is_empty());
}

#[test]
fn prefix_rejects_untyped_output_message_without_id() {
    assert_conversion_invalid(
        r#"[{"role":"assistant","status":"completed","content":[{"type":"output_text","text":"answer","annotations":[]}]}]"#,
        "message",
    );
}

#[test]
fn prefix_rejects_message_text_breakpoint_without_mode() {
    assert_conversion_invalid(
        r#"[{"type":"message","role":"user","content":[{"type":"input_text","text":"hi","prompt_cache_breakpoint":{}}]}]"#,
        "message",
    );
    assert_conversion_invalid(
        r#"[{"type":"message","role":"user","content":[{"type":"input_text","text":"hi","prompt_cache_breakpoint":null}]}]"#,
        "message",
    );
}

#[test]
fn prefix_rejects_function_output_text_breakpoint_without_mode() {
    assert_conversion_invalid(
        r#"[{"type":"function_call_output","call_id":"call_text","output":[{"type":"input_text","text":"hi","prompt_cache_breakpoint":{}}]}]"#,
        "function_call_output",
    );
    assert_conversion_invalid(
        r#"[{"type":"function_call_output","call_id":"call_text","output":[{"type":"input_text","text":"hi","prompt_cache_breakpoint":{"mode":"implicit"}}]}]"#,
        "function_call_output",
    );
}

#[test]
fn prefix_accepts_text_breakpoints_and_output_null() {
    let items: Vec<Json> = serde_json::from_str(
        r#"[{"type":"message","role":"user","content":[{"type":"input_text","text":"plain"},{"type":"input_text","text":"hi","prompt_cache_breakpoint":{"mode":"explicit"}}]},
            {"type":"function_call_output","call_id":"call_text","output":[{"type":"input_text","text":"ok","prompt_cache_breakpoint":{"mode":"explicit"}}]},
            {"type":"function_call_output","call_id":"call_text_null","output":[{"type":"input_text","text":"ok","prompt_cache_breakpoint":null}]}]"#,
    )
    .unwrap();
    validate_input_items(&items).unwrap();
}

#[test]
fn prefix_rejects_failed_function_call_status() {
    assert_conversion_invalid(
        r#"[{"type":"function_call","call_id":"call_status","name":"lookup","arguments":"{}","status":"failed"},{"type":"function_call_output","call_id":"call_status","output":"42"}]"#,
        "function_call",
    );
    assert_conversion_invalid(
        r#"[{"type":"function_call","call_id":"call_null_status","name":"lookup","arguments":"{}","status":null}]"#,
        "function_call",
    );
}

#[test]
fn prefix_rejects_failed_function_output_status() {
    let prefix = prefix_with_limits(ApiLimits::default());
    let items: Vec<Json> = serde_json::from_str(
        r#"[{"type":"function_call","call_id":"call_status","name":"lookup","arguments":"{}"},{"type":"function_call_output","call_id":"call_status","output":"42","status":"failed"}]"#,
    )
    .unwrap();
    let request: Json = serde_json::from_str("{}").unwrap();
    let error = prefix.messages(&items, &request).unwrap_err();
    assert_eq!(error.kind, ErrorKind::Conversion);
    assert!(
        error
            .reason
            .starts_with("input item 1 of type function_call_output is invalid")
    );
    assert!(matches!(
        error.source,
        Some(CompactionSource::Validation(
            RequestValidationError::Invalid {
                position: 1,
                kind,
                ..
            }
        )) if kind == "function_call_output"
    ));
}

#[test]
fn prefix_accepts_function_status_literals_and_output_null() {
    let items: Vec<Json> = serde_json::from_str(
        r#"[{"type":"function_call","call_id":"call_a","name":"lookup","arguments":"{}","status":"in_progress"},
            {"type":"function_call","call_id":"call_b","name":"lookup","arguments":"{}","status":"completed"},
            {"type":"function_call","call_id":"call_c","name":"lookup","arguments":"{}","status":"incomplete"},
            {"type":"function_call_output","call_id":"call_a","output":"1","status":null},
            {"type":"function_call_output","call_id":"call_b","output":"2","status":"completed"}]"#,
    )
    .unwrap();
    validate_input_items(&items).unwrap();
}

#[test]
fn prefix_rejects_click_action_missing_coordinates() {
    assert_conversion_invalid(
        r#"[{"type":"computer_call","call_id":"call_click","id":"cu_click","pending_safety_checks":[],"status":"completed","action":{"type":"click","button":"left"}}]"#,
        "computer_call",
    );
    assert_conversion_invalid(
        r#"[{"type":"computer_call","call_id":"call_button","id":"cu_button","pending_safety_checks":[],"status":"completed","action":{"type":"click","button":"middle","x":1,"y":2}}]"#,
        "computer_call",
    );
}

#[test]
fn prefix_rejects_invalid_computer_action_shapes() {
    assert_conversion_invalid(
        r#"[{"type":"computer_call","call_id":"call_null_action","id":"cu_null","pending_safety_checks":[],"status":"completed","action":null}]"#,
        "computer_call",
    );
    assert_conversion_invalid(
        r#"[{"type":"computer_call","call_id":"call_double","id":"cu_double","pending_safety_checks":[],"status":"completed","action":{"type":"double_click","x":1,"y":2}}]"#,
        "computer_call",
    );
    assert_conversion_invalid(
        r#"[{"type":"computer_call","call_id":"call_actions","id":"cu_actions","pending_safety_checks":[],"status":"completed","actions":[{"type":"scroll","scroll_x":1,"scroll_y":2,"x":3}]}]"#,
        "computer_call",
    );
}

#[test]
fn prefix_accepts_computer_call_actions() {
    let items: Vec<Json> = serde_json::from_str(
        r#"[{"type":"computer_call","call_id":"call_click","id":"cu_1","pending_safety_checks":[],"status":"completed","action":{"type":"click","button":"left","x":10,"y":20,"keys":null}},
            {"type":"computer_call","call_id":"call_actions","id":"cu_2","pending_safety_checks":[],"status":"completed","actions":[
                {"type":"double_click","keys":["shift"],"x":1,"y":2},
                {"type":"drag","path":[{"x":1,"y":2}],"keys":null},
                {"type":"keypress","keys":["ctrl","c"]},
                {"type":"move","x":3,"y":4},
                {"type":"screenshot"},
                {"type":"scroll","scroll_x":5,"scroll_y":6,"x":7,"y":8},
                {"type":"type","text":"hello"},
                {"type":"wait"}
            ]}]"#,
    )
    .unwrap();
    validate_input_items(&items).unwrap();
}

#[test]
fn prefix_converts_assistant_output_text_message() {
    let prefix = prefix_with_limits(ApiLimits::default());
    let items: Vec<Json> = serde_json::from_str(
        r#"[{"type":"message","id":"msg_answer","role":"assistant","status":"completed","content":[{"type":"output_text","text":"answer","annotations":[]}]}]"#,
    )
    .unwrap();
    let request: Json = serde_json::from_str("{}").unwrap();
    let expected: Vec<ChatMessage> = serde_json::from_str(
        r#"[{"role":"assistant","content":[{"type":"text","text":"answer"}]}]"#,
    )
    .unwrap();
    assert_eq!(prefix.messages(&items, &request).unwrap(), expected);
}

#[test]
fn prefix_converts_reasoning_text_content() {
    let prefix = prefix_with_limits(ApiLimits::default());
    let items: Vec<Json> = serde_json::from_str(
        r#"[{"type":"reasoning","id":"rs_text","summary":[],"content":[{"type":"reasoning_text","text":"chain"}]}]"#,
    )
    .unwrap();
    let request: Json = serde_json::from_str("{}").unwrap();
    let expected: Vec<ChatMessage> =
        serde_json::from_str(r#"[{"role":"user","content":[{"type":"text","text":"chain"}]}]"#)
            .unwrap();
    assert_eq!(prefix.messages(&items, &request).unwrap(), expected);
}

#[test]
fn prefix_limit_counts_environment_map() {
    assert_map_limit(
        r#"[{"type":"local_shell_call","id":"ls_env","call_id":"call_env","status":"completed","action":{"type":"exec","command":["ls"],"env":{"A":"1"}}}]"#,
        r#"[{"type":"local_shell_call","id":"ls_env","call_id":"call_env","status":"completed","action":{"type":"exec","command":["ls"],"env":{"A":"1","B":"2"}}}]"#,
    );
}

#[test]
fn prefix_limit_counts_tool_arguments_map() {
    assert_map_limit(
        r#"[{"type":"tool_search_call","arguments":{"query":"x"}}]"#,
        r#"[{"type":"tool_search_call","arguments":{"query":"x","limit":1}}]"#,
    );
    assert_map_limit(
        r#"[{"type":"tool_search_call","arguments":{"filters":{"a":1}}}]"#,
        r#"[{"type":"tool_search_call","arguments":{"filters":{"a":1,"b":2}}}]"#,
    );
}

#[test]
fn prefix_limit_counts_file_search_and_mcp_maps() {
    assert_map_limit(
        r#"[{"type":"file_search_call","id":"fs_map","queries":[],"status":"completed","results":[{"attributes":{"A":"1"}}]}]"#,
        r#"[{"type":"file_search_call","id":"fs_map","queries":[],"status":"completed","results":[{"attributes":{"A":"1","B":"2"}}]}]"#,
    );
    assert_map_limit(
        r#"[{"type":"mcp_list_tools","id":"mcp_map","server_label":"srv","tools":[{"name":"tool","input_schema":{"type":"object"}}]}]"#,
        r#"[{"type":"mcp_list_tools","id":"mcp_map","server_label":"srv","tools":[{"name":"tool","input_schema":{"type":"object","properties":{}}}]}]"#,
    );
}

#[test]
fn prefix_limit_counts_additional_tool_maps() {
    assert_map_limit(
        r#"[{"type":"additional_tools","role":"developer","tools":[{"type":"mcp","server_label":"srv","headers":{"A":"1"}}]}]"#,
        r#"[{"type":"additional_tools","role":"developer","tools":[{"type":"mcp","server_label":"srv","headers":{"A":"1","B":"2"}}]}]"#,
    );
    assert_map_limit(
        r#"[{"type":"additional_tools","role":"developer","tools":[{"type":"namespace","description":"d","name":"ns","tools":[{"type":"function","name":"member","output_schema":{"type":"object"}}]}]}]"#,
        r#"[{"type":"additional_tools","role":"developer","tools":[{"type":"namespace","description":"d","name":"ns","tools":[{"type":"function","name":"member","output_schema":{"type":"object","properties":{}}}]}]}]"#,
    );
    assert_map_limit(
        r#"[{"type":"additional_tools","role":"developer","tools":[{"type":"function","name":"f","parameters":{"type":"object"},"strict":null}]}]"#,
        r#"[{"type":"additional_tools","role":"developer","tools":[{"type":"function","name":"f","parameters":{"type":"object","properties":{}},"strict":null}]}]"#,
    );
}

#[test]
fn prefix_drops_computer_call_extra_content() {
    let prefix = prefix_with_limits(ApiLimits::default());
    let items: Vec<Json> = serde_json::from_str(
        r#"[{"type":"computer_call","call_id":"call_wait","id":"cu_wait","pending_safety_checks":[],"status":"completed","action":{"type":"wait"},"content":"ignored"}]"#,
    )
    .unwrap();
    let request: Json = serde_json::from_str("{}").unwrap();
    assert!(prefix.messages(&items, &request).unwrap().is_empty());
}

#[test]
fn prefix_validates_untyped_message_phase() {
    let prefix = prefix_with_limits(ApiLimits::default());
    let request: Json = serde_json::from_str("{}").unwrap();
    let invalid: Vec<Json> = serde_json::from_str(
        r#"[{"id":"msg_invalid","role":"assistant","content":"dropped","phase":"other"}]"#,
    )
    .unwrap();
    assert!(prefix.messages(&invalid, &request).unwrap().is_empty());
    let valid: Vec<Json> = serde_json::from_str(
        r#"[{"id":"msg_final","role":"assistant","content":"kept","phase":"final_answer"}]"#,
    )
    .unwrap();
    let expected: Vec<ChatMessage> =
        serde_json::from_str(r#"[{"role":"assistant","content":"kept"}]"#).unwrap();
    assert_eq!(prefix.messages(&valid, &request).unwrap(), expected);
    assert_conversion_invalid(
        r#"[{"role":"assistant","content":"dropped","phase":"other"}]"#,
        "message",
    );
}

#[test]
fn prefix_converts_non_completed_output_text_messages() {
    let prefix = prefix_with_limits(ApiLimits::default());
    let request: Json = serde_json::from_str("{}").unwrap();
    let incomplete: Vec<Json> = serde_json::from_str(
        r#"[{"type":"message","id":"msg_incomplete","role":"assistant","status":"incomplete","content":[{"type":"output_text","text":"partial","annotations":[]}]}]"#,
    )
    .unwrap();
    let expected_incomplete: Vec<ChatMessage> = serde_json::from_str(
        r#"[{"role":"assistant","content":[{"type":"text","text":"partial"}]}]"#,
    )
    .unwrap();
    assert_eq!(
        prefix.messages(&incomplete, &request).unwrap(),
        expected_incomplete
    );
    let in_progress: Vec<Json> = serde_json::from_str(
        r#"[{"type":"message","id":"msg_progress","role":"assistant","status":"in_progress","content":[{"type":"output_text","text":"draft","annotations":[]}]}]"#,
    )
    .unwrap();
    let expected_progress: Vec<ChatMessage> = serde_json::from_str(
        r#"[{"role":"assistant","content":[{"type":"text","text":"draft"}]}]"#,
    )
    .unwrap();
    assert_eq!(
        prefix.messages(&in_progress, &request).unwrap(),
        expected_progress
    );
}

#[test]
fn prefix_preserves_refusal_text_in_assistant_messages() {
    let prefix = prefix_with_limits(ApiLimits::default());
    let request: Json = serde_json::from_str("{}").unwrap();
    let refusal: Vec<Json> = serde_json::from_str(
        r#"[{"type":"message","id":"msg_refusal","role":"assistant","status":"completed","content":[{"type":"refusal","refusal":"cannot help"}]}]"#,
    )
    .unwrap();
    let expected_refusal: Vec<ChatMessage> = serde_json::from_str(
        r#"[{"role":"assistant","content":[{"type":"text","text":"cannot help"}]}]"#,
    )
    .unwrap();
    assert_eq!(
        prefix.messages(&refusal, &request).unwrap(),
        expected_refusal
    );
    let mixed: Vec<Json> = serde_json::from_str(
        r#"[{"type":"message","id":"msg_mixed","role":"assistant","status":"incomplete","content":[{"type":"output_text","text":"partial","annotations":[]},{"type":"refusal","refusal":"stopped"}]}]"#,
    )
    .unwrap();
    let expected_mixed: Vec<ChatMessage> = serde_json::from_str(
        r#"[{"role":"assistant","content":[{"type":"text","text":"partial"},{"type":"text","text":"stopped"}]}]"#,
    )
    .unwrap();
    assert_eq!(prefix.messages(&mixed, &request).unwrap(), expected_mixed);
}

#[test]
fn prefix_tools_limit_counts_parameter_maps() {
    let prefix = prefix_with_max_items(1);
    let at_limit: Vec<Json> =
        serde_json::from_str(r#"[{"type":"function","name":"f","parameters":{"type":"object"}}]"#)
            .unwrap();
    assert_eq!(prefix.tools(&at_limit).unwrap().len(), 1);
    let above_limit: Vec<Json> = serde_json::from_str(
        r#"[{"type":"function","name":"f","parameters":{"type":"object","properties":{}}}]"#,
    )
    .unwrap();
    let error = prefix.tools(&above_limit).unwrap_err();
    assert_eq!(error.kind, ErrorKind::Conversion);
    assert!(matches!(
        error.source,
        Some(CompactionSource::Limit(ApiLimitError::TooManyItems {
            observed: 2,
            limit: 1,
        }))
    ));
}

#[test]
fn prefix_rejects_computer_actions_missing_required_fields() {
    assert_conversion_invalid(
        r#"[{"type":"computer_call","call_id":"call_drag","id":"cu_drag","pending_safety_checks":[],"status":"completed","action":{"type":"drag","keys":null}}]"#,
        "computer_call",
    );
    assert_conversion_invalid(
        r#"[{"type":"computer_call","call_id":"call_keypress","id":"cu_keypress","pending_safety_checks":[],"status":"completed","action":{"type":"keypress"}}]"#,
        "computer_call",
    );
    assert_conversion_invalid(
        r#"[{"type":"computer_call","call_id":"call_move_x","id":"cu_move_x","pending_safety_checks":[],"status":"completed","action":{"type":"move","y":2}}]"#,
        "computer_call",
    );
    assert_conversion_invalid(
        r#"[{"type":"computer_call","call_id":"call_move_y","id":"cu_move_y","pending_safety_checks":[],"status":"completed","action":{"type":"move","x":1}}]"#,
        "computer_call",
    );
    assert_conversion_invalid(
        r#"[{"type":"computer_call","call_id":"call_type","id":"cu_type","pending_safety_checks":[],"status":"completed","action":{"type":"type"}}]"#,
        "computer_call",
    );
}

#[test]
fn prefix_normalizes_item_references_to_id_only() {
    let items: Vec<Json> = serde_json::from_str(
        r#"[{"id":"ref_explicit","type":"item_reference","content":"ignored"},{"id":"ref_untyped","content":"ignored"}]"#,
    )
    .unwrap();
    let validated = validate_input_items(&items).unwrap();
    let expected: Vec<Json> =
        serde_json::from_str(r#"[{"id":"ref_explicit"},{"id":"ref_untyped"}]"#).unwrap();
    assert_eq!(validated, expected);
}

#[test]
fn prefix_serializes_caller_type_without_extra_fields() {
    let items: Vec<Json> = serde_json::from_str(
        r#"[{"type":"function_call_output","call_id":"call_direct","output":"1","caller":{"type":"direct","extra":"x"}},{"type":"function_call_output","call_id":"call_program","output":"2","caller":{"type":"program","caller_id":"p","extra":"y"}}]"#,
    )
    .unwrap();
    let validated = validate_input_items(&items).unwrap();
    let Some(Json::Object(direct)) = validated.first() else {
        panic!("missing direct item");
    };
    let Some(Json::Object(direct_caller)) = direct.get("caller") else {
        panic!("missing direct caller");
    };
    assert!(matches!(
        direct_caller.get("type"),
        Some(Json::Text(kind)) if kind == "direct"
    ));
    assert_eq!(direct_caller.len(), 1);
    let Some(Json::Object(program)) = validated.get(1) else {
        panic!("missing program item");
    };
    let Some(Json::Object(program_caller)) = program.get("caller") else {
        panic!("missing program caller");
    };
    assert!(matches!(
        program_caller.get("type"),
        Some(Json::Text(kind)) if kind == "program"
    ));
    assert_eq!(
        program_caller.get("caller_id"),
        Some(&Json::Text("p".to_owned()))
    );
    assert_eq!(program_caller.len(), 2);
}

#[test]
fn prefix_preserves_function_call_namespace() {
    let prefix = prefix_with_limits(ApiLimits::default());
    let items: Vec<Json> = serde_json::from_str(
        r#"[{"type":"function_call","call_id":"call_ns","name":"lookup","namespace":"crm","arguments":"{}"},{"type":"function_call_output","call_id":"call_ns","output":"42"}]"#,
    )
    .unwrap();
    let request: Json = serde_json::from_str("{}").unwrap();
    let messages = prefix.messages(&items, &request).unwrap();
    let wire: Vec<Json> = serde_json::from_value(serde_json::to_value(&messages).unwrap()).unwrap();
    let expected: Vec<Json> = serde_json::from_str(
        r#"[{"role":"assistant","content":null,"tool_calls":[{"id":"call_ns","type":"function","function":{"name":"crm__lookup","arguments":"{}"},"index":0}]},{"role":"tool","content":"42","tool_call_id":"call_ns"}]"#,
    )
    .unwrap();
    assert_eq!(wire, expected);
}

#[test]
fn prefix_limit_counts_mcp_tool_annotations() {
    assert_map_limit(
        r#"[{"type":"mcp_list_tools","id":"mcp_ann","server_label":"srv","tools":[{"name":"tool","input_schema":{},"annotations":{"A":"1"}}]}]"#,
        r#"[{"type":"mcp_list_tools","id":"mcp_ann","server_label":"srv","tools":[{"name":"tool","input_schema":{},"annotations":{"A":"1","B":"2"}}]}]"#,
    );
}

#[test]
fn prefix_limit_counts_maps_inside_mcp_tool_annotation_lists() {
    assert_map_limit(
        r#"[{"type":"mcp_list_tools","id":"mcp_ann","server_label":"srv","tools":[{"name":"tool","input_schema":{},"annotations":[{"A":1}]}]}]"#,
        r#"[{"type":"mcp_list_tools","id":"mcp_ann","server_label":"srv","tools":[{"name":"tool","input_schema":{},"annotations":[{"A":1,"B":2}]}]}]"#,
    );
}

#[test]
fn prefix_limit_counts_mcp_annotations_when_the_tool_has_an_output_text_type() {
    assert_map_limit(
        r#"[{"type":"mcp_list_tools","id":"mcp_ann","server_label":"srv","tools":[{"type":"output_text","name":"tool","input_schema":{},"annotations":[{"A":1}]}]}]"#,
        r#"[{"type":"mcp_list_tools","id":"mcp_ann","server_label":"srv","tools":[{"type":"output_text","name":"tool","input_schema":{},"annotations":[{"A":1,"B":2}]}]}]"#,
    );
    assert_map_limit(
        r#"[{"type":"mcp_list_tools","id":"mcp_ann","server_label":"srv","tools":[{"type":"output_text","name":"tool","input_schema":{},"annotations":{"A":1}}]}]"#,
        r#"[{"type":"mcp_list_tools","id":"mcp_ann","server_label":"srv","tools":[{"type":"output_text","name":"tool","input_schema":{},"annotations":{"A":1,"B":2}}]}]"#,
    );
}

#[rstest]
#[case::object(r#"[{"type":"mcp","server_label":"srv","annotations":{"A":1}}]"#)]
#[case::list(r#"[{"type":"mcp","server_label":"srv","annotations":[{"A":1}]}]"#)]
fn prefix_tools_limit_accepts_mcp_tool_annotation_maps_at_the_limit(#[case] input: &str) {
    let prefix = prefix_with_max_items(1);
    let tools: Vec<Json> = serde_json::from_str(input).unwrap();
    assert_eq!(prefix.tools(&tools).unwrap().len(), 1);
}

#[rstest]
#[case::object(r#"[{"type":"mcp","server_label":"srv","annotations":{"A":1,"B":2}}]"#)]
#[case::list(r#"[{"type":"mcp","server_label":"srv","annotations":[{"A":1,"B":2}]}]"#)]
#[case::output_text_type(
    r#"[{"type":"output_text","server_label":"srv","annotations":[{"A":1,"B":2}]}]"#
)]
fn prefix_tools_limit_counts_mcp_tool_annotation_maps(#[case] input: &str) {
    let prefix = prefix_with_max_items(1);
    let tools: Vec<Json> = serde_json::from_str(input).unwrap();
    let error = prefix.tools(&tools).unwrap_err();
    assert_eq!(error.kind, ErrorKind::Conversion);
    assert!(matches!(
        error.source,
        Some(CompactionSource::Limit(ApiLimitError::TooManyItems {
            observed: 2,
            limit: 1,
        }))
    ));
}

#[test]
fn prefix_limit_leaves_output_text_annotation_records_unbounded() {
    let prefix = prefix_with_max_items(1);
    let request: Json = serde_json::from_str("{}").unwrap();
    let items: Vec<Json> = serde_json::from_str(
        r#"[{"type":"message","id":"msg_cite","role":"assistant","status":"completed","content":[{"type":"output_text","text":"a","annotations":[{"type":"url_citation","start_index":0,"end_index":1,"title":"t","url":"https://a.test"}]}]}]"#,
    )
    .unwrap();
    assert_eq!(prefix.messages(&items, &request).unwrap().len(), 1);
}

#[test]
fn prefix_tools_limit_counts_input_examples_maps() {
    let prefix = prefix_with_max_items(1);
    let at_limit: Vec<Json> = serde_json::from_str(
        r#"[{"type":"function","name":"lookup","parameters":{"type":"object"},"input_examples":[{"query":"x"}]}]"#,
    )
    .unwrap();
    assert_eq!(prefix.tools(&at_limit).unwrap().len(), 1);
    let above_limit: Vec<Json> = serde_json::from_str(
        r#"[{"type":"function","name":"lookup","parameters":{"type":"object"},"input_examples":[{"query":"x","limit":1}]}]"#,
    )
    .unwrap();
    let error = prefix.tools(&above_limit).unwrap_err();
    assert_eq!(error.kind, ErrorKind::Conversion);
    assert!(matches!(
        error.source,
        Some(CompactionSource::Limit(ApiLimitError::TooManyItems {
            observed: 2,
            limit: 1,
        }))
    ));
}

#[test]
fn prefix_preserves_output_block_field_presence() {
    let prefix = prefix_with_limits(ApiLimits::default());
    let request: Json = serde_json::from_str("{}").unwrap();
    let items: Vec<Json> = serde_json::from_str(
        r#"[{"type":"function_call_output","call_id":"call_file","output":[{"type":"input_file","file_id":"file_1"}]},
            {"type":"function_call_output","call_id":"call_image","output":[{"type":"input_image","file_id":"image_1"}]},
            {"type":"function_call_output","call_id":"call_file_null","output":[{"type":"input_file","file_id":"file_2","file_url":null}]},
            {"type":"function_call_output","call_id":"call_image_null","output":[{"type":"input_image","file_id":"image_2","image_url":null}]}]"#,
    )
    .unwrap();
    let messages = prefix.messages(&items, &request).unwrap();
    assert_tool_messages(
        &messages,
        &[
            ("call_file", r#"[{"type":"input_file","file_id":"file_1"}]"#),
            (
                "call_image",
                r#"[{"type":"input_image","file_id":"image_1"}]"#,
            ),
            (
                "call_file_null",
                r#"[{"type":"input_file","file_id":"file_2","file_url":null}]"#,
            ),
            (
                "call_image_null",
                r#"[{"type":"input_image","file_id":"image_2","image_url":null}]"#,
            ),
        ],
    );
}

#[test]
fn prefix_drops_compaction_trigger_extra_content() {
    let prefix = prefix_with_limits(ApiLimits::default());
    let request: Json = serde_json::from_str("{}").unwrap();
    let items: Vec<Json> = serde_json::from_str(
        r#"[{"type":"compaction_trigger","content":"hello","id":"ct_extra"}]"#,
    )
    .unwrap();
    assert!(prefix.messages(&items, &request).unwrap().is_empty());
    let validated = validate_input_items(&items).unwrap();
    let expected: Vec<Json> = serde_json::from_str(r#"[{"type":"compaction_trigger"}]"#).unwrap();
    assert_eq!(validated, expected);
}

#[test]
fn prefix_strips_computer_screenshot_extra_fields() {
    let prefix = prefix_with_limits(ApiLimits::default());
    let request: Json = serde_json::from_str("{}").unwrap();
    let items: Vec<Json> = serde_json::from_str(
        r#"[{"type":"computer_call_output","call_id":"call_shot","output":{"type":"computer_screenshot","image_url":"https://example.com/shot","extra":"drop"}}]"#,
    )
    .unwrap();
    let messages = prefix.messages(&items, &request).unwrap();
    assert_tool_messages(
        &messages,
        &[(
            "call_shot",
            r#"{"type":"computer_screenshot","image_url":"https://example.com/shot"}"#,
        )],
    );
}

#[test]
fn prefix_strips_web_search_action_extra_fields() {
    let prefix = prefix_with_limits(ApiLimits::default());
    let request: Json = serde_json::from_str("{}").unwrap();
    let search: Vec<Json> = serde_json::from_str(
        r#"[{"type":"web_search_call","id":"ws_search","action":{"type":"search","query":"q","queries":["q","r"],"sources":[{"type":"url","url":"https://a.test","extra":"drop"}],"extra":"drop"},"status":"completed"}]"#,
    )
    .unwrap();
    let search_messages = prefix.messages(&search, &request).unwrap();
    assert_eq!(search_messages.len(), 1);
    assert_hosted_search(
        &search_messages[0],
        r#"{"id":"ws_search","action":{"type":"search","query":"q","queries":["q","r"],"sources":[{"type":"url","url":"https://a.test"}]},"status":"completed","type":"web_search_call"}"#,
    );
    let open: Vec<Json> = serde_json::from_str(
        r#"[{"type":"web_search_call","id":"ws_open","action":{"type":"open_page","url":"https://example.com","extra":"drop"},"status":"completed"}]"#,
    )
    .unwrap();
    let open_messages = prefix.messages(&open, &request).unwrap();
    assert_eq!(open_messages.len(), 1);
    assert_hosted_search(
        &open_messages[0],
        r#"{"id":"ws_open","action":{"type":"open_page","url":"https://example.com"},"status":"completed","type":"web_search_call"}"#,
    );
}

#[test]
fn prefix_converts_unknown_phase_messages_via_message_alternative() {
    let prefix = prefix_with_limits(ApiLimits::default());
    let request: Json = serde_json::from_str("{}").unwrap();
    let untyped: Vec<Json> = serde_json::from_str(
        r#"[{"id":"msg_untyped","role":"user","content":[{"type":"input_text","text":"hello"}],"phase":"other"}]"#,
    )
    .unwrap();
    let expected_untyped: Vec<ChatMessage> =
        serde_json::from_str(r#"[{"role":"user","content":[{"type":"text","text":"hello"}]}]"#)
            .unwrap();
    assert_eq!(
        prefix.messages(&untyped, &request).unwrap(),
        expected_untyped
    );
    let typed: Vec<Json> = serde_json::from_str(
        r#"[{"id":"msg_dev","type":"message","role":"developer","content":[{"type":"input_text","text":"dev"}],"status":"completed","phase":"other"}]"#,
    )
    .unwrap();
    let expected_typed: Vec<ChatMessage> =
        serde_json::from_str(r#"[{"role":"developer","content":[{"type":"text","text":"dev"}]}]"#)
            .unwrap();
    assert_eq!(prefix.messages(&typed, &request).unwrap(), expected_typed);
    let system: Vec<Json> = serde_json::from_str(
        r#"[{"type":"message","id":"msg_sys","role":"system","content":[{"type":"input_text","text":"sys"}],"phase":"other"}]"#,
    )
    .unwrap();
    let expected_system: Vec<ChatMessage> =
        serde_json::from_str(r#"[{"role":"system","content":[{"type":"text","text":"sys"}]}]"#)
            .unwrap();
    assert_eq!(prefix.messages(&system, &request).unwrap(), expected_system);
    let null_phase: Vec<Json> = serde_json::from_str(
        r#"[{"role":"user","content":[{"type":"input_text","text":"plain"}],"phase":null}]"#,
    )
    .unwrap();
    let expected_null_phase: Vec<ChatMessage> =
        serde_json::from_str(r#"[{"role":"user","content":[{"type":"text","text":"plain"}]}]"#)
            .unwrap();
    assert_eq!(
        prefix.messages(&null_phase, &request).unwrap(),
        expected_null_phase
    );
}

#[test]
fn prefix_untyped_message_with_null_status_and_unknown_phase_is_an_item_reference() {
    let prefix = prefix_with_limits(ApiLimits::default());
    let request: Json = serde_json::from_str("{}").unwrap();
    let items: Vec<Json> = serde_json::from_str(
        r#"[{"id":"msg_null_status","role":"user","content":[{"type":"input_text","text":"dropped"}],"phase":"other","status":null}]"#,
    )
    .unwrap();
    assert!(prefix.messages(&items, &request).unwrap().is_empty());
    let validated = validate_input_items(&items).unwrap();
    let expected: Vec<Json> = serde_json::from_str(r#"[{"id":"msg_null_status"}]"#).unwrap();
    assert_eq!(validated, expected);
}

#[test]
fn prefix_untyped_assistant_object_phase_falls_back_to_item_reference() {
    let prefix = prefix_with_limits(ApiLimits::default());
    let request: Json = serde_json::from_str("{}").unwrap();
    let items: Vec<Json> = serde_json::from_str(
        r#"[{"id":"msg_obj_phase","role":"assistant","content":"dropped","phase":{"final_answer":null}}]"#,
    )
    .unwrap();
    assert!(prefix.messages(&items, &request).unwrap().is_empty());
    let validated = validate_input_items(&items).unwrap();
    let expected: Vec<Json> = serde_json::from_str(r#"[{"id":"msg_obj_phase"}]"#).unwrap();
    assert_eq!(validated, expected);
}

#[test]
fn prefix_converts_empty_in_progress_output_message() {
    let prefix = prefix_with_limits(ApiLimits::default());
    let request: Json = serde_json::from_str("{}").unwrap();
    let items: Vec<Json> = serde_json::from_str(
        r#"[{"type":"message","id":"msg_empty","role":"assistant","status":"in_progress","content":[]}]"#,
    )
    .unwrap();
    let expected: Vec<ChatMessage> =
        serde_json::from_str(r#"[{"role":"assistant","content":[]}]"#).unwrap();
    assert_eq!(prefix.messages(&items, &request).unwrap(), expected);
}
