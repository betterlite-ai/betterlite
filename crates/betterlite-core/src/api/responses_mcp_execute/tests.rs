#![cfg(test)]

use std::collections::BTreeMap;
use std::fs;
use std::path::Path;

use betterlite_mcp::client::tools::result::CallToolResult;
use betterlite_models::decisions::Json;
use rstest::rstest;

use super::error::ExecuteError;
use super::{decode_responses_mcp_execute, normalize_result};
use crate::api::api_boundaries::ApiLimits;
use betterlite_config::loader::ConfigLoader;

#[rstest]
#[case::invalid(b"{broken")]
#[case::empty(b"")]
fn malformed_arguments(#[case] bytes: &[u8]) {
    assert_eq!(
        decode_responses_mcp_execute(bytes, &ApiLimits::default()).unwrap(),
        BTreeMap::new()
    );
}

#[rstest]
#[case::empty("[]", "Tool executed successfully")]
#[case::text(
    r#"[{"type":"text","text":"one"},{"type":"text","text":"two"}]"#,
    "one two"
)]
#[case::image(
    r#"[{"type":"image","data":"eA==","mimeType":"image/png"}]"#,
    "[Generated Image]"
)]
#[case::audio(
    r#"[{"type":"audio","data":"eA==","mimeType":"audio/wav"}]"#,
    "[Generated AudioContent]"
)]
#[case::resource(
    r#"[{"type":"resource","resource":{"uri":"file:///x","text":"x"}}]"#,
    "[Generated EmbeddedResource]"
)]
#[case::link(
    r#"[{"type":"resource_link","uri":"file:///x","name":"x"}]"#,
    "[Generated ResourceLink]"
)]
#[case::mixed(
    r#"[{"type":"text","text":"hello"},{"type":"image","data":"eA==","mimeType":"image/png"}]"#,
    "hello [Generated Image]"
)]
#[case::empty_text(r#"[{"type":"text","text":""}]"#, "Tool executed successfully")]
#[case::blank_text(r#"[{"type":"text","text":" "}]"#, " ")]
fn structured_tool_content(#[case] content: &str, #[case] expected: &str) {
    let result: CallToolResult = serde_json::from_str(&format!(
        r#"{{"content":{content},"structuredContent":{{"ignored":true}}}}"#
    ))
    .unwrap();
    assert_eq!(normalize_result(&result), expected);
}

#[test]
fn tool_result_error() {
    let result: CallToolResult =
        serde_json::from_str(r#"{"content":[{"type":"text","text":"failure"}],"isError":true}"#)
            .unwrap();
    assert_eq!(normalize_result(&result), "failure");
}

#[test]
fn arguments_enforce_bytes_and_preserve_values() {
    let limits = ApiLimits {
        max_json_bytes: 2,
        max_event_bytes: 2,
        max_items: 1,
    };
    assert_eq!(
        decode_responses_mcp_execute(b"{}", &limits).unwrap(),
        BTreeMap::new()
    );
    assert!(matches!(
        decode_responses_mcp_execute(b" {}", &limits).unwrap_err(),
        ExecuteError::Limit(_)
    ));
    let fields = decode_responses_mcp_execute(
        br#"{"empty":"","zero":0,"list":[],"null":null}"#,
        &ApiLimits::default(),
    )
    .unwrap();
    assert_eq!(fields.get("empty"), Some(&Json::Text(String::new())));
    assert_eq!(fields.get("null"), Some(&Json::Null));
    assert_eq!(fields.len(), 4);
}

mod fixtures;

use super::ResponsesMcpExecuteInput;
use crate::api::responses_mcp_tool_selection::McpToolCall;
use betterlite_auth::resolved_key::auth::{AuthInput, UserAPIKeyAuth};
use fixtures::{context, headers, scripted};

#[rstest]
#[case::valid("{\"x\":1}", "{\"x\":1}")]
#[case::malformed("{oops", "{}")]
#[tokio::test]
async fn function_call_execution(#[case] arguments: &str, #[case] parsed: &str) {
    let script = scripted(r#"{"content":[{"type":"text","text":"done"}]}"#);
    let call = McpToolCall::Fields(BTreeMap::from([
        ("name".to_owned(), Json::Text("server-tool".to_owned())),
        ("arguments".to_owned(), Json::Text(arguments.to_owned())),
        ("id".to_owned(), Json::Text("call-1".to_owned())),
    ]));
    let map = BTreeMap::from([("server-tool".to_owned(), "authorized".to_owned())]);
    let result = script
        .service()
        .execute(&ResponsesMcpExecuteInput {
            tool_server_map: &map,
            tool_calls: &[call],
            headers: &headers(),
            context: &context(),
        })
        .await
        .unwrap();
    assert_eq!(result.tool_results[0].result, "done");
    assert_eq!(
        result.tool_results[0].tool_call_id.as_deref(),
        Some("call-1")
    );
    assert_eq!(
        *script.events.lock().unwrap(),
        vec![
            "lookup:authorized".to_owned(),
            "fallback:server-tool".to_owned(),
            "initialize".to_owned(),
            format!("call:authorized:tool:{parsed}"),
            "post".to_owned()
        ]
    );
}

#[rstest]
#[case::unoffered(false)]
#[case::upstream_denial(true)]
#[tokio::test]
async fn denied_tool_call(#[case] offered: bool) {
    let mut script = scripted(r#"{"content":[]}"#);
    script.denied = true;
    let call = McpToolCall::Fields(BTreeMap::from([(
        "name".to_owned(),
        Json::Text("evil-tool".to_owned()),
    )]));
    let map = if offered {
        BTreeMap::from([("evil-tool".to_owned(), "authorized".to_owned())])
    } else {
        BTreeMap::new()
    };
    let mut auth_context = context();
    auth_context.auth = Some(UserAPIKeyAuth::construct(AuthInput::Dict(BTreeMap::new())).unwrap());
    let result = script
        .service()
        .execute(&ResponsesMcpExecuteInput {
            tool_server_map: &map,
            tool_calls: &[call],
            headers: &headers(),
            context: &auth_context,
        })
        .await
        .unwrap();
    assert_eq!(result.tool_results.len(), 1);
    let events = script.events.lock().unwrap();
    assert_eq!(
        events.last().unwrap(),
        "failure:/responses/mcp/call_tool:100"
    );
    assert_eq!(
        events.iter().any(|event| event.starts_with("call:")),
        offered
    );
    assert!(!events.iter().any(|event| event == "post"));
    drop(events);
}

#[test]
fn replays_corpus() {
    let folder = Path::new(env!("CARGO_MANIFEST_DIR")).join("fuzz/corpus/responses_mcp_execute");
    let results: Vec<_> = fs::read_dir(folder)
        .unwrap()
        .map(|entry| {
            let bytes = fs::read(entry.unwrap().path()).unwrap();
            decode_responses_mcp_execute(&bytes, &ApiLimits::default())
        })
        .collect();
    assert!(!results.is_empty());
}

mod lifecycle;

#[test]
fn extracts_all_chat_choices() {
    let response = serde_json::from_str(r#"{"choices":[{"message":null},{"message":{"tool_calls":[{"id":"first","function":{"name":"one","arguments":"{}"}}]}},{"message":{"tool_calls":null}},{"message":{"tool_calls":[{"id":"second","custom":{"name":"two","input":"text"}}]}}]}"#).unwrap();
    let extracted = super::chat::extract_tool_calls_from_chat_response(&response);
    assert_eq!(extracted.len(), 2);
    let McpToolCall::Fields(first) = &extracted[0] else {
        panic!("wrong call variant")
    };
    let McpToolCall::Fields(second) = &extracted[1] else {
        panic!("wrong call variant")
    };
    assert_eq!(first["id"], Json::Text("first".to_owned()));
    assert_eq!(second["id"], Json::Text("second".to_owned()));
}

#[rstest]
#[case::absent(None)]
#[case::null(Some(Json::Null))]
#[case::object(Some(serde_json::from_str("{}").unwrap()))]
#[tokio::test]
async fn non_string_arguments(#[case] arguments: Option<Json>) {
    let backend = scripted(r#"{"content":[]}"#);
    let mut fields = BTreeMap::from([("name".to_owned(), Json::Text("bare".to_owned()))]);
    if let Some(value) = arguments {
        fields.insert("input".to_owned(), value);
    }
    let map = BTreeMap::from([("bare".to_owned(), "authorized".to_owned())]);
    let output = backend
        .service()
        .execute(&ResponsesMcpExecuteInput {
            tool_server_map: &map,
            tool_calls: &[McpToolCall::Fields(fields)],
            headers: &headers(),
            context: &context(),
        })
        .await
        .unwrap();
    assert_eq!(output.tool_results[0].result, "Tool executed successfully");
    assert!(
        backend
            .events
            .lock()
            .unwrap()
            .iter()
            .any(|event| event == "call:authorized:bare:{}")
    );
}

#[rstest]
#[case::number("42")]
#[case::null("null")]
#[case::list("[]")]
#[case::boolean("true")]
#[case::text("\"text\"")]
fn rejects_non_object_json(#[case] input: &str) {
    assert!(matches!(
        decode_responses_mcp_execute(input.as_bytes(), &ApiLimits::default()),
        Err(ExecuteError::ArgumentType)
    ));
}

#[tokio::test]
async fn missing_names_skip_and_call_count_is_bounded() {
    let backend = scripted(r#"{"content":[]}"#);
    let calls = [McpToolCall::Fields(BTreeMap::new())];
    let input = ResponsesMcpExecuteInput {
        tool_server_map: &BTreeMap::new(),
        tool_calls: &calls,
        headers: &headers(),
        context: &context(),
    };
    let mut service = backend.service();
    service.limits.max_items = 1;
    assert!(
        service
            .execute(&input)
            .await
            .unwrap()
            .tool_results
            .is_empty()
    );
    assert!(backend.events.lock().unwrap().is_empty());
    service.limits.max_items = 0;
    assert!(matches!(
        service.execute(&input).await.unwrap_err(),
        ExecuteError::Limit(_)
    ));
}

#[rstest]
#[case::default(None, 100)]
#[case::override_value(Some("8"), 8)]
#[case::invalid(Some("invalid"), 100)]
#[case::padded(Some(" 3 "), 3)]
#[case::blank(Some(" \t\n"), 100)]
fn loads_settings(#[case] value: Option<&str>, #[case] expected: i64) {
    let lookup = value
        .map(|text| ("MAXIMUM_TRACEBACK_LINES_TO_LOG".to_owned(), text.to_owned()))
        .into_iter()
        .collect::<BTreeMap<_, _>>();
    let config = ConfigLoader { lookup }.load("{}").unwrap();
    assert_eq!(
        config.sections.responses_mcp_execute.traceback_lines,
        expected
    );
}

mod diagnostics;
mod header_fixture;
mod ordering;
