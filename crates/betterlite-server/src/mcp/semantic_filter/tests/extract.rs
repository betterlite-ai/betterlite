use betterlite_openai::chat::{ChatMessage, ContentPart, MessageContent, Role};
use indexmap::IndexMap;

use super::support::{FixedEmbedder, filter_with, settings};

use crate::mcp::semantic_filter::SemanticMCPToolFilter;

fn filter() -> SemanticMCPToolFilter {
    filter_with(FixedEmbedder::new(&[]), settings())
}

fn message(role: Role, content: Option<MessageContent>) -> ChatMessage {
    ChatMessage {
        role,
        content,
        name: None,
        tool_calls: None,
        tool_call_id: None,
        passthrough: IndexMap::new(),
    }
}

fn text_message(role: Role, text: &str) -> ChatMessage {
    message(role, Some(MessageContent::Text(text.to_owned())))
}

fn parts_message(parts: Vec<ContentPart>) -> ChatMessage {
    message(Role::User, Some(MessageContent::Parts(parts)))
}

fn part(kind: &str, text: Option<&str>) -> ContentPart {
    let mut fields = IndexMap::new();
    if let Some(text) = text {
        fields.insert(String::from("text"), serde_json::json!(text));
    }
    ContentPart {
        kind: kind.to_owned(),
        fields,
    }
}

fn part_with_a_number() -> ContentPart {
    serde_json::from_value(serde_json::json!({"type": "text", "text": 42})).unwrap()
}

#[test]
fn returns_an_empty_string_without_a_user_message() {
    let messages = vec![
        text_message(Role::System, "be helpful"),
        text_message(Role::Assistant, "hello"),
        text_message(Role::Tool, "tool output"),
    ];
    assert_eq!(filter().extract_user_query(&messages), "");
}

#[test]
fn returns_the_last_user_string() {
    let messages = vec![
        text_message(Role::User, "first question"),
        text_message(Role::Assistant, "first answer"),
        text_message(Role::User, "updated query"),
    ];
    assert_eq!(filter().extract_user_query(&messages), "updated query");
}

#[test]
fn skips_a_last_user_message_without_content() {
    let messages = vec![
        text_message(Role::User, "earlier question"),
        message(Role::User, None),
    ];
    assert_eq!(filter().extract_user_query(&messages), "earlier question");
}

#[test]
fn joins_text_parts_with_spaces() {
    let messages = vec![parts_message(vec![
        part("text", Some("first part")),
        part("text", Some("second part")),
    ])];
    assert_eq!(
        filter().extract_user_query(&messages),
        "first part second part"
    );
}

#[test]
fn skips_parts_that_are_not_text() {
    let messages = vec![parts_message(vec![
        part("text", Some("hello")),
        part("image_url", None),
        part("text", Some("world")),
    ])];
    assert_eq!(filter().extract_user_query(&messages), "hello world");
}

#[test]
fn skips_text_parts_without_string_text() {
    let messages = vec![parts_message(vec![
        part("text", None),
        part_with_a_number(),
        part("text", Some("kept")),
    ])];
    assert_eq!(filter().extract_user_query(&messages), "kept");
}

#[test]
fn an_empty_part_list_does_not_fall_back_to_an_earlier_user_message() {
    let messages = vec![
        text_message(Role::User, "earlier question"),
        parts_message(Vec::new()),
    ];
    assert_eq!(filter().extract_user_query(&messages), "");
}

#[test]
fn a_blank_string_content_does_not_fall_back_to_an_earlier_user_message() {
    let messages = vec![
        text_message(Role::User, "earlier question"),
        text_message(Role::User, ""),
    ];
    assert_eq!(filter().extract_user_query(&messages), "");
}

#[test]
fn preserves_whitespace_in_a_string_content() {
    let messages = vec![text_message(Role::User, "  padded question  ")];
    assert_eq!(
        filter().extract_user_query(&messages),
        "  padded question  "
    );
}

#[test]
fn only_user_messages_are_read() {
    let messages = vec![
        text_message(Role::Developer, "developer note"),
        text_message(Role::User, "user question"),
        text_message(Role::Assistant, "assistant answer"),
    ];
    assert_eq!(filter().extract_user_query(&messages), "user question");
}
