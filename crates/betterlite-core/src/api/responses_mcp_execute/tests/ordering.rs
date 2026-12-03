#![cfg(test)]

use std::collections::BTreeMap;

use betterlite_models::decisions::Json;
use rstest::rstest;

use crate::api::responses_mcp_execute::ResponsesMcpExecuteInput;
use crate::api::responses_mcp_results::McpToolResult;
use crate::api::responses_mcp_tool_selection::McpToolCall;

use super::fixtures::{Fault, context, headers, scripted};

#[tokio::test]
async fn continues_after_a_denied_call_in_order() {
    let backend = scripted(r#"{"content":[{"type":"text","text":"done"}]}"#);
    let fields: Vec<BTreeMap<String, Json>> = serde_json::from_str(
        r#"[{"id":"denied","name":"unoffered"},{"id":"skipped"},{"id":"chat","function":{"name":"server-tool","arguments":"{\"x\":1}"}},{"call_id":"custom","name":"server-tool","input":"{\"x\":2}"}]"#,
    )
    .unwrap();
    let calls: Vec<McpToolCall> = fields.into_iter().map(McpToolCall::Fields).collect();
    let map = BTreeMap::from([("server-tool".to_owned(), "authorized".to_owned())]);
    let output = backend
        .service()
        .execute(&ResponsesMcpExecuteInput {
            tool_server_map: &map,
            tool_calls: &calls,
            headers: &headers(),
            context: &context(),
        })
        .await
        .unwrap();
    assert_results(&output.tool_results);
    let executions: Vec<String> = backend
        .events
        .lock()
        .unwrap()
        .iter()
        .filter(|event| event.starts_with("call:"))
        .cloned()
        .collect();
    assert_eq!(
        executions,
        [
            "call:authorized:tool:{\"x\":1}",
            "call:authorized:tool:{\"x\":2}"
        ]
    );
}

fn assert_results(results: &[McpToolResult]) {
    assert_eq!(results.len(), 3);
    let identities: Vec<Option<&str>> = results
        .iter()
        .map(|result| result.tool_call_id.as_deref())
        .collect();
    assert_eq!(identities, [Some("denied"), Some("chat"), Some("custom")]);
    assert!(results[0].result.starts_with("Error executing tool:"));
    assert_eq!(results[1].result, "done");
    assert_eq!(results[2].result, "done");
}

#[rstest]
#[case::enabled(true)]
#[case::disabled(false)]
#[tokio::test]
async fn proxy_hook_is_optional(#[case] enabled: bool) {
    let mut backend = scripted(r#"{"content":[]}"#);
    backend.fault = Fault::None;
    let mut call_context = context();
    call_context.proxy_logging = enabled;
    let calls = [McpToolCall::Fields(BTreeMap::from([(
        "name".to_owned(),
        Json::Text("bare".to_owned()),
    )]))];
    let map = BTreeMap::from([("bare".to_owned(), "authorized".to_owned())]);
    let output = backend
        .service()
        .execute(&ResponsesMcpExecuteInput {
            tool_server_map: &map,
            tool_calls: &calls,
            headers: &headers(),
            context: &call_context,
        })
        .await
        .unwrap();
    assert_eq!(output.tool_results[0].result, "rewritten");
    assert_eq!(
        backend
            .events
            .lock()
            .unwrap()
            .iter()
            .any(|event| event == "post"),
        enabled
    );
    assert_eq!(backend.events.lock().unwrap().last().unwrap(), "success");
}
