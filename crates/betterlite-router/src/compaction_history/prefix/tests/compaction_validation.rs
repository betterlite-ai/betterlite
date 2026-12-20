use betterlite_core::api::api_boundaries::{ApiLimitError, ApiLimits};
use betterlite_core::api::responses_input_messages::error::InputMessagesError;
use betterlite_models::decisions::Json;
use betterlite_openai::chat::{ChatMessage, Role};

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
